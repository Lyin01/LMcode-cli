//! Incremental Server-Sent Events parser.
//!
//! Hand-rolled because the streaming providers only need the `data` payloads
//! and a tiny, testable surface beats another dependency. Handles `\n` and
//! `\r\n` frame separators, multi-line `data` fields, comment lines, and
//! fields split across network chunks.

/// One complete SSE event.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    /// Value of the `event:` field, when present.
    pub event: Option<String>,
    /// Joined `data:` field values (multiple lines joined with `\n`).
    pub data: String,
}

/// Stateful UTF-8 stream decoder that carries incomplete trailing multi-byte
/// sequences (1–3 bytes) across chunk boundaries so CJK/emoji characters split
/// across network reads are never corrupted into `\u{FFFD}`.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        out.push_str(
                            std::str::from_utf8(&self.pending[..valid_up_to])
                                .expect("valid utf-8 prefix"),
                        );
                    }
                    match error.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid_up_to + invalid_len);
                        }
                        None => {
                            self.pending.drain(..valid_up_to);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let tail = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        tail
    }
}

/// Incremental parser: feed raw text chunks, receive complete events.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: String,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of text and return every complete event it produced.
    ///
    /// Incomplete trailing data stays buffered until the next chunk.
    pub fn push(&mut self, chunk: &str) -> Vec<SseEvent> {
        self.buffer.push_str(chunk);
        if self.buffer.contains("\r\n") {
            // CRLF only ever separates SSE lines; JSON payloads escape real
            // carriage returns as the two-character sequence `\r`, so a plain
            // replacement is safe and keeps frame scanning simple.
            self.buffer = self.buffer.replace("\r\n", "\n");
        }

        let mut events = Vec::new();
        while let Some(frame_end) = self.buffer.find("\n\n") {
            let frame: String = self.buffer[..frame_end].to_string();
            self.buffer.drain(..frame_end + 2);
            if let Some(event) = parse_frame(&frame) {
                events.push(event);
            }
        }
        events
    }

    /// Flush any remaining buffered frame at EOF when the server closed the
    /// stream without a trailing blank line (`\n\n`).
    pub fn finish(&mut self) -> Option<SseEvent> {
        if self.buffer.is_empty() {
            return None;
        }
        if self.buffer.contains("\r\n") {
            self.buffer = self.buffer.replace("\r\n", "\n");
        }
        let frame = std::mem::take(&mut self.buffer);
        parse_frame(&frame)
    }
}

fn parse_frame(frame: &str) -> Option<SseEvent> {
    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for line in frame.split('\n') {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => event_name = Some(value.to_string()),
            "data" => data_lines.push(value),
            // `id` and `retry` fields are not needed by the providers.
            _ => {}
        }
    }

    if data_lines.is_empty() && event_name.is_none() {
        return None;
    }
    Some(SseEvent {
        event: event_name,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_single_event() {
        let mut parser = SseParser::new();
        let events = parser.push("data: hello\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[0].event, None);
    }

    #[test]
    fn buffers_events_split_across_chunks() {
        let mut parser = SseParser::new();
        assert!(parser.push("data: {\"a\":").is_empty());
        let events = parser.push("1}\n\ndata: second\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].data, "second");
    }

    #[test]
    fn joins_multiline_data_fields() {
        let mut parser = SseParser::new();
        let events = parser.push("data: line one\ndata: line two\n\n");
        assert_eq!(events[0].data, "line one\nline two");
    }

    #[test]
    fn handles_crlf_and_comments() {
        let mut parser = SseParser::new();
        let events = parser.push(": keep-alive\r\nevent: ping\r\ndata: pong\r\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("ping"));
        assert_eq!(events[0].data, "pong");
    }

    #[test]
    fn utf8_stream_decoder_preserves_multibyte_chars_across_chunks() {
        let sample = "你好世界🚀done";
        let raw = sample.as_bytes();
        let mut decoder = Utf8StreamDecoder::new();
        let mut out = String::new();
        for chunk in raw.chunks(2) {
            out.push_str(&decoder.push(chunk));
        }
        out.push_str(&decoder.finish());
        assert_eq!(out, sample);
    }

    #[test]
    fn parses_done_sentinel() {
        let mut parser = SseParser::new();
        let events = parser.push("data: [DONE]\n\n");
        assert_eq!(events[0].data, "[DONE]");
    }

    #[test]
    fn finish_flushes_trailing_frame_without_blank_line() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .push("event: message_delta\ndata: {\"ok\":true}")
                .is_empty()
        );
        let flushed = parser.finish().expect("trailing frame should flush");
        assert_eq!(flushed.event.as_deref(), Some("message_delta"));
        assert_eq!(flushed.data, "{\"ok\":true}");
        assert!(parser.finish().is_none());
    }
}
