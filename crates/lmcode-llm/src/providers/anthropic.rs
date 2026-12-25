//! Anthropic Messages provider (streaming).
//!
//! Targets the `/v1/messages` SSE protocol: `content_block` deltas for text,
//! thinking, and `tool_use` input; `message_delta` for stop_reason and usage.
//! Mirrors the mapping in `packages/liumir/src/providers/anthropic.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::error::LlmError;
use crate::generate::map_finish_reason;
use crate::message::{ContentPart, Message, Role, StreamedMessagePart, ToolCall};
use crate::provider::{BoxStream, ChatProvider, GenerateOptions, StreamSummary, StreamedMessage};
use crate::providers::ProviderConfig;
use crate::sse::{SseEvent, SseParser};
use crate::tool::Tool;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const DEFAULT_MAX_TOKENS: u64 = 8192;
const EXTENDED_MAX_TOKENS: u64 = 64_000;

fn default_max_tokens(model: &str) -> u64 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("opus-4")
        || lower.contains("sonnet-4")
        || lower.contains("haiku-4")
        || lower.contains("claude-4")
        || lower.contains("opus-5")
        || lower.contains("sonnet-5")
        || lower.contains("haiku-5")
        || lower.contains("claude-5")
        || lower.contains("claude-3-7")
        || lower.contains("claude-3.7")
    {
        EXTENDED_MAX_TOKENS
    } else {
        DEFAULT_MAX_TOKENS
    }
}

/// True for Claude Opus/Sonnet/Haiku 4.6+ or 5.x (native adaptive thinking).
fn supports_adaptive_thinking(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if !lower.contains("claude") {
        return false;
    }
    for marker in [
        "opus-4-6",
        "opus-4.6",
        "opus-4-7",
        "opus-4.7",
        "sonnet-4-6",
        "sonnet-4.6",
        "sonnet-4-7",
        "sonnet-4.7",
        "haiku-4-6",
        "haiku-4.6",
        "opus-5",
        "sonnet-5",
        "haiku-5",
        "claude-5",
    ] {
        if lower.contains(marker) {
            return true;
        }
    }
    false
}

fn is_opus_47(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("opus-4-7") || lower.contains("opus-4.7")
}

fn should_send_interleaved_beta(model: &str, thinking_effort: Option<&str>) -> bool {
    let adaptive = supports_adaptive_thinking(model);
    if adaptive {
        return false;
    }
    let Some(raw) = thinking_effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    !matches!(raw.to_ascii_lowercase().as_str(), "off" | "none")
}

/// Streaming provider for the Anthropic Messages API.
pub struct AnthropicProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    headers: HashMap<String, String>,
    max_output_size: Option<u64>,
    client: reqwest::Client,
}

impl AnthropicProvider {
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
impl ChatProvider for AnthropicProvider {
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
        let url = if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };

        let mut headers = reqwest::header::HeaderMap::new();
        super::set_header(&mut headers, "accept", "text/event-stream");
        super::set_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
        if should_send_interleaved_beta(&self.model, options.thinking_effort.as_deref()) {
            super::set_header(&mut headers, "anthropic-beta", INTERLEAVED_THINKING_BETA);
        }
        if let Some(api_key) = options.api_key.as_deref().or(self.api_key.as_deref()) {
            super::set_header(&mut headers, "x-api-key", api_key);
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

fn build_parts_stream(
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
        "message_start" => {
            let message = &value["message"];
            if let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) {
                state.summary.lock().unwrap().id = Some(id.to_string());
            }
            let usage = &message["usage"];
            let mut summary = state.summary.lock().unwrap();
            let mut tokens = summary.usage.unwrap_or_default();
            tokens.input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
            tokens.cache_read_tokens = usage["cache_read_input_tokens"].as_u64();
            tokens.cache_creation_tokens = usage["cache_creation_input_tokens"].as_u64();
            tokens.input_excludes_cache = true;
            summary.usage = Some(tokens);
        }
        "content_block_start" => {
            let block = &value["content_block"];
            if block["type"] == "tool_use" {
                let initial_args = block
                    .get("input")
                    .and_then(Value::as_object)
                    .filter(|obj| !obj.is_empty())
                    .and_then(|_| serde_json::to_string(&block["input"]).ok());
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                        id: block["id"].as_str().unwrap_or_default().to_string(),
                        name: block["name"].as_str().unwrap_or_default().to_string(),
                        arguments: initial_args,
                        thought_signature: None,
                        stream_index: value["index"].as_u64(),
                    })));
            } else if block["type"] == "redacted_thinking"
                && let Some(data) = block["data"].as_str().filter(|d| !d.is_empty())
            {
                state
                    .pending
                    .push_back(Ok(StreamedMessagePart::Content(ContentPart::Think {
                        think: String::new(),
                        encrypted: Some(data.to_string()),
                        redacted: true,
                        provider: Some("anthropic".to_string()),
                    })));
            }
        }
        "content_block_delta" => {
            let index = value["index"].as_u64();
            let delta = &value["delta"];
            match delta["type"].as_str().unwrap_or_default() {
                "text_delta" => {
                    if let Some(text) = delta["text"].as_str().filter(|text| !text.is_empty()) {
                        state.pending.push_back(Ok(StreamedMessagePart::Content(
                            ContentPart::Text {
                                text: text.to_string(),
                            },
                        )));
                    }
                }
                "thinking_delta" => {
                    if let Some(think) =
                        delta["thinking"].as_str().filter(|think| !think.is_empty())
                    {
                        state.pending.push_back(Ok(StreamedMessagePart::Content(
                            ContentPart::Think {
                                think: think.to_string(),
                                encrypted: None,
                                redacted: false,
                                provider: Some("anthropic".to_string()),
                            },
                        )));
                    }
                }
                "signature_delta" => {
                    if let Some(signature) = delta["signature"]
                        .as_str()
                        .filter(|signature| !signature.is_empty())
                    {
                        // Merges into the preceding thinking part (see
                        // `merge_in_place`), which attaches the signature.
                        state.pending.push_back(Ok(StreamedMessagePart::Content(
                            ContentPart::Think {
                                think: String::new(),
                                encrypted: Some(signature.to_string()),
                                redacted: false,
                                provider: Some("anthropic".to_string()),
                            },
                        )));
                    }
                }
                "input_json_delta" => {
                    state
                        .pending
                        .push_back(Ok(StreamedMessagePart::ToolCallDelta {
                            arguments_part: delta["partial_json"].as_str().map(str::to_string),
                            index,
                        }));
                }
                _ => {}
            }
        }
        "message_delta" => {
            if let Some(raw) = value["delta"]["stop_reason"]
                .as_str()
                .filter(|reason| !reason.is_empty())
            {
                let mut summary = state.summary.lock().unwrap();
                summary.finish_reason = Some(map_finish_reason(raw));
                summary.raw_finish_reason = Some(raw.to_string());
            }
            let usage = &value["usage"];
            if !usage.is_null() {
                let mut summary = state.summary.lock().unwrap();
                let mut tokens = summary.usage.unwrap_or_default();
                tokens.input_excludes_cache = true;
                if let Some(input_tokens) = usage["input_tokens"].as_u64() {
                    tokens.input_tokens = input_tokens;
                }
                if let Some(output_tokens) = usage["output_tokens"].as_u64() {
                    tokens.output_tokens = output_tokens;
                }
                if let Some(cache_read) = usage["cache_read_input_tokens"].as_u64() {
                    tokens.cache_read_tokens = Some(cache_read);
                }
                if let Some(cache_creation) = usage["cache_creation_input_tokens"].as_u64() {
                    tokens.cache_creation_tokens = Some(cache_creation);
                }
                summary.usage = Some(tokens);
            }
        }
        "error" => {
            let error_type = value["error"]["type"].as_str().unwrap_or_default();
            let message = value["error"]["message"]
                .as_str()
                .unwrap_or("stream error")
                .to_string();
            let err = match error_type {
                "overloaded_error" => LlmError::Api {
                    status: 529,
                    message,
                    retry_after_ms: None,
                },
                "rate_limit_error" => LlmError::Api {
                    status: 429,
                    message,
                    retry_after_ms: None,
                },
                "api_error" => LlmError::Api {
                    status: 500,
                    message,
                    retry_after_ms: None,
                },
                _ => LlmError::Stream(message),
            };
            state.pending.push_back(Err(err));
            state.finished = true;
        }
        "message_stop" => {
            state.finished = true;
        }
        // `ping`, `content_block_stop` carry nothing the port needs.
        _ => {}
    }
}

fn inject_cache_control_on_last_block(message: &mut Value) {
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in blocks.iter_mut().rev() {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(block_type, "thinking" | "redacted_thinking") {
            continue;
        }
        if let Some(obj) = block.as_object_mut() {
            obj.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
            return;
        }
    }
}

#[allow(dead_code)]
fn build_request_body(
    model: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
) -> Value {
    build_request_body_with_options(model, system_prompt, tools, history, None, None)
}

fn build_request_body_with_options(
    model: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
    max_output_size: Option<u64>,
    thinking_effort: Option<&str>,
) -> Value {
    let is_deepseek = super::is_deepseek_model(model);
    let mut messages = build_messages_with_options(history, is_deepseek);
    // Prompt caching breakpoints on the last two turns (breakpoints 3 & 4),
    // scanning backward inside each message past non-cacheable thinking blocks.
    let len = messages.len();
    if len >= 2 {
        inject_cache_control_on_last_block(&mut messages[len - 2]);
    }
    if len >= 1 {
        inject_cache_control_on_last_block(&mut messages[len - 1]);
    }

    let mut max_tokens = max_output_size
        .filter(|&v| v > 0)
        .unwrap_or_else(|| default_max_tokens(model));
    let adaptive = supports_adaptive_thinking(model);
    let normalized_effort = thinking_effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": true,
    });

    if let Some(effort) = normalized_effort.as_deref() {
        match effort {
            "off" | "none" => {
                body["thinking"] = json!({ "type": "disabled" });
            }
            "low" | "medium" | "med" | "high" | "xhigh" | "max" => {
                let canonical = match effort {
                    "med" => "medium",
                    "xhigh" if !is_opus_47(model) => "high",
                    "max" if !adaptive => "high",
                    other => other,
                };
                if adaptive {
                    body["thinking"] = json!({
                        "type": "adaptive",
                        "display": "summarized",
                    });
                    body["output_config"] = json!({ "effort": canonical });
                } else {
                    let is_ds_flash = super::is_deepseek_flash_model(model);
                    let desired: u64 = if is_ds_flash {
                        // Tighter thinking budgets for DeepSeek Flash models to curb overthinking.
                        match effort {
                            "low" => 1_024,
                            "medium" | "med" => 2_048,
                            "high" => 4_096,
                            _ => 8_192,
                        }
                    } else if is_deepseek {
                        match effort {
                            "low" => 1_024,
                            "medium" | "med" => 3_072,
                            "high" => 8_192,
                            _ => 16_384,
                        }
                    } else {
                        match canonical {
                            "low" => 1_024,
                            "medium" => 4_096,
                            _ => 32_000,
                        }
                    };
                    let budget = if max_tokens <= desired {
                        let cap = default_max_tokens(model).max(max_tokens);
                        if cap > desired {
                            max_tokens = cap;
                            body["max_tokens"] = json!(max_tokens);
                            desired
                        } else {
                            max_tokens.saturating_sub(1024).max(1024)
                        }
                    } else {
                        desired
                    };
                    if budget < max_tokens {
                        body["thinking"] = json!({
                            "type": "enabled",
                            "budget_tokens": budget,
                        });
                    }
                    let lower = model.to_ascii_lowercase();
                    if lower.contains("opus-4-5") || lower.contains("opus-4.5") {
                        body["output_config"] = json!({ "effort": canonical });
                    }
                }
            }
            _ => {}
        }
    }
    if !system_prompt.is_empty() {
        // Breakpoint 1: static system prompt block.
        body["system"] = json!([{
            "type": "text",
            "text": system_prompt,
            "cache_control": { "type": "ephemeral" }
        }]);
    }
    if !tools.is_empty() {
        let mut wire_tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        // Breakpoint 2: last tool definition caches the full tool prefix.
        if let Some(last) = wire_tools.last_mut().and_then(Value::as_object_mut) {
            last.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
        }
        body["tools"] = Value::Array(wire_tools);
    }
    body
}

#[allow(dead_code)]
fn build_messages(history: &[Message]) -> Vec<Value> {
    build_messages_with_options(history, false)
}

fn build_messages_with_options(history: &[Message], strip_prior_turn_thinking: bool) -> Vec<Value> {
    let last_user_idx = if strip_prior_turn_thinking {
        // Ignore mid-turn `MessageOrigin::Injection` user messages so active-turn
        // assistant thinking blocks before tool calls are never stripped.
        history.iter().rposition(Message::is_real_user_prompt)
    } else {
        None
    };
    let mut messages: Vec<Value> = Vec::new();
    let push_blocks = |messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = messages.last_mut()
            && last["role"].as_str() == Some(role)
            && let Some(arr) = last["content"].as_array_mut()
        {
            arr.append(&mut blocks);
            return;
        }
        messages.push(json!({ "role": role, "content": blocks }));
    };

    for (index, message) in history.iter().enumerate() {
        let include_thinking = match last_user_idx {
            Some(cut) => index >= cut,
            None => true,
        };
        match message.role {
            Role::Tool => {
                let has_images = message
                    .content
                    .iter()
                    .any(|part| matches!(part, ContentPart::ImageUrl { .. }));
                let content = if has_images {
                    let parts: Vec<Value> = message
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } if !text.is_empty() => {
                                Some(json!({ "type": "text", "text": text }))
                            }
                            ContentPart::ImageUrl { image_url } => {
                                image_url_to_anthropic_block(&image_url.url)
                            }
                            _ => None,
                        })
                        .collect();
                    Value::Array(parts)
                } else {
                    json!(message.text())
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": content,
                });
                push_blocks(&mut messages, "user", vec![block]);
            }
            Role::User => {
                push_blocks(&mut messages, "user", user_blocks(message));
            }
            Role::Assistant => {
                push_blocks(
                    &mut messages,
                    "assistant",
                    assistant_blocks_with_options(message, include_thinking),
                );
            }
            Role::System => {
                let text = message.text();
                if !text.is_empty() {
                    push_blocks(
                        &mut messages,
                        "user",
                        vec![json!({ "type": "text", "text": format!("<system>{text}</system>") })],
                    );
                }
            }
        }
    }
    if messages.first().and_then(|msg| msg["role"].as_str()) == Some("assistant") {
        messages.insert(
            0,
            json!({
                "role": "user",
                "content": [{ "type": "text", "text": "[Conversation context compacted]" }],
            }),
        );
    }
    messages
}

fn image_url_to_anthropic_block(url: &str) -> Option<Value> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media_type = meta.split(';').next().filter(|m| !m.is_empty())?;
        return Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            }
        }));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(json!({
            "type": "image",
            "source": {
                "type": "url",
                "url": url,
            }
        }));
    }
    None
}

fn user_blocks(message: &Message) -> Vec<Value> {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } if !text.is_empty() => {
                Some(json!({ "type": "text", "text": text }))
            }
            ContentPart::ImageUrl { image_url } => image_url_to_anthropic_block(&image_url.url),
            _ => None,
        })
        .collect()
}

#[allow(dead_code)]
fn assistant_blocks(message: &Message) -> Vec<Value> {
    assistant_blocks_with_options(message, true)
}

fn assistant_blocks_with_options(message: &Message, include_thinking: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    for part in &message.content {
        match part {
            ContentPart::Think {
                think,
                encrypted,
                redacted,
                provider,
            } => {
                if !include_thinking {
                    continue;
                }
                // Drop thinking/signature blocks minted by foreign providers
                // (e.g. OpenAI Responses encrypted_content or Gemini thoughtSignature).
                if provider.as_deref().is_some_and(|p| p != "anthropic") {
                    continue;
                }
                if *redacted {
                    if let Some(data) = encrypted.as_deref().filter(|d| !d.is_empty()) {
                        blocks.push(json!({ "type": "redacted_thinking", "data": data }));
                    }
                    continue;
                }
                if let Some(signature) = encrypted.as_deref().filter(|s| !s.is_empty()) {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": think,
                        "signature": signature,
                    }));
                } else if !think.is_empty() {
                    // Preserved for Anthropic-compatible gateways that stream
                    // unsigned thinking blocks (api.anthropic.com always signs).
                    blocks.push(json!({ "type": "thinking", "thinking": think }));
                }
            }
            ContentPart::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            _ => {}
        }
    }
    for call in &message.tool_calls {
        let input: Value = call
            .arguments
            .as_deref()
            .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": input,
        }));
    }
    blocks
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
    fn builds_messages_with_merged_tool_results() {
        let history = vec![
            Message::user("read a.txt and b.txt"),
            Message::assistant(
                vec![],
                vec![
                    ToolCall::new("call_a", "Read", Some("{\"path\":\"a.txt\"}".to_string())),
                    ToolCall::new("call_b", "Read", Some("{\"path\":\"b.txt\"}".to_string())),
                ],
            ),
            Message::tool_result("call_a", "content-a"),
            Message::tool_result("call_b", "content-b"),
        ];
        let messages = build_messages(&history);
        assert_eq!(
            messages.len(),
            3,
            "two tool results merge into one user message"
        );
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[1]["content"][0]["input"]["path"], "a.txt");
        assert_eq!(messages[2]["role"], "user");
        let blocks = messages[2]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "call_a");
        assert_eq!(blocks[1]["tool_use_id"], "call_b");
    }

    #[test]
    fn preserves_thinking_with_optional_signature() {
        let message = Message::assistant(
            vec![
                ContentPart::Think {
                    think: "signed".to_string(),
                    encrypted: Some("sig-1".to_string()),
                    redacted: false,
                    provider: Some("anthropic".to_string()),
                },
                ContentPart::Think {
                    think: "unsigned".to_string(),
                    encrypted: None,
                    redacted: false,
                    provider: None,
                },
                ContentPart::Text {
                    text: String::new(),
                },
            ],
            vec![],
        );
        let blocks = assistant_blocks(&message);
        assert_eq!(blocks.len(), 2, "empty text parts must be omitted");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "sig-1");
        assert!(blocks[1].get("signature").is_none());
    }

    #[test]
    fn request_body_carries_system_tools_cache_breakpoints_and_scaled_max_tokens() {
        let tools = vec![
            Tool {
                name: "Read".to_string(),
                description: "Read a file".to_string(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "Grep".to_string(),
                description: "Search files".to_string(),
                parameters: json!({"type": "object"}),
            },
        ];
        let history = vec![
            Message::user("first"),
            Message::assistant(
                vec![
                    ContentPart::Text {
                        text: "answer".to_string(),
                    },
                    ContentPart::Think {
                        think: "trailing think".to_string(),
                        encrypted: Some("sig".to_string()),
                        redacted: false,
                        provider: Some("anthropic".to_string()),
                    },
                ],
                vec![],
            ),
            Message::user("second"),
        ];
        let body = build_request_body("claude-sonnet-4-5", "be nice", &tools, &history);
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], EXTENDED_MAX_TOKENS);
        assert_eq!(body["system"][0]["text"], "be nice");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["name"], "Read");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        // Penultimate assistant message skips trailing thinking block and marks the text block.
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            body["messages"][1]["content"][1]
                .get("cache_control")
                .is_none()
        );
        // Final user message carries the 4th cache breakpoint.
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        let legacy = build_request_body(
            "claude-3-5-sonnet-20241022",
            "",
            &[],
            &[Message::user("hi")],
        );
        assert_eq!(legacy["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn tool_results_with_images_preserve_image_blocks() {
        let history = vec![Message::tool_result_parts(
            "call_img",
            vec![
                ContentPart::Text {
                    text: "screenshot".to_string(),
                },
                ContentPart::ImageUrl {
                    image_url: crate::message::ImageUrl {
                        url: "data:image/png;base64,AAAA".to_string(),
                        id: None,
                    },
                },
            ],
        )];
        let messages = build_messages(&history);
        let content = messages[0]["content"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "AAAA");
    }

    #[test]
    fn sse_overloaded_and_rate_limit_errors_map_to_retryable_api_status() {
        let mut state = StreamState {
            byte_stream: Box::pin(futures_util::stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            finished: false,
            summary: Arc::new(Mutex::new(StreamSummary::default())),
        };
        handle_sse_event(
            &mut state,
            &SseEvent {
                event: Some("error".to_string()),
                data:
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
                        .to_string(),
            },
        );
        let err = state.pending.pop_front().unwrap().unwrap_err();
        assert!(matches!(err, LlmError::Api { status: 529, .. }));
    }

    #[test]
    fn thinking_request_body_handles_off_budget_and_adaptive_models() {
        let hist = vec![Message::user("hi")];
        let off =
            build_request_body_with_options("claude-haiku-5-5", "", &[], &hist, None, Some("off"));
        assert_eq!(off["thinking"]["type"], "disabled");
        assert!(off.get("output_config").is_none());
        assert!(!should_send_interleaved_beta(
            "claude-haiku-5-5",
            Some("off")
        ));

        let adaptive = build_request_body_with_options(
            "claude-haiku-5-5",
            "",
            &[],
            &hist,
            Some(128_000),
            Some("max"),
        );
        assert_eq!(adaptive["thinking"]["type"], "adaptive");
        assert_eq!(adaptive["thinking"]["display"], "summarized");
        assert_eq!(adaptive["output_config"]["effort"], "max");
        assert!(!should_send_interleaved_beta(
            "claude-haiku-5-5",
            Some("max")
        ));

        let budget = build_request_body_with_options(
            "qwen4-max",
            "",
            &[],
            &hist,
            Some(65_536),
            Some("medium"),
        );
        assert_eq!(budget["thinking"]["type"], "enabled");
        assert_eq!(budget["thinking"]["budget_tokens"], 4096);
        assert!(should_send_interleaved_beta("qwen4-max", Some("medium")));
    }

    #[test]
    fn non_object_tool_arguments_normalize_to_empty_object_on_replay() {
        let hist = vec![
            Message::user("go"),
            Message::assistant(
                vec![],
                vec![
                    ToolCall::new("c1", "Read", Some("[]".into())),
                    ToolCall::new("c2", "Bash", Some("null".into())),
                ],
            ),
        ];
        let body = build_request_body("claude-sonnet-4-5", "", &[], &hist);
        let content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(content[0]["input"], json!({}));
        assert_eq!(content[1]["input"], json!({}));
    }

    #[test]
    fn deepseek_anthropic_tightens_budget_and_strips_prior_turn_thinking_only_for_deepseek() {
        let hist = vec![
            Message::user("turn 1"),
            Message::assistant(
                vec![
                    ContentPart::Think {
                        think: "old turn 1 thought".to_string(),
                        encrypted: None,
                        redacted: false,
                        provider: Some("anthropic".to_string()),
                    },
                    ContentPart::Text {
                        text: "ans 1".to_string(),
                    },
                ],
                vec![],
            ),
            Message::user("turn 2"),
            Message::assistant(
                vec![ContentPart::Think {
                    think: "active turn tool thought".to_string(),
                    encrypted: None,
                    redacted: false,
                    provider: Some("anthropic".to_string()),
                }],
                vec![ToolCall::new("c1", "Read", Some("{}".to_string()))],
            ),
            Message::tool_result("c1", "ok"),
            // Trailing runtime injection must not strip active-turn thinking above.
            Message::user("[DeepSeek Thinking Guard]").with_origin(
                crate::message::MessageOrigin::Injection {
                    variant: Some("runtime_state".to_string()),
                },
            ),
        ];

        let ds = build_request_body_with_options(
            "deepseek-flash",
            "",
            &[],
            &hist,
            Some(65_536),
            Some("high"),
        );
        assert_eq!(ds["thinking"]["budget_tokens"], 4_096);
        let ds_t1_blocks = ds["messages"][1]["content"].as_array().unwrap();
        assert!(
            !ds_t1_blocks.iter().any(|b| b["type"] == "thinking"),
            "prior-turn thinking must be stripped for DeepSeek"
        );
        let ds_t2_blocks = ds["messages"][3]["content"].as_array().unwrap();
        assert!(
            ds_t2_blocks.iter().any(|b| b["type"] == "thinking"),
            "current-turn thinking before a mid-turn injection must be preserved for DeepSeek"
        );

        let qwen = build_request_body_with_options(
            "qwen4-max",
            "",
            &[],
            &hist,
            Some(65_536),
            Some("high"),
        );
        assert_eq!(qwen["thinking"]["budget_tokens"], 32_000);
        let qwen_t1_blocks = qwen["messages"][1]["content"].as_array().unwrap();
        assert!(
            qwen_t1_blocks.iter().any(|b| b["type"] == "thinking"),
            "non-DeepSeek models must keep their existing thinking blocks"
        );
    }
}
