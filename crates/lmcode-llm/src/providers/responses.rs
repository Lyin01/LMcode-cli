//! OpenAI Responses provider (streaming).
//!
//! Targets the `/responses` SSE protocol (`response.*` events) used by the
//! newer OpenAI API and compatible gateways. Mirrors the mapping in
//! `packages/liumir/src/providers/openai-responses.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::error::LlmError;
use crate::generate::map_finish_reason;
use crate::message::{ContentPart, Message, Role, StreamedMessagePart, ToolCall};
use crate::provider::{
    BoxStream, ChatProvider, FinishReason, GenerateOptions, StreamSummary, StreamedMessage,
};
use crate::providers::ProviderConfig;
use crate::sse::{SseEvent, SseParser};
use crate::tool::Tool;
use crate::usage::TokenUsage;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Streaming provider for the OpenAI Responses API.
pub struct ResponsesProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    headers: HashMap<String, String>,
    max_output_size: Option<u64>,
    client: reqwest::Client,
}

impl ResponsesProvider {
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
impl ChatProvider for ResponsesProvider {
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
            &self.base_url,
            system_prompt,
            tools,
            history,
            self.max_output_size,
            options.thinking_effort.as_deref(),
        );
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));

        let mut headers = reqwest::header::HeaderMap::new();
        super::set_header(&mut headers, "accept", "text/event-stream");
        if let Some(api_key) = options.api_key.as_deref().or(self.api_key.as_deref()) {
            super::set_header(&mut headers, "authorization", &format!("Bearer {api_key}"));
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
    /// Slots for which a `ToolCall` header has already been emitted via `.added`.
    tool_calls_added: std::collections::HashSet<u64>,
    /// Slots for which function_call arguments have already been emitted
    /// via `.added` or `.delta`, so `.done` only backfills missing arguments.
    tool_args_emitted: std::collections::HashSet<u64>,
    /// `call_id` / `item_id` -> assigned slot (for gateways omitting `output_index`).
    tool_call_id_to_slot: HashMap<String, u64>,
    /// Most recent function_call slot when neither `output_index` nor id is present.
    last_tool_slot: Option<u64>,
    /// Synthetic slot counter used only when `output_index` is absent.
    next_synthetic_slot: u64,
    finished: bool,
    summary: Arc<Mutex<StreamSummary>>,
}

fn build_parts_stream(
    response: reqwest::Response,
    summary: Arc<Mutex<StreamSummary>>,
) -> BoxStream<Result<StreamedMessagePart, LlmError>> {
    let state = StreamState {
        byte_stream: Box::pin(response.bytes_stream()),
        utf8: crate::sse::Utf8StreamDecoder::new(),
        parser: SseParser::new(),
        pending: VecDeque::new(),
        tool_calls_added: std::collections::HashSet::new(),
        tool_args_emitted: std::collections::HashSet::new(),
        tool_call_id_to_slot: HashMap::new(),
        last_tool_slot: None,
        next_synthetic_slot: 10_000,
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
                            handle_sse_event(&mut state, &event);
                        }
                    }
                    if let Some(event) = state.parser.finish() {
                        handle_sse_event(&mut state, &event);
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
                        handle_sse_event(&mut state, &event);
                        if state.finished {
                            break;
                        }
                    }
                }
            }
        }
    }))
}

fn alloc_responses_slot(
    state: &mut StreamState,
    output_index: Option<u64>,
    call_id: Option<&str>,
    item_id: Option<&str>,
) -> u64 {
    let slot = match output_index {
        Some(idx) => idx,
        None => {
            while state.tool_calls_added.contains(&state.next_synthetic_slot)
                || state.tool_args_emitted.contains(&state.next_synthetic_slot)
            {
                state.next_synthetic_slot = state.next_synthetic_slot.saturating_add(1);
            }
            let idx = state.next_synthetic_slot;
            state.next_synthetic_slot = state.next_synthetic_slot.saturating_add(1);
            idx
        }
    };
    if let Some(cid) = call_id.filter(|s| !s.is_empty()) {
        state.tool_call_id_to_slot.insert(cid.to_string(), slot);
    }
    if let Some(iid) = item_id.filter(|s| !s.is_empty()) {
        state.tool_call_id_to_slot.insert(iid.to_string(), slot);
    }
    state.last_tool_slot = Some(slot);
    slot
}

fn lookup_responses_slot(
    state: &StreamState,
    output_index: Option<u64>,
    call_id: Option<&str>,
    item_id: Option<&str>,
) -> Option<u64> {
    if let Some(idx) = output_index {
        return Some(idx);
    }
    if let Some(cid) = call_id.filter(|s| !s.is_empty())
        && let Some(&slot) = state.tool_call_id_to_slot.get(cid)
    {
        return Some(slot);
    }
    if let Some(iid) = item_id.filter(|s| !s.is_empty())
        && let Some(&slot) = state.tool_call_id_to_slot.get(iid)
    {
        return Some(slot);
    }
    state.last_tool_slot
}

fn handle_sse_event(state: &mut StreamState, event: &SseEvent) {
    let data = event.data.trim();
    if data.is_empty() {
        return;
    }
    let value: Value = match serde_json::from_str(data) {
        Ok(value) => value,
        Err(_) => return,
    };

    match value["type"].as_str().unwrap_or_default() {
        "response.created" | "response.in_progress" => {
            if let Some(id) = value["response"]["id"].as_str().filter(|id| !id.is_empty()) {
                state.summary.lock().unwrap().id = Some(id.to_string());
            }
        }
        "response.output_text.delta" => {
            if let Some(delta) = value["delta"].as_str().filter(|delta| !delta.is_empty()) {
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::Content(ContentPart::Text {
                        text: delta.to_string(),
                    })));
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = value["delta"].as_str().filter(|delta| !delta.is_empty()) {
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::Content(ContentPart::Think {
                        think: delta.to_string(),
                        encrypted: None,
                        redacted: false,
                        provider: Some("openai-responses".to_string()),
                    })));
            }
        }
        "response.output_item.added" => {
            let item = &value["item"];
            if item["type"] == "function_call" {
                let slot = alloc_responses_slot(
                    state,
                    value["output_index"].as_u64(),
                    item["call_id"].as_str(),
                    item["id"].as_str(),
                );
                let initial_args = item["arguments"]
                    .as_str()
                    .filter(|arguments| !arguments.is_empty())
                    .map(str::to_string);
                state.tool_calls_added.insert(slot);
                if initial_args.is_some() {
                    state.tool_args_emitted.insert(slot);
                }
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                        id: item["call_id"].as_str().unwrap_or_default().to_string(),
                        name: item["name"].as_str().unwrap_or_default().to_string(),
                        arguments: initial_args,
                        thought_signature: None,
                        // Parallel calls get distinct slots; deltas route by the same key.
                        stream_index: Some(slot),
                    })));
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(delta) = value["delta"].as_str().filter(|delta| !delta.is_empty()) {
                let slot = lookup_responses_slot(
                    state,
                    value["output_index"].as_u64(),
                    value["call_id"].as_str(),
                    value["item_id"].as_str(),
                );
                if let Some(idx) = slot {
                    state.tool_args_emitted.insert(idx);
                }
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::ToolCallDelta {
                        arguments_part: Some(delta.to_string()),
                        index: slot,
                    }));
            }
        }
        "response.function_call_arguments.done" => {
            let slot = lookup_responses_slot(
                state,
                value["output_index"].as_u64(),
                value["call_id"].as_str(),
                value["item_id"].as_str(),
            );
            let already = slot.is_some_and(|idx| state.tool_args_emitted.contains(&idx));
            if !already
                && let Some(args) = value["arguments"].as_str().filter(|args| !args.is_empty())
            {
                if let Some(idx) = slot {
                    state.tool_args_emitted.insert(idx);
                }
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::ToolCallDelta {
                        arguments_part: Some(args.to_string()),
                        index: slot,
                    }));
            }
        }
        "response.output_item.done" => {
            let item = &value["item"];
            if item["type"] == "reasoning"
                && let Some(encrypted) = item["encrypted_content"]
                    .as_str()
                    .filter(|encrypted| !encrypted.is_empty())
            {
                // Attaches to the preceding thinking run via merge.
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::Content(ContentPart::Think {
                        think: String::new(),
                        encrypted: Some(encrypted.to_string()),
                        redacted: false,
                        provider: Some("openai-responses".to_string()),
                    })));
            } else if item["type"] == "function_call" {
                let existing_slot = lookup_responses_slot(
                    state,
                    value["output_index"].as_u64(),
                    item["call_id"].as_str(),
                    item["id"].as_str(),
                );
                let was_added = existing_slot.is_some_and(|s| state.tool_calls_added.contains(&s));
                let args = item["arguments"]
                    .as_str()
                    .filter(|args| !args.is_empty())
                    .map(str::to_string);
                if !was_added {
                    // Gateway skipped `response.output_item.added` and materialized
                    // the call only in `.done`: emit a full ToolCall header+args.
                    let slot = alloc_responses_slot(
                        state,
                        value["output_index"].as_u64(),
                        item["call_id"].as_str(),
                        item["id"].as_str(),
                    );
                    state.tool_calls_added.insert(slot);
                    if args.is_some() {
                        state.tool_args_emitted.insert(slot);
                    }
                    state
                        .pending
                        .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                            id: item["call_id"].as_str().unwrap_or_default().to_string(),
                            name: item["name"].as_str().unwrap_or_default().to_string(),
                            arguments: args,
                            thought_signature: None,
                            stream_index: Some(slot),
                        })));
                } else if let Some(slot) = existing_slot
                    && !state.tool_args_emitted.contains(&slot)
                    && let Some(args) = args
                {
                    state.tool_args_emitted.insert(slot);
                    state
                        .pending
                        .push_back(Ok(StreamedMessagePart::ToolCallDelta {
                            arguments_part: Some(args),
                            index: Some(slot),
                        }));
                }
            }
        }
        "response.completed" | "response.incomplete" => {
            let response = &value["response"];
            let usage = &response["usage"];
            if !usage.is_null() {
                state.summary.lock().unwrap().usage = Some(TokenUsage {
                    input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                    output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                    cache_read_tokens: usage["input_tokens_details"]["cached_tokens"].as_u64(),
                    cache_creation_tokens: None,
                    input_excludes_cache: false,
                });
            }
            let mut summary = state.summary.lock().unwrap();
            if value["type"] == "response.incomplete" {
                let reason = response["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or("max_output_tokens");
                summary.finish_reason = Some(map_finish_reason(reason));
                summary.raw_finish_reason = Some(reason.to_string());
            } else {
                summary.finish_reason = Some(FinishReason::Completed);
                summary.raw_finish_reason = Some("completed".to_string());
            }
            drop(summary);
            state.finished = true;
        }
        "response.failed" => {
            let code = value["response"]["error"]["code"]
                .as_str()
                .unwrap_or_default();
            let message = value["response"]["error"]["message"]
                .as_str()
                .unwrap_or("response failed")
                .to_string();
            state
                .pending
                .push_back(Err(responses_sse_error(code, message)));
            state.finished = true;
        }
        "error" => {
            let code = value["code"]
                .as_str()
                .or_else(|| value["error"]["code"].as_str())
                .or_else(|| value["error"]["type"].as_str())
                .unwrap_or_default();
            let message = value["message"]
                .as_str()
                .or_else(|| value["error"]["message"].as_str())
                .unwrap_or("stream error")
                .to_string();
            state
                .pending
                .push_back(Err(responses_sse_error(code, message)));
            state.finished = true;
        }
        _ => {}
    }
}

#[allow(dead_code)]
fn build_request_body(
    model: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
) -> Value {
    build_request_body_with_options(
        model,
        DEFAULT_BASE_URL,
        system_prompt,
        tools,
        history,
        None,
        None,
    )
}

fn build_request_body_with_options(
    model: &str,
    base_url: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
    max_output_size: Option<u64>,
    thinking_effort: Option<&str>,
) -> Value {
    let mut body = json!({
        "model": model,
        "input": build_input(history),
        "stream": true,
        "store": false,
    });
    if let Some(max_out) = max_output_size.filter(|&v| v > 0) {
        body["max_output_tokens"] = json!(max_out);
    }
    if !super::is_explicit_non_reasoning_openai_model(model) {
        let thinking_disabled = thinking_effort.is_some_and(|e| {
            let lower = e.trim().to_ascii_lowercase();
            lower == "off" || lower == "none"
        });
        let mut effort = thinking_effort
            .and_then(|e| super::gateway_aware_reasoning_effort(e, model, Some(base_url)));
        if effort.is_none() && super::is_glm5_model(model) {
            effort = Some("low");
        }
        if effort.is_none() && !thinking_disabled && super::is_deepseek_flash_model(model) {
            effort = Some("low");
        }
        if let Some(effort) = effort {
            body["reasoning"] = json!({
                "effort": effort,
                "summary": "auto",
            });
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
    }
    if !system_prompt.is_empty() {
        body["instructions"] = json!(system_prompt);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect(),
        );
    }
    body
}

fn build_input(history: &[Message]) -> Vec<Value> {
    let mut items = Vec::new();
    for message in history {
        match message.role {
            Role::User => {
                let mut content: Vec<Value> = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } if !text.is_empty() => {
                            content.push(json!({ "type": "input_text", "text": text }));
                        }
                        ContentPart::ImageUrl { image_url } => {
                            content.push(json!({
                                "type": "input_image",
                                "image_url": image_url.url,
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
            }
            Role::System => {
                let text = message.text();
                if !text.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": format!("<system>{text}</system>") }],
                    }));
                }
            }
            Role::Assistant => {
                // Round-trip encrypted reasoning items minted by OpenAI Responses API
                // so stateless (`store: false`) multi-step tool loops keep reasoning continuity.
                for part in &message.content {
                    if let ContentPart::Think {
                        think,
                        encrypted: Some(enc),
                        provider,
                        ..
                    } = part
                        && !enc.is_empty()
                        && provider.as_deref() == Some("openai-responses")
                    {
                        let summary = if think.is_empty() {
                            Vec::new()
                        } else {
                            vec![json!({ "type": "summary_text", "text": think })]
                        };
                        items.push(json!({
                            "type": "reasoning",
                            "encrypted_content": enc,
                            "summary": summary,
                        }));
                    }
                }
                let text = message.text();
                if !text.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
                for call in &message.tool_calls {
                    items.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments.clone().unwrap_or_default(),
                    }));
                }
            }
            Role::Tool => {
                let has_images = message
                    .content
                    .iter()
                    .any(|part| matches!(part, ContentPart::ImageUrl { .. }));
                let output = if has_images {
                    let parts: Vec<Value> = message
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } if !text.is_empty() => {
                                Some(json!({ "type": "input_text", "text": text }))
                            }
                            ContentPart::ImageUrl { image_url } => {
                                Some(json!({ "type": "input_image", "image_url": image_url.url }))
                            }
                            _ => None,
                        })
                        .collect();
                    Value::Array(parts)
                } else {
                    json!(message.text())
                };
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "output": output,
                }));
            }
        }
    }
    items
}

fn responses_sse_error(code: &str, message: String) -> LlmError {
    match code {
        "rate_limit_exceeded" | "rate_limit_error" => LlmError::Api {
            status: 429,
            message,
            retry_after_ms: None,
        },
        "overloaded" | "overloaded_error" => LlmError::Api {
            status: 529,
            message,
            retry_after_ms: None,
        },
        "server_error" | "service_unavailable" | "internal_error" => LlmError::Api {
            status: 503,
            message,
            retry_after_ms: None,
        },
        "context_length_exceeded" => LlmError::Api {
            status: 400,
            message,
            retry_after_ms: None,
        },
        _ => LlmError::Stream(message),
    }
}

fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body)
        && let Some(message) = value.pointer("/error/message").and_then(Value::as_str)
    {
        return message.to_string();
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
    fn builds_input_items_for_a_tool_round_trip() {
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
        ];
        let items = build_input(&history);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"][0]["type"], "input_text");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["call_id"], "call_1");
        assert_eq!(items[1]["name"], "Read");
        assert_eq!(items[2]["type"], "function_call_output");
        assert_eq!(items[2]["call_id"], "call_1");
        assert_eq!(items[2]["output"], "file-content");
    }

    #[test]
    fn request_body_uses_instructions_and_flat_tools() {
        let tools = vec![Tool {
            name: "Read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({"type": "object"}),
        }];
        let body = build_request_body("gpt-5", "be nice", &tools, &[Message::user("hi")]);
        assert_eq!(body["instructions"], "be nice");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "Read");
        assert!(body["tools"][0].get("function").is_none());
    }

    #[test]
    fn thinking_requests_encrypted_content_and_replays_reasoning_items() {
        let history = vec![
            Message::user("solve"),
            Message::assistant(
                vec![
                    ContentPart::Think {
                        think: "summary step".to_string(),
                        encrypted: Some("enc_blob_123".to_string()),
                        redacted: false,
                        provider: Some("openai-responses".to_string()),
                    },
                    ContentPart::Text {
                        text: "answer".to_string(),
                    },
                ],
                vec![],
            ),
        ];
        let body = build_request_body_with_options(
            "gpt-5.6-luna",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &history,
            Some(128_000),
            Some("max"),
        );
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["input"][1]["type"], "reasoning");
        assert_eq!(body["input"][1]["encrypted_content"], "enc_blob_123");

        // Explicit non-reasoning OpenAI models (gpt-4o / gpt-4.1) must NOT receive
        // `reasoning` or `include` fields, preventing HTTP 400 errors.
        let gpt4o = build_request_body_with_options(
            "gpt-4o",
            "https://api.openai.com/v1",
            "",
            &[],
            &[Message::user("hi")],
            None,
            Some("high"),
        );
        assert!(gpt4o.get("reasoning").is_none());
        assert!(gpt4o.get("include").is_none());
    }

    #[test]
    fn missing_output_index_does_not_duplicate_args_and_done_only_call_is_emitted() {
        let mut state = StreamState {
            byte_stream: Box::pin(futures_util::stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            tool_calls_added: std::collections::HashSet::new(),
            tool_args_emitted: std::collections::HashSet::new(),
            tool_call_id_to_slot: HashMap::new(),
            last_tool_slot: None,
            next_synthetic_slot: 10_000,
            finished: false,
            summary: Arc::new(Mutex::new(StreamSummary::default())),
        };
        let events = [
            // Call 1 omits `output_index`, streams delta + `.done` + `output_item.done`.
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"item_1","call_id":"call_1","name":"Read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"item_1","delta":"{\"path\":\"a.rs\"}"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"item_1","arguments":"{\"path\":\"a.rs\"}"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"item_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"a.rs\"}"}}"#,
            // Call 2 skips `.added` completely and only appears in `output_item.done`.
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"item_2","call_id":"call_2","name":"Bash","arguments":"{\"command\":\"ls\"}"}}"#,
        ];
        for data in events {
            handle_sse_event(
                &mut state,
                &SseEvent {
                    event: None,
                    data: data.to_string(),
                },
            );
        }
        let parts: Vec<_> = state.pending.drain(..).map(Result::unwrap).collect();
        let (_, calls) = crate::generate::assemble_parts(parts);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments.as_deref(), Some("{\"path\":\"a.rs\"}"));
        assert_eq!(calls[1].id, "call_2");
        assert_eq!(calls[1].name, "Bash");
        assert_eq!(calls[1].arguments.as_deref(), Some("{\"command\":\"ls\"}"));
    }
}
