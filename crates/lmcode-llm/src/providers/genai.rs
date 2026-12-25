//! Google GenAI (Gemini) provider (streaming).
//!
//! Targets `models/{model}:streamGenerateContent?alt=sse`: SSE chunks carry
//! `candidates[].content.parts[]` (text, `thought: true` reasoning, and
//! `functionCall` tool invocations) plus `usageMetadata`. Mirrors the mapping
//! in `packages/liumir/src/providers/google-genai.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::error::LlmError;
use crate::message::{ContentPart, Message, Role, StreamedMessagePart, ToolCall};
use crate::provider::{
    BoxStream, ChatProvider, FinishReason, GenerateOptions, StreamSummary, StreamedMessage,
};
use crate::providers::ProviderConfig;
use crate::sse::SseParser;
use crate::tool::Tool;
use crate::usage::TokenUsage;

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const API_VERSION: &str = "v1beta";

/// Streaming provider for the Google Generative Language API (Gemini).
pub struct GenaiProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    headers: HashMap<String, String>,
    max_output_size: Option<u64>,
    client: reqwest::Client,
}

impl GenaiProvider {
    pub fn new(config: ProviderConfig) -> Result<Self, LlmError> {
        if config.model.trim().is_empty() {
            return Err(LlmError::Config(format!(
                "provider `{}` has no model selected",
                config.name
            )));
        }
        Ok(Self {
            name: config.name,
            model: config.model,
            base_url: config
                .base_url
                .filter(|url| !url.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key: config.api_key,
            headers: config.headers,
            max_output_size: config.max_output_size,
            client: super::build_http_client(),
        })
    }
}

#[async_trait::async_trait]
impl ChatProvider for GenaiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    async fn generate(
        &self,
        system_prompt: &str,
        tools: &[Tool],
        history: &[Message],
        options: GenerateOptions,
    ) -> Result<StreamedMessage, LlmError> {
        let body = build_request_body_with_options(
            &self.model,
            system_prompt,
            tools,
            history,
            self.max_output_size,
            options.thinking_effort.as_deref(),
        );
        let base = self.base_url.trim_end_matches('/');
        let model = self.model.strip_prefix("models/").unwrap_or(&self.model);
        let url = if base.ends_with("/v1beta") || base.ends_with("/v1") {
            format!("{base}/models/{model}:streamGenerateContent?alt=sse")
        } else {
            format!("{base}/{API_VERSION}/models/{model}:streamGenerateContent?alt=sse")
        };

        let mut headers = reqwest::header::HeaderMap::new();
        super::set_header(&mut headers, "accept", "text/event-stream");
        if let Some(api_key) = options.api_key.as_deref().or(self.api_key.as_deref()) {
            super::set_header(&mut headers, "x-goog-api-key", api_key);
        }
        super::apply_headers(
            &mut headers,
            self.headers.iter().chain(options.headers.iter()),
        );
        let request = self.client.post(&url).headers(headers).json(&body);

        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let retry_after_ms = super::parse_retry_after_ms(response.headers());
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::Api {
                status: status.as_u16(),
                message: extract_error_message(&body),
                retry_after_ms,
            });
        }

        let summary = Arc::new(Mutex::new(StreamSummary::default()));
        let parts = build_parts_stream(response, Arc::clone(&summary));
        Ok(StreamedMessage::new(parts, summary))
    }
}

struct StreamState {
    byte_stream: BoxStream<Result<bytes::Bytes, reqwest::Error>>,
    utf8: crate::sse::Utf8StreamDecoder,
    parser: SseParser,
    pending: VecDeque<Result<StreamedMessagePart, LlmError>>,
    finished: bool,
    summary: Arc<Mutex<StreamSummary>>,
}

fn next_genai_call_id() -> String {
    static PROCESS_SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static NEXT_CALL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seed = *PROCESS_SEED.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos ^ ((std::process::id() as u64).rotate_left(32))
    });
    let seq = NEXT_CALL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("call_{seed:x}_{seq}")
}

pub(crate) fn build_parts_stream(
    response: reqwest::Response,
    summary: Arc<Mutex<StreamSummary>>,
) -> BoxStream<Result<StreamedMessagePart, LlmError>> {
    let state = StreamState {
        byte_stream: Box::pin(response.bytes_stream()),
        utf8: crate::sse::Utf8StreamDecoder::new(),
        parser: SseParser::new(),
        pending: VecDeque::new(),
        finished: false,
        summary,
    };

    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.finished {
                return None;
            }
            match state.byte_stream.next().await {
                None => {
                    let tail = state.utf8.finish();
                    if !tail.is_empty() {
                        for event in state.parser.push(&tail) {
                            handle_sse_data(&mut state, &event.data);
                        }
                    }
                    if let Some(event) = state.parser.finish() {
                        handle_sse_data(&mut state, &event.data);
                    }
                    state.finished = true;
                    if let Some(item) = state.pending.pop_front() {
                        return Some((item, state));
                    }
                    return None;
                }
                Some(Err(error)) => {
                    state.finished = true;
                    return Some((Err(LlmError::Http(error)), state));
                }
                Some(Ok(bytes)) => {
                    let text = state.utf8.push(&bytes);
                    for event in state.parser.push(&text) {
                        handle_sse_data(&mut state, &event.data);
                        if state.finished {
                            break;
                        }
                    }
                }
            }
        }
    }))
}

fn handle_sse_data(state: &mut StreamState, data: &str) {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        if data == "[DONE]" {
            state.finished = true;
        }
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };

    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        let code = error.get("code").and_then(Value::as_u64);
        let err = match code {
            Some(status @ (429 | 500 | 502 | 503 | 504)) => LlmError::Api {
                status: status as u16,
                message,
                retry_after_ms: None,
            },
            _ => LlmError::Stream(message),
        };
        state.pending.push_back(Err(err));
        state.finished = true;
        return;
    }

    if let Some(usage) = value.get("usageMetadata") {
        let candidates = usage["candidatesTokenCount"].as_u64().unwrap_or(0);
        let thoughts = usage["thoughtsTokenCount"].as_u64().unwrap_or(0);
        let mut summary = state.summary.lock().unwrap();
        summary.usage = Some(TokenUsage {
            input_tokens: usage["promptTokenCount"].as_u64().unwrap_or(0),
            output_tokens: candidates.saturating_add(thoughts),
            cache_read_tokens: usage["cachedContentTokenCount"].as_u64(),
            cache_creation_tokens: None,
            input_excludes_cache: false,
        });
    }

    let Some(candidates) = value.get("candidates").and_then(Value::as_array) else {
        return;
    };
    for candidate in candidates {
        if let Some(raw) = candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            let mut summary = state.summary.lock().unwrap();
            summary.finish_reason = Some(map_genai_finish_reason(raw));
            summary.raw_finish_reason = Some(raw.to_string());
        }
        let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in parts {
            let part_signature = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(call) = part.get("functionCall") {
                let name = call["name"].as_str().unwrap_or_default().to_string();
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(next_genai_call_id);
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                        id,
                        name,
                        arguments: serde_json::to_string(&args).ok(),
                        thought_signature: part_signature,
                        stream_index: None,
                    })));
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                let is_thought = part
                    .get("thought")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if text.is_empty() && !(is_thought && part_signature.is_some()) {
                    continue;
                }
                if is_thought {
                    state
                        .pending
                        .push_back(Ok(StreamedMessagePart::Content(ContentPart::Think {
                            think: text.to_string(),
                            encrypted: part_signature,
                            redacted: false,
                            provider: Some("genai".to_string()),
                        })));
                } else {
                    state
                        .pending
                        .push_back(Ok(StreamedMessagePart::Content(ContentPart::Text {
                            text: text.to_string(),
                        })));
                }
            }
        }
    }
}

/// Normalize a Gemini `finishReason` (tool calls keep `completed`, matching
/// the TS mapping — tool usage is detected via `parts[].functionCall`).
fn map_genai_finish_reason(raw: &str) -> FinishReason {
    match raw {
        "STOP" => FinishReason::Completed,
        "MAX_TOKENS" => FinishReason::Truncated,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            FinishReason::Filtered
        }
        _ => FinishReason::Other,
    }
}

#[allow(dead_code)]
pub(crate) fn build_request_body(
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
) -> Value {
    build_request_body_with_options("", system_prompt, tools, history, None, None)
}

pub(crate) fn build_request_body_with_options(
    model: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
    max_output_size: Option<u64>,
    thinking_effort: Option<&str>,
) -> Value {
    let mut body = json!({ "contents": build_contents(history) });
    if !system_prompt.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system_prompt }] });
    }
    let mut gen_config = serde_json::Map::new();
    if let Some(max_out) = max_output_size.filter(|&v| v > 0) {
        gen_config.insert("maxOutputTokens".to_string(), json!(max_out));
    }
    if let Some(raw_effort) = thinking_effort.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw_effort.to_ascii_lowercase();
        let lower_model = model.to_ascii_lowercase();
        let is_gemini_3 = lower_model.contains("gemini-3");
        let is_gemini_25_pro = lower_model.contains("gemini-2.5-pro");
        let thinking_cfg = if is_gemini_3 {
            match lower.as_str() {
                "off" | "none" => {
                    Some(json!({ "thinkingLevel": "MINIMAL", "includeThoughts": false }))
                }
                "low" => Some(json!({ "thinkingLevel": "LOW", "includeThoughts": true })),
                "medium" | "med" => {
                    Some(json!({ "thinkingLevel": "MEDIUM", "includeThoughts": true }))
                }
                "high" | "xhigh" | "max" => {
                    Some(json!({ "thinkingLevel": "HIGH", "includeThoughts": true }))
                }
                _ => None,
            }
        } else {
            match lower.as_str() {
                "off" | "none" => {
                    // Gemini 2.5 Pro rejects thinkingBudget: 0 (minimum is 128).
                    let budget = if is_gemini_25_pro { 128 } else { 0 };
                    Some(json!({ "thinkingBudget": budget, "includeThoughts": false }))
                }
                "low" => Some(json!({ "thinkingBudget": 1024, "includeThoughts": true })),
                "medium" | "med" => {
                    Some(json!({ "thinkingBudget": 4096, "includeThoughts": true }))
                }
                "high" | "xhigh" | "max" => {
                    Some(json!({ "thinkingBudget": 24576, "includeThoughts": true }))
                }
                _ => None,
            }
        };
        if let Some(cfg) = thinking_cfg {
            gen_config.insert("thinkingConfig".to_string(), cfg);
        }
    }
    if !gen_config.is_empty() {
        body["generationConfig"] = Value::Object(gen_config);
    }
    if !tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect::<Vec<_>>()
        }]);
    }
    body
}

fn build_contents(history: &[Message]) -> Vec<Value> {
    // Map synthesized call ids back to tool names for functionResponse.
    let mut call_names: HashMap<String, String> = HashMap::new();
    for message in history {
        for call in &message.tool_calls {
            call_names.insert(call.id.clone(), call.name.clone());
        }
    }

    let mut contents: Vec<Value> = Vec::new();
    for message in history {
        match message.role {
            Role::User | Role::System => {
                // GenAI roles only accept "user" / "model"; historical system
                // messages become user content.
                let mut parts: Vec<Value> = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({ "text": text }));
                            }
                        }
                        ContentPart::ImageUrl { image_url } => {
                            parts.push(convert_media_url(&image_url.url, "image/jpeg"));
                        }
                        ContentPart::VideoUrl { video_url } => {
                            parts.push(convert_media_url(&video_url.url, "video/mp4"));
                        }
                        ContentPart::AudioUrl { audio_url } => {
                            parts.push(convert_media_url(&audio_url.url, "audio/mpeg"));
                        }
                        ContentPart::Think { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    push_content(&mut contents, "user", parts);
                }
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } => parts.push(json!({ "text": text })),
                        ContentPart::Think {
                            think,
                            encrypted,
                            redacted,
                            provider,
                        } => {
                            if *redacted || provider.as_deref().is_some_and(|p| p != "genai") {
                                continue;
                            }
                            let mut thought = json!({ "text": think, "thought": true });
                            if let Some(signature) = encrypted {
                                thought["thoughtSignature"] = json!(signature);
                            }
                            parts.push(thought);
                        }
                        ContentPart::ImageUrl { image_url } => {
                            parts.push(convert_media_url(&image_url.url, "image/jpeg"));
                        }
                        ContentPart::VideoUrl { video_url } => {
                            parts.push(convert_media_url(&video_url.url, "video/mp4"));
                        }
                        ContentPart::AudioUrl { audio_url } => {
                            parts.push(convert_media_url(&audio_url.url, "audio/mpeg"));
                        }
                    }
                }
                for call in &message.tool_calls {
                    let args: Value = call
                        .arguments
                        .as_deref()
                        .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    let mut part_obj =
                        json!({ "functionCall": { "name": call.name, "args": args } });
                    if let Some(sig) = call.thought_signature.as_deref().filter(|s| !s.is_empty()) {
                        part_obj["thoughtSignature"] = json!(sig);
                    }
                    parts.push(part_obj);
                }
                if !parts.is_empty() {
                    push_content(&mut contents, "model", parts);
                }
            }
            Role::Tool => {
                let name = message
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| call_names.get(id))
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let text = message.text();
                let mut parts = vec![json!({
                    "functionResponse": {
                        "name": name,
                        "response": { "result": text },
                    }
                })];
                // Preserve multimodal tool outputs (e.g. ReadMediaFile images)
                // as sibling media parts on the user turn so Gemini sees them.
                for part in &message.content {
                    match part {
                        ContentPart::ImageUrl { image_url } => {
                            parts.push(convert_media_url(&image_url.url, "image/jpeg"));
                        }
                        ContentPart::VideoUrl { video_url } => {
                            parts.push(convert_media_url(&video_url.url, "video/mp4"));
                        }
                        ContentPart::AudioUrl { audio_url } => {
                            parts.push(convert_media_url(&audio_url.url, "audio/mpeg"));
                        }
                        _ => {}
                    }
                }
                push_content(&mut contents, "user", parts);
            }
        }
    }
    if contents.first().and_then(|entry| entry["role"].as_str()) == Some("model") {
        contents.insert(
            0,
            json!({
                "role": "user",
                "parts": [{ "text": "[Conversation context compacted]" }],
            }),
        );
    }
    contents
}

/// Push a content entry, merging into the previous one when roles match.
fn push_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut()
        && last["role"] == role
        && let Some(existing) = last["parts"].as_array_mut()
    {
        existing.extend(parts);
        return;
    }
    contents.push(json!({ "role": role, "parts": parts }));
}

/// Convert a media URL to a Gemini `inlineData`/`fileData` part (mirrors
/// `convertMediaUrl` in the TS provider).
pub(crate) fn convert_media_url(url: &str, fallback_mime_type: &str) -> Value {
    if let Some(rest) = url.strip_prefix("data:") {
        let Some((meta, data)) = rest.split_once(',') else {
            return json!({ "fileData": { "fileUri": url, "mimeType": fallback_mime_type } });
        };
        let mime_type = meta
            .split_once(';')
            .map(|(mime, _)| mime)
            .filter(|mime| !mime.is_empty())
            .unwrap_or(fallback_mime_type);
        return json!({ "inlineData": { "mimeType": mime_type, "data": data } });
    }
    let pathname = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let mut mime_type = fallback_mime_type;
    if pathname.ends_with(".png") {
        mime_type = "image/png";
    } else if pathname.ends_with(".jpg") || pathname.ends_with(".jpeg") {
        mime_type = "image/jpeg";
    } else if pathname.ends_with(".gif") {
        mime_type = "image/gif";
    } else if pathname.ends_with(".webp") {
        mime_type = "image/webp";
    } else if pathname.ends_with(".mp3") || pathname.ends_with(".mpeg") {
        mime_type = "audio/mpeg";
    } else if pathname.ends_with(".wav") {
        mime_type = "audio/wav";
    } else if pathname.ends_with(".ogg") {
        mime_type = "audio/ogg";
    }
    json!({ "fileData": { "fileUri": url, "mimeType": mime_type } })
}

pub(crate) fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(message) = value.pointer("/error/message").and_then(Value::as_str) {
            return message.to_string();
        }
        if let Some(message) = value
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|item| item.pointer("/error/message"))
            .and_then(Value::as_str)
        {
            return message.to_string();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "(empty response body)".to_string()
    } else {
        trimmed.chars().take(500).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_finish_reasons() {
        assert_eq!(map_genai_finish_reason("STOP"), FinishReason::Completed);
        assert_eq!(
            map_genai_finish_reason("MAX_TOKENS"),
            FinishReason::Truncated
        );
        assert_eq!(map_genai_finish_reason("SAFETY"), FinishReason::Filtered);
        assert_eq!(
            map_genai_finish_reason("RECITATION"),
            FinishReason::Filtered
        );
        assert_eq!(
            map_genai_finish_reason("SOMETHING_NEW"),
            FinishReason::Other
        );
    }

    #[test]
    fn builds_contents_with_roles_tools_and_function_responses() {
        let history = vec![
            Message::user("read a.txt"),
            Message::assistant(
                vec![],
                vec![ToolCall::new(
                    "call_1",
                    "Read",
                    Some("{\"path\":\"a.txt\"}".to_string()),
                )],
            ),
            Message::tool_result("call_1", "file-content"),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "done".into(),
                }],
                vec![],
            ),
        ];
        let contents = build_contents(&history);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "read a.txt");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "Read");
        assert_eq!(
            contents[1]["parts"][0]["functionCall"]["args"]["path"],
            "a.txt"
        );
        // Tool result merges into a user content with a functionResponse.
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "Read");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["response"]["result"],
            "file-content"
        );
        assert_eq!(contents[3]["role"], "model");
        assert_eq!(contents[3]["parts"][0]["text"], "done");
    }

    #[test]
    fn merges_consecutive_same_role_contents() {
        let history = vec![
            Message::tool_result("call_1", "a"),
            Message::tool_result("call_2", "b"),
        ];
        // No call-name mapping → both become "unknown", but they must merge.
        let contents = build_contents(&history);
        assert_eq!(contents.len(), 1, "consecutive user contents merge");
        assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn request_body_carries_system_and_tool_declarations() {
        let tools = vec![Tool {
            name: "Read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({"type": "object"}),
        }];
        let body = build_request_body("be nice", &tools, &[Message::user("hi")]);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be nice");
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "Read");
        assert_eq!(body["contents"][0]["role"], "user");
    }

    #[test]
    fn media_urls_convert_to_gemini_parts() {
        assert_eq!(
            convert_media_url("https://x/clip.mp4", "video/mp4"),
            json!({ "fileData": { "fileUri": "https://x/clip.mp4", "mimeType": "video/mp4" } })
        );
        // Extension inference for http(s) URLs (query strings are ignored).
        assert_eq!(
            convert_media_url("https://x/pic.png?token=1", "image/jpeg"),
            json!({ "fileData": { "fileUri": "https://x/pic.png?token=1", "mimeType": "image/png" } })
        );
        // Data URLs become inlineData with the embedded mime type.
        assert_eq!(
            convert_media_url("data:video/mp4;base64,AAAA", "video/mp4"),
            json!({ "inlineData": { "mimeType": "video/mp4", "data": "AAAA" } })
        );
        // Non-data URLs with unknown extensions keep the fallback.
        assert_eq!(
            convert_media_url("ms://file-1", "video/mp4"),
            json!({ "fileData": { "fileUri": "ms://file-1", "mimeType": "video/mp4" } })
        );
        // Audio extensions are inferred too.
        assert_eq!(
            convert_media_url("https://x/song.mp3", "audio/mpeg"),
            json!({ "fileData": { "fileUri": "https://x/song.mp3", "mimeType": "audio/mpeg" } })
        );
        assert_eq!(
            convert_media_url("https://x/voice.ogg", "audio/mpeg"),
            json!({ "fileData": { "fileUri": "https://x/voice.ogg", "mimeType": "audio/ogg" } })
        );
    }

    #[test]
    fn user_messages_with_media_emit_media_parts() {
        let message = Message {
            role: crate::message::Role::User,
            name: None,
            content: vec![
                ContentPart::Text {
                    text: "listen".to_string(),
                },
                ContentPart::AudioUrl {
                    audio_url: crate::message::ImageUrl {
                        url: "ms://audio-1".to_string(),
                        id: Some("audio-1".to_string()),
                    },
                },
            ],
            tool_calls: Vec::new(),
            tool_call_id: None,
            partial: None,
            origin: None,
        };
        let contents = build_contents(std::slice::from_ref(&message));
        let parts = contents[0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "listen");
        assert_eq!(
            parts[1],
            json!({ "fileData": { "fileUri": "ms://audio-1", "mimeType": "audio/mpeg" } })
        );
    }

    #[test]
    fn replays_thought_signature_on_function_calls_and_mints_unique_ids() {
        let mut tc = ToolCall::new("call_sig_1", "Read", Some("{\"path\":\"a.rs\"}".into()));
        tc.thought_signature = Some("sig_opaque_abc".to_string());
        let msg = Message::assistant(vec![], vec![tc]);
        let contents = build_contents(&[Message::user("go"), msg]);
        let model_parts = contents[1]["parts"].as_array().unwrap();
        assert_eq!(model_parts[0]["functionCall"]["name"], "Read");
        assert_eq!(model_parts[0]["thoughtSignature"], "sig_opaque_abc");

        // Two sequential generated call IDs must be distinct and non-colliding.
        let id1 = next_genai_call_id();
        let id2 = next_genai_call_id();
        assert_ne!(id1, id2);
        assert!(id1.starts_with("call_"));
    }

    #[test]
    fn gemini_25_pro_off_clamps_budget_and_non_object_args_normalize_to_object() {
        let body = build_request_body_with_options(
            "gemini-2.5-pro",
            "",
            &[],
            &[
                Message::user("go"),
                Message::assistant(vec![], vec![ToolCall::new("c1", "Read", Some("[]".into()))]),
            ],
            None,
            Some("off"),
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            128
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"],
            json!({})
        );
    }

    #[test]
    fn usage_metadata_includes_thoughts_token_count_in_output_tokens() {
        let summary = Arc::new(Mutex::new(StreamSummary::default()));
        let mut state = StreamState {
            byte_stream: Box::pin(futures_util::stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            finished: false,
            summary: Arc::clone(&summary),
        };
        handle_sse_data(
            &mut state,
            r#"{"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":40,"thoughtsTokenCount":260,"cachedContentTokenCount":25}}"#,
        );
        let usage = summary.lock().unwrap().usage.expect("usage recorded");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 300);
        assert_eq!(usage.cache_read_tokens, Some(25));
    }
}
