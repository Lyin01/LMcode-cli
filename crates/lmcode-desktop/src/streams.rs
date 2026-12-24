//! Push-driven wake streams for the iced event loop.
//!
//! iced rebuilds the entire widget tree (`program.view`) and repaints every
//! window for *each* `Message` it processes. A polling timer therefore keeps
//! the UI working forever — at 24 ms per tick whenever a session, background
//! task or terminal runs — even when nothing changed, and the cost of every
//! rebuild grows with the transcript. Long-lived background work plus a long
//! chat is how the window ends up saturated and unresponsive.
//!
//! These streams only produce a message when an event actually arrives: they
//! block on their channel when idle (zero wake-ups) and fold token bursts into
//! frame-sized batches. Interactive events are flushed as soon as they are
//! dequeued.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::stream::{self, Stream};
use tokio::sync::{Mutex, mpsc};

use crate::runtime::RuntimeEvent;
use crate::services::system::SystemAction;
use crate::services::terminal::TerminalEvent;
use crate::state::Message;

/// Hard cap on the number of events folded into one UI batch. Overflow stays
/// in the channel and is delivered by the next batch.
const MAX_BATCH: usize = 4096;

/// Coalescing window used while the focused session is streaming tokens.
pub const LIVE_WINDOW_MS: u64 = 33;

/// Coalescing window used when only background activity is happening (other
/// sessions streaming, or a terminal producing output).
pub const BACKGROUND_WINDOW_MS: u64 = 250;

/// Terminal output is flushed at most this often (~10 fps): a chatty build or
/// dev server must not turn into a permanent full-speed repaint loop.
const TERMINAL_WINDOW_MS: u64 = 100;

/// Shared state of the runtime-event subscription: the receiver (owned by the
/// subscription for the lifetime of the app) and the repaint cadence hint
/// rewritten by the UI on every update.
#[derive(Clone)]
pub struct RuntimeEventSource {
    pub rx: Arc<Mutex<mpsc::UnboundedReceiver<RuntimeEvent>>>,
    pub window_ms: Arc<AtomicU64>,
}

impl Hash for RuntimeEventSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Constant recipe identity: iced re-subscribes on every update and must
        // keep this one stream alive instead of cancelling and recreating it.
        std::any::TypeId::of::<Self>().hash(state);
    }
}

/// Token deltas are high-frequency; everything else is a discrete event.
fn is_token_stream(event: &RuntimeEvent) -> bool {
    matches!(
        event,
        RuntimeEvent::TextDelta { .. } | RuntimeEvent::ThinkDelta { .. }
    )
}

/// Coalescing window for a freshly dequeued event. `None` means "flush right
/// after draining what is already queued": the user is waiting on it.
fn coalesce_window(event: &RuntimeEvent, window_ms: u64) -> Option<Duration> {
    is_token_stream(event).then(|| Duration::from_millis(window_ms.max(8)))
}

/// Yield one coalesced batch per wake-up of the runtime event channel.
pub fn runtime_events(
    source: &RuntimeEventSource,
) -> impl Stream<Item = Message> + Send + 'static + use<> {
    let rx = source.rx.clone();
    let window = source.window_ms.clone();
    stream::unfold((rx, window), |(rx, window)| async move {
        let mut receiver = rx.lock().await;
        let first = receiver.recv().await?;
        let deadline = coalesce_window(&first, window.load(Ordering::Relaxed))
            .map(|wait| tokio::time::Instant::now() + wait);
        let mut batch = Vec::with_capacity(16);
        batch.push(first);
        while batch.len() < MAX_BATCH {
            match receiver.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        if let Some(deadline) = deadline
            && !batch.iter().any(|event| !is_token_stream(event))
        {
            while batch.len() < MAX_BATCH {
                match tokio::time::timeout_at(deadline, receiver.recv()).await {
                    Ok(Some(event)) => {
                        let token = is_token_stream(&event);
                        batch.push(event);
                        if !token {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
        drop(receiver);
        Some((Message::RuntimeBatch(batch), (rx, window)))
    })
}

/// Shared state of the terminal-event subscription: a persistent channel pair
/// created at app boot and drained for the lifetime of the window. Because the
/// subscription lives in `subscription(app)` (like [`RuntimeEventSource`]), a
/// terminal started from any handler can never lose its event stream.
#[derive(Clone)]
pub struct TerminalEventSource {
    pub rx: Arc<Mutex<mpsc::UnboundedReceiver<TerminalEvent>>>,
}

impl Hash for TerminalEventSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Constant recipe identity — the stream must stay alive across updates.
        std::any::TypeId::of::<Self>().hash(state);
    }
}

/// Fold one terminal channel into frame-sized batches (`Message::TerminalBatch`).
pub fn terminal_events(
    source: &TerminalEventSource,
) -> impl Stream<Item = Message> + Send + 'static + use<> {
    let rx = source.rx.clone();
    stream::unfold(rx, |rx| async move {
        let mut receiver = rx.lock().await;
        let first = receiver.recv().await?;
        let mut batch = vec![first];
        let deadline = tokio::time::Instant::now() + Duration::from_millis(TERMINAL_WINDOW_MS);
        while batch.len() < MAX_BATCH {
            match receiver.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => match tokio::time::timeout_at(deadline, receiver.recv()).await {
                    Ok(Some(event)) => batch.push(event),
                    _ => break,
                },
            }
        }
        drop(receiver);
        Some((Message::TerminalBatch(batch), rx))
    })
}

/// Deliver tray menu / global hotkey actions as they arrive.
pub fn system_actions(
    rx: mpsc::UnboundedReceiver<SystemAction>,
) -> impl Stream<Item = Message> + Send + 'static {
    stream::unfold(rx, |mut rx| async move {
        let first = rx.recv().await?;
        let mut batch = vec![first];
        while let Ok(action) = rx.try_recv() {
            batch.push(action);
            if batch.len() >= 64 {
                break;
            }
        }
        Some((Message::SystemActions(batch), rx))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn text_delta(delta: &str) -> RuntimeEvent {
        RuntimeEvent::TextDelta {
            session_id: "s1".to_string(),
            delta: delta.to_string(),
        }
    }

    fn session_ready_stub() -> RuntimeEvent {
        RuntimeEvent::TurnStarted {
            session_id: "s1".to_string(),
        }
    }

    fn source(window_ms: u64) -> (RuntimeEventSource, mpsc::UnboundedSender<RuntimeEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            RuntimeEventSource {
                rx: Arc::new(Mutex::new(rx)),
                window_ms: Arc::new(AtomicU64::new(window_ms)),
            },
            tx,
        )
    }

    #[tokio::test]
    async fn runtime_stream_stays_quiet_when_idle() {
        let (source, _tx) = source(LIVE_WINDOW_MS);
        let mut stream = Box::pin(runtime_events(&source));
        // No message may be produced without an event: the old polling timer
        // woke the whole UI 6–41 times per second even when nothing changed.
        assert!(
            tokio::time::timeout(Duration::from_millis(120), stream.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn runtime_stream_folds_token_burst_into_one_batch() {
        let (source, tx) = source(30);
        let mut stream = Box::pin(runtime_events(&source));
        for i in 0..5 {
            tx.send(text_delta(&format!("tok{i}"))).unwrap();
        }
        let batch = tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .expect("queued token burst must flush after one coalescing window")
            .expect("stream stays alive");
        let Message::RuntimeBatch(events) = batch else {
            panic!("runtime stream must emit RuntimeBatch");
        };
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(is_token_stream));
    }

    #[tokio::test]
    async fn runtime_stream_flushes_discrete_events_immediately() {
        let (source, tx) = source(5_000);
        let mut stream = Box::pin(runtime_events(&source));
        tx.send(text_delta("a")).unwrap();
        tx.send(session_ready_stub()).unwrap();
        let started = std::time::Instant::now();
        let batch = tokio::time::timeout(Duration::from_millis(150), stream.next())
            .await
            .expect("a discrete event must not wait for the token window")
            .expect("stream stays alive");
        assert!(started.elapsed() < Duration::from_millis(150));
        let Message::RuntimeBatch(events) = batch else {
            panic!("runtime stream must emit RuntimeBatch");
        };
        assert_eq!(events.len(), 2);
        assert!(matches!(events[1], RuntimeEvent::TurnStarted { .. }));
    }

    #[tokio::test]
    async fn runtime_stream_wakes_on_event_after_idle_gap() {
        let (source, tx) = source(LIVE_WINDOW_MS);
        let mut stream = Box::pin(runtime_events(&source));
        assert!(
            tokio::time::timeout(Duration::from_millis(60), stream.next())
                .await
                .is_err()
        );
        tx.send(text_delta("late")).unwrap();
        let batch = tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .expect("event after idle gap must wake the stream")
            .expect("stream stays alive");
        let Message::RuntimeBatch(events) = batch else {
            panic!("runtime stream must emit RuntimeBatch");
        };
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn terminal_stream_batches_output_events() {
        let (tx, rx) = mpsc::unbounded_channel();
        let source = TerminalEventSource {
            rx: Arc::new(Mutex::new(rx)),
        };
        let mut stream = Box::pin(terminal_events(&source));
        tx.send(TerminalEvent::output(1, "hello\n".to_string()))
            .unwrap();
        tx.send(TerminalEvent::exited(1, Some(0))).unwrap();
        let batch = tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .expect("terminal events must be delivered")
            .expect("stream stays alive");
        let Message::TerminalBatch(events) = batch else {
            panic!("terminal stream must emit TerminalBatch");
        };
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].generation, 1);
    }

    #[tokio::test]
    async fn system_actions_stream_emits_pushed_actions() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut stream = Box::pin(system_actions(rx));
        tx.send(SystemAction::ShowWindow).unwrap();
        let batch = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("tray action must be delivered")
            .expect("stream stays alive");
        let Message::SystemActions(actions) = batch else {
            panic!("system stream must emit SystemActions");
        };
        assert_eq!(actions, vec![SystemAction::ShowWindow]);
    }
}
