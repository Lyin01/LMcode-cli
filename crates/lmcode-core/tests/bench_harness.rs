//! Local performance harness for the agent turn loop.
//!
//! Legacy-vs-Rust throughput parity cannot be asserted automatically: the
//! legacy stack needs a Node runtime plus live provider credentials, and LLM
//! sampling is nondeterministic, so wall-clock comparisons are not
//! reproducible. Instead this harness pins a reproducible *floor* for the
//! Rust turn loop against a scripted provider.
//!
//! Run with:
//! `cargo test -p lmcode-core --release --test bench_harness -- --nocapture`

use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use lmcode_core::agent::{Agent, TurnUi};
use lmcode_llm::LlmError;
use lmcode_llm::message::{ContentPart, Message, StreamedMessagePart};
use lmcode_llm::provider::{
    BoxStream, ChatProvider, FinishReason, GenerateOptions, StreamSummary, StreamedMessage,
};
use lmcode_llm::tool::Tool as ToolDefinition;

/// Answers every `generate` with one short text part and a Completed finish.
struct ScriptedProvider;

#[async_trait]
impl ChatProvider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    fn model_name(&self) -> &str {
        "scripted-model"
    }

    async fn generate(
        &self,
        _system_prompt: &str,
        _tools: &[ToolDefinition],
        _history: &[Message],
        _options: GenerateOptions,
    ) -> Result<StreamedMessage, LlmError> {
        let parts = vec![StreamedMessagePart::Content(ContentPart::Text {
            text: "ok".to_string(),
        })];
        let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
            Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
        let summary = StreamSummary {
            finish_reason: Some(FinishReason::Completed),
            ..StreamSummary::default()
        };
        Ok(StreamedMessage::new(stream, Arc::new(Mutex::new(summary))))
    }
}

/// Counts deltas; ignores everything else.
struct CountingUi {
    deltas: usize,
}

#[async_trait]
impl TurnUi for CountingUi {
    async fn text_delta(&mut self, _text: &str) {
        self.deltas += 1;
    }

    async fn think_delta(&mut self, _text: &str) {}

    async fn tool_start(&mut self, _id: &str, _name: &str, _arguments: &str) {}

    async fn tool_end(&mut self, _id: &str, _name: &str, _ok: bool, _result: &str) {}

    async fn approve(&mut self, _name: &str, _arguments: &str) -> bool {
        true
    }

    async fn notice(&mut self, _message: &str) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_loop_throughput_floor() {
    const TURNS: usize = 500;
    let cwd = std::env::temp_dir();
    let mut agent = Agent::new(
        Arc::new(ScriptedProvider),
        Vec::new(),
        "bench".to_string(),
        cwd,
    );

    let start = Instant::now();
    let mut ui = CountingUi { deltas: 0 };
    for _ in 0..TURNS {
        agent.run_turn("bench", &mut ui).await.expect("turn");
    }
    let elapsed = start.elapsed();
    let per_turn = elapsed.as_secs_f64() / TURNS as f64;
    let turns_per_sec = 1.0 / per_turn;
    println!(
        "bench: {TURNS} scripted turns in {elapsed:?} \
         ({turns_per_sec:.1} turns/sec, {:.1} µs/turn, {} deltas)",
        per_turn * 1e6,
        ui.deltas
    );
    assert_eq!(ui.deltas, TURNS, "every turn must stream its text delta");
    // Generous floor: the scripted loop is pure in-process work; anything
    // slower than 20 ms/turn on a dev machine indicates a regression.
    assert!(
        per_turn < 0.020,
        "turn loop regression: {:.3} ms/turn (floor: 20 ms/turn)",
        per_turn * 1e3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_concurrent_safe_tools_execute_in_parallel_and_preserve_order() {
    use lmcode_core::tools::Tool;
    use lmcode_llm::message::ToolCall;
    use std::collections::VecDeque;

    struct SlowReadTool;

    #[async_trait]
    impl Tool for SlowReadTool {
        fn name(&self) -> &str {
            "SlowRead"
        }
        fn description(&self) -> &str {
            "Simulated 45ms concurrent-safe read tool"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "id": { "type": "integer" } }
            })
        }
        fn requires_approval(&self) -> bool {
            false
        }
        fn read_only(&self) -> bool {
            true
        }
        fn concurrent_safe(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            arguments: &serde_json::Value,
            _cwd: &std::path::Path,
        ) -> Result<String, String> {
            let id = arguments["id"].as_u64().unwrap_or(0);
            tokio::time::sleep(std::time::Duration::from_millis(45)).await;
            Ok(format!("read-{id}"))
        }
    }

    struct BatchProvider {
        turns: Mutex<VecDeque<Vec<StreamedMessagePart>>>,
    }

    #[async_trait]
    impl ChatProvider for BatchProvider {
        fn name(&self) -> &str {
            "batch"
        }
        fn model_name(&self) -> &str {
            "batch-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            _history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            let parts = self.turns.lock().unwrap().pop_front().unwrap_or_default();
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
                Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
            Ok(StreamedMessage::new(
                stream,
                Arc::new(Mutex::new(StreamSummary {
                    finish_reason: Some(FinishReason::Completed),
                    ..StreamSummary::default()
                })),
            ))
        }
    }

    let calls: Vec<StreamedMessagePart> = (0..8)
        .map(|i| {
            StreamedMessagePart::ToolCall(ToolCall {
                id: format!("c{i}"),
                name: "SlowRead".to_string(),
                arguments: Some(format!(r#"{{"id":{i}}}"#)),
                thought_signature: None,
                stream_index: Some(i),
            })
        })
        .collect();

    let provider = Arc::new(BatchProvider {
        turns: Mutex::new(VecDeque::from(vec![
            calls,
            vec![StreamedMessagePart::Content(ContentPart::Text {
                text: "done".to_string(),
            })],
        ])),
    });
    let mut agent = Agent::new(
        provider,
        vec![Arc::new(SlowReadTool)],
        "bench".to_string(),
        std::env::temp_dir(),
    );
    let mut ui = CountingUi { deltas: 0 };

    let start = Instant::now();
    agent.run_turn("read 8 files", &mut ui).await.expect("turn");
    let elapsed = start.elapsed();
    println!("bench: 8 x 45ms concurrent-safe tools completed in {elapsed:?}");

    // Serial would take >= 360ms; parallel should finish well under 250ms.
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "expected parallel tool batching, took {elapsed:?}"
    );
    let tool_results: Vec<String> = agent
        .history()
        .iter()
        .filter(|m| m.role == lmcode_llm::message::Role::Tool)
        .map(Message::text)
        .collect();
    let expected: Vec<String> = (0..8).map(|i| format!("read-{i}")).collect();
    assert_eq!(
        tool_results, expected,
        "parallel results must stay in call order"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn kv_cache_prefix_stays_static_and_idle_state_gated_tools_are_omitted() {
    use lmcode_core::tools::Tool;
    use lmcode_llm::message::ToolCall;
    use std::collections::VecDeque;

    struct InspectProvider {
        turns: Mutex<VecDeque<Vec<StreamedMessagePart>>>,
        systems: Mutex<Vec<String>>,
        tool_lists: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl ChatProvider for InspectProvider {
        fn name(&self) -> &str {
            "inspect"
        }
        fn model_name(&self) -> &str {
            "inspect-model"
        }
        async fn generate(
            &self,
            system_prompt: &str,
            tools: &[ToolDefinition],
            _history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            self.systems.lock().unwrap().push(system_prompt.to_string());
            self.tool_lists
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.name.clone()).collect());
            let parts = self.turns.lock().unwrap().pop_front().unwrap_or_default();
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
                Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
            Ok(StreamedMessage::new(
                stream,
                Arc::new(Mutex::new(StreamSummary {
                    finish_reason: Some(FinishReason::Completed),
                    ..StreamSummary::default()
                })),
            ))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let plan_handle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::plan::PlanMode::default(),
    ));
    let goal_handle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::goal::GoalMode::with_path(tmp.path().join("goal.json")),
    ));
    let cron_handle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::cron::CronStore::with_dir(tmp.path().join("cron")),
    ));
    let bg = Arc::new(lmcode_core::background::BackgroundTaskManager::new(
        tmp.path().join("tasks"),
    ));

    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(lmcode_core::tools::ReadTool),
        Arc::new(lmcode_core::tools::planning::EnterPlanModeTool::new(
            Arc::clone(&plan_handle),
        )),
        Arc::new(lmcode_core::tools::planning::ExitPlanModeTool::new(
            Arc::clone(&plan_handle),
        )),
        Arc::new(lmcode_core::tools::goal::CreateGoalTool::new(Arc::clone(
            &goal_handle,
        ))),
        Arc::new(lmcode_core::tools::goal::GetGoalTool::new(Arc::clone(
            &goal_handle,
        ))),
        Arc::new(lmcode_core::tools::goal::SetGoalBudgetTool::new(
            Arc::clone(&goal_handle),
        )),
        Arc::new(lmcode_core::tools::goal::UpdateGoalTool::new(Arc::clone(
            &goal_handle,
        ))),
        Arc::new(lmcode_core::tools::goal::WriteGoalNoteTool::new(
            Arc::clone(&goal_handle),
        )),
        Arc::new(lmcode_core::tools::cron::CronCreateTool::new(Arc::clone(
            &cron_handle,
        ))),
        Arc::new(lmcode_core::tools::cron::CronDeleteTool::new(Arc::clone(
            &cron_handle,
        ))),
        Arc::new(lmcode_core::tools::cron::CronListTool::new(Arc::clone(
            &cron_handle,
        ))),
        Arc::new(lmcode_core::tools::TaskListTool::new(Arc::clone(&bg))),
        Arc::new(lmcode_core::tools::task_output::TaskOutputTool::new(
            Arc::clone(&bg),
        )),
        Arc::new(lmcode_core::tools::TaskStopTool::new(Arc::clone(&bg))),
    ];

    let provider = Arc::new(InspectProvider {
        turns: Mutex::new(VecDeque::from(vec![
            vec![StreamedMessagePart::ToolCall(ToolCall {
                id: "call_plan".to_string(),
                name: "EnterPlanMode".to_string(),
                arguments: Some("{}".to_string()),
                thought_signature: None,
                stream_index: Some(0),
            })],
            vec![StreamedMessagePart::Content(ContentPart::Text {
                text: "planning".to_string(),
            })],
        ])),
        systems: Mutex::new(Vec::new()),
        tool_lists: Mutex::new(Vec::new()),
    });

    let mut agent = Agent::new(
        Arc::clone(&provider) as Arc<dyn ChatProvider>,
        tools,
        "STATIC-SYSTEM-PROMPT".to_string(),
        tmp.path().to_path_buf(),
    );
    agent.attach_plan(Arc::clone(&plan_handle));
    agent.attach_goal(Arc::clone(&goal_handle));
    agent.attach_cron(Arc::clone(&cron_handle));

    let mut ui = CountingUi { deltas: 0 };
    agent.run_turn("start planning", &mut ui).await.unwrap();

    let systems = provider.systems.lock().unwrap();
    assert_eq!(systems.len(), 2);
    assert_eq!(systems[0], "STATIC-SYSTEM-PROMPT");
    assert_eq!(
        systems[1], "STATIC-SYSTEM-PROMPT",
        "system prompt must stay byte-identical when plan mode activates"
    );

    let tool_lists = provider.tool_lists.lock().unwrap();
    // Step 1 (idle): all 10 state-gated tools omitted.
    assert_eq!(
        tool_lists[0],
        vec!["Read", "EnterPlanMode", "CreateGoal", "CronCreate"]
    );
    // Step 2 (plan active): base prefix unchanged, ExitPlanMode unlocked at tail!
    assert_eq!(
        tool_lists[1],
        vec![
            "Read",
            "EnterPlanMode",
            "CreateGoal",
            "CronCreate",
            "ExitPlanMode"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn memo_store_preference_version_gating_stays_fast_over_50_turns() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(lmcode_memory::MemoStore::open(&tmp.path().join("memos.sqlite")).unwrap());
    let pref = lmcode_memory::MemoryMemo::new(
        "all sessions",
        "use concise replies",
        "recorded",
        "s1",
        "",
        lmcode_memory::MemoKind::Preference,
        vec![],
    );
    store.append(&pref).unwrap();

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider),
        Vec::new(),
        "bench".to_string(),
        tmp.path().to_path_buf(),
    );
    agent.attach_memo_store(store);
    let mut ui = CountingUi { deltas: 0 };

    let start = Instant::now();
    for i in 0..50 {
        agent
            .run_turn(&format!("turn {i}"), &mut ui)
            .await
            .expect("turn");
    }
    let elapsed = start.elapsed();
    println!("bench: 50 turns with attached MemoStore completed in {elapsed:?}");
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "50-turn MemoStore overhead regression: {elapsed:?}"
    );
}
