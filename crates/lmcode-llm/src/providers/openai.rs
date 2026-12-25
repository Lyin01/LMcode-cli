//! OpenAI-compatible Chat Completions provider (streaming).
//!
//! Targets the widely deployed `/chat/completions` wire protocol: OpenAI,
//! DeepSeek, GLM, Kimi, and gateways such as `opencode.ai/zen`. Handles
//! `content`, `reasoning_content` / `reasoning` deltas, incremental
//! `tool_calls`, `finish_reason`, and (when the gateway reports it) `usage`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::LlmError;
use crate::generate::map_finish_reason;
use crate::message::{ContentPart, Message, Role, StreamedMessagePart, ToolCall};
use crate::provider::{BoxStream, ChatProvider, GenerateOptions, StreamSummary, StreamedMessage};
use crate::providers::ProviderConfig;
use crate::sse::SseParser;
use crate::tool::Tool;
use crate::usage::TokenUsage;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Streaming provider for OpenAI-compatible Chat Completions APIs.
pub struct OpenAiChatProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    headers: HashMap<String, String>,
    max_output_size: Option<u64>,
    reasoning_key: Option<String>,
    client: reqwest::Client,
}

impl OpenAiChatProvider {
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
            reasoning_key: config
                .reasoning_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty()),
            client: super::build_http_client(),
        })
    }
}

#[async_trait::async_trait]
impl ChatProvider for OpenAiChatProvider {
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
            self.reasoning_key.as_deref(),
            options.thinking_effort.as_deref(),
        );
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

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
        let parts =
            build_parts_stream_with_key(response, Arc::clone(&summary), self.reasoning_key.clone());
        Ok(StreamedMessage::new(parts, summary))
    }
}

#[derive(Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// State threaded through the `unfold` stream adapter.
struct StreamState {
    byte_stream: BoxStream<Result<bytes::Bytes, reqwest::Error>>,
    utf8: crate::sse::Utf8StreamDecoder,
    parser: SseParser,
    pending: VecDeque<Result<StreamedMessagePart, LlmError>>,
    /// Per-index tool calls waiting until both `id` and `name` have arrived
    /// (some gateways split `id` and `function.name` across separate chunks).
    pending_tool_calls: HashMap<u64, PendingToolCall>,
    /// Emitted slot index -> emitted tool call ID (used to detect distinct
    /// parallel calls when OpenAI-compatible gateways omit or reuse `index`).
    emitted_tool_calls: HashMap<u64, String>,
    /// Wire `delta.index` -> latest active internal slot (so continuations
    /// without `id` keep routing to a remapped synthetic slot).
    wire_index_map: HashMap<u64, u64>,
    /// Non-empty tool call `id` -> assigned internal slot (so continuations
    /// that repeat `id` on a collided wire index never spawn phantom calls).
    id_to_slot: HashMap<String, u64>,
    /// Most recently active slot for providers that omit `delta.index` on continuations.
    last_tool_index: Option<u64>,
    /// Monotonic counter for synthetic slot indices when wire indices collide or are absent.
    next_synthetic_index: u64,
    finished: bool,
    summary: Arc<Mutex<StreamSummary>>,
    reasoning_key: Option<String>,
}

#[allow(dead_code)]
pub(crate) fn build_parts_stream(
    response: reqwest::Response,
    summary: Arc<Mutex<StreamSummary>>,
) -> BoxStream<Result<StreamedMessagePart, LlmError>> {
    build_parts_stream_with_key(response, summary, None)
}

pub(crate) fn build_parts_stream_with_key(
    response: reqwest::Response,
    summary: Arc<Mutex<StreamSummary>>,
    reasoning_key: Option<String>,
) -> BoxStream<Result<StreamedMessagePart, LlmError>> {
    let state = StreamState {
        byte_stream: Box::pin(response.bytes_stream()),
        utf8: crate::sse::Utf8StreamDecoder::new(),
        parser: SseParser::new(),
        pending: VecDeque::new(),
        pending_tool_calls: HashMap::new(),
        emitted_tool_calls: HashMap::new(),
        wire_index_map: HashMap::new(),
        id_to_slot: HashMap::new(),
        last_tool_index: None,
        next_synthetic_index: 1,
        finished: false,
        summary,
        reasoning_key,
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
                    flush_pending_tool_calls(&mut state);
                    state.finished = true;
                    if let Some(item) = state.pending.pop_front() {
                        return Some((item, state));
                    }
                    // Stream ended without [DONE]; the state is dropped here.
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
    if data.trim() == "[DONE]" {
        flush_pending_tool_calls(state);
        state.finished = true;
        return;
    }
    let chunk: ChatCompletionChunk = match serde_json::from_str(data) {
        Ok(chunk) => chunk,
        // Ignore frames we cannot parse (keep-alive noise, vendor extensions).
        Err(_) => return,
    };
    if let Some(error) = chunk.error {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        let code_num = error
            .get("code")
            .and_then(Value::as_u64)
            .or_else(|| error.get("status").and_then(Value::as_u64))
            .and_then(|v| u16::try_from(v).ok());
        let code_str = error
            .get("code")
            .and_then(Value::as_str)
            .or_else(|| error.get("type").and_then(Value::as_str))
            .map(|s| s.to_ascii_lowercase());
        let mapped_status = code_num.or(match code_str.as_deref() {
            Some("rate_limit_exceeded" | "rate_limit_error" | "too_many_requests") => Some(429),
            Some("overloaded" | "overloaded_error" | "service_unavailable") => Some(503),
            Some("server_error" | "internal_error" | "api_error") => Some(500),
            Some("context_length_exceeded" | "invalid_request_error") => Some(400),
            _ => None,
        });
        let err = match mapped_status {
            Some(status) => LlmError::Api {
                status,
                message,
                retry_after_ms: None,
            },
            None => LlmError::Stream(message),
        };
        state.pending.push_back(Err(err));
        state.finished = true;
        return;
    }

    if let Some(id) = chunk.id.filter(|id| !id.is_empty()) {
        state.summary.lock().unwrap().id = Some(id);
    }
    if let Some(usage) = chunk.usage {
        state.summary.lock().unwrap().usage = Some(TokenUsage {
            input_tokens: usage.prompt_tokens.unwrap_or(0),
            output_tokens: usage.completion_tokens.unwrap_or(0),
            cache_read_tokens: usage
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens),
            cache_creation_tokens: None,
            input_excludes_cache: false,
        });
    }

    for choice in chunk.choices {
        if let Some(raw) = choice.finish_reason.filter(|reason| !reason.is_empty()) {
            let mut summary = state.summary.lock().unwrap();
            summary.finish_reason = Some(map_finish_reason(&raw));
            summary.raw_finish_reason = Some(raw);
        }
        if let Some(reasoning) = choice
            .delta
            .reasoning(state.reasoning_key.as_deref())
            .filter(|reasoning| !reasoning.is_empty())
        {
            state
                .pending
                .push_back(Ok(StreamedMessagePart::Content(ContentPart::Think {
                    think: reasoning,
                    encrypted: None,
                    redacted: false,
                    provider: Some("openai".to_string()),
                })));
        }
        if let Some(content) = choice.delta.content.filter(|content| !content.is_empty()) {
            state
                .pending
                .push_back(Ok(StreamedMessagePart::Content(ContentPart::Text {
                    text: content,
                })));
        }
        if let Some(tool_calls) = choice.delta.tool_calls {
            for tool_call in tool_calls {
                handle_tool_call_delta(state, tool_call);
            }
        }
    }
}

fn flush_pending_tool_calls(state: &mut StreamState) {
    if state.pending_tool_calls.is_empty() {
        return;
    }
    let mut keys: Vec<u64> = state.pending_tool_calls.keys().copied().collect();
    keys.sort_unstable();
    for index in keys {
        if let Some(pending) = state.pending_tool_calls.remove(&index)
            && (!pending.id.is_empty() || !pending.name.is_empty())
        {
            state.emitted_tool_calls.insert(index, pending.id.clone());
            state
                .pending
                .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                    id: pending.id,
                    name: pending.name,
                    arguments: if pending.arguments.is_empty() {
                        None
                    } else {
                        Some(pending.arguments)
                    },
                    thought_signature: None,
                    stream_index: Some(index),
                })));
        }
    }
}

fn alloc_synthetic_tool_index(state: &mut StreamState) -> u64 {
    while state
        .emitted_tool_calls
        .contains_key(&state.next_synthetic_index)
        || state
            .pending_tool_calls
            .contains_key(&state.next_synthetic_index)
    {
        state.next_synthetic_index = state.next_synthetic_index.saturating_add(1);
    }
    let idx = state.next_synthetic_index;
    state.next_synthetic_index = state.next_synthetic_index.saturating_add(1);
    idx
}

fn handle_tool_call_delta(state: &mut StreamState, delta: ChunkToolCall) {
    let name = delta
        .function
        .as_ref()
        .and_then(|function| function.name.clone())
        .filter(|name| !name.is_empty());
    let arguments_part = delta
        .function
        .as_ref()
        .and_then(|function| function.arguments.clone())
        .filter(|arguments| !arguments.is_empty());
    let id = delta.id.filter(|id| !id.is_empty());

    let can_reuse_slot = |state: &StreamState, slot: u64| -> bool {
        let emitted_conflict = state
            .emitted_tool_calls
            .get(&slot)
            .is_some_and(|eid| !eid.is_empty());
        let pending_conflict = state
            .pending_tool_calls
            .get(&slot)
            .is_some_and(|p| !p.id.is_empty());
        !emitted_conflict && !pending_conflict
    };

    let index = if let Some(ref incoming_id) = id {
        if let Some(&existing) = state.id_to_slot.get(incoming_id) {
            if let Some(wire_idx) = delta.index {
                state.wire_index_map.insert(wire_idx, existing);
            }
            existing
        } else {
            let slot = match delta.index {
                Some(wire_idx) if can_reuse_slot(state, wire_idx) => wire_idx,
                None if can_reuse_slot(state, 0) => 0,
                _ => alloc_synthetic_tool_index(state),
            };
            state.id_to_slot.insert(incoming_id.clone(), slot);
            if let Some(wire_idx) = delta.index {
                state.wire_index_map.insert(wire_idx, slot);
            }
            slot
        }
    } else {
        match delta.index {
            Some(wire_idx) => *state.wire_index_map.get(&wire_idx).unwrap_or(&wire_idx),
            None => state.last_tool_index.unwrap_or(0),
        }
    };
    state.last_tool_index = Some(index);

    if state.emitted_tool_calls.contains_key(&index) {
        // Gateways such as LiteLLM/vLLM/OpenRouter sometimes repeat `id` or
        // `name` on argument continuation chunks: always route as a delta once
        // the tool call header has been emitted for this index.
        if arguments_part.is_some() {
            state
                .pending
                .push_back(Ok(StreamedMessagePart::ToolCallDelta {
                    arguments_part,
                    index: Some(index),
                }));
        }
        return;
    }

    let entry = state.pending_tool_calls.entry(index).or_default();
    if let Some(id_val) = id
        && entry.id.is_empty()
    {
        entry.id = id_val;
    }
    if let Some(name_val) = name
        && entry.name.is_empty()
    {
        entry.name = name_val;
    }
    if let Some(part) = arguments_part {
        entry.arguments.push_str(&part);
    }

    if !entry.id.is_empty() && !entry.name.is_empty() {
        let ready = state.pending_tool_calls.remove(&index).unwrap();
        state.emitted_tool_calls.insert(index, ready.id.clone());
        state
            .pending
            .push_back(Ok(StreamedMessagePart::ToolCall(ToolCall {
                id: ready.id,
                name: ready.name,
                arguments: if ready.arguments.is_empty() {
                    None
                } else {
                    Some(ready.arguments)
                },
                thought_signature: None,
                stream_index: Some(index),
            })));
    }
}

#[allow(dead_code)]
pub(crate) fn build_request_body(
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
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_request_body_with_options(
    model: &str,
    base_url: &str,
    system_prompt: &str,
    tools: &[Tool],
    history: &[Message],
    max_output_size: Option<u64>,
    reasoning_key: Option<&str>,
    thinking_effort: Option<&str>,
) -> Value {
    let mut messages: Vec<Value> = Vec::with_capacity(history.len() + 1);
    if !system_prompt.is_empty() {
        messages.push(json!({ "role": "system", "content": system_prompt }));
    }
    let is_deepseek = super::is_deepseek_model(model);
    messages.extend(history_to_wire_with_options(
        history,
        reasoning_key,
        is_deepseek,
    ));

    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_out) = max_output_size.filter(|&v| v > 0) {
        let lower = model.to_ascii_lowercase();
        let leaf = lower.rsplit('/').next().unwrap_or(&lower);
        let uses_max_completion = matches!(leaf, "o1" | "o3" | "o4" | "gpt-5")
            || leaf.starts_with("o1-")
            || leaf.starts_with("o3-")
            || leaf.starts_with("o4-")
            || leaf.starts_with("gpt-5-")
            || leaf.starts_with("gpt-5.");
        if uses_max_completion {
            body["max_completion_tokens"] = json!(max_out);
        } else {
            body["max_tokens"] = json!(max_out);
        }
    }
    let raw_effort = thinking_effort.map(str::trim).filter(|s| !s.is_empty());
    let thinking_disabled = raw_effort.is_some_and(|e| {
        let lower = e.to_ascii_lowercase();
        lower == "off" || lower == "none"
    });
    let mut resolved_effort =
        raw_effort.and_then(|e| super::gateway_aware_reasoning_effort(e, model, Some(base_url)));

    // Auto-enable reasoning_effort when history already carries Think parts and thinking
    // wasn't explicitly turned off (skip non-reasoning gpt-4o/4.1/3.5 models).
    // For DeepSeek models, prefer `"low"` instead of `"medium"` to avoid overthinking.
    if !thinking_disabled
        && resolved_effort.is_none()
        && !super::is_explicit_non_reasoning_openai_model(model)
    {
        let has_think = history.iter().any(|msg| {
            msg.content
                .iter()
                .any(|p| matches!(p, ContentPart::Think { .. }))
        });
        if has_think {
            let auto_level = if is_deepseek { "low" } else { "medium" };
            resolved_effort =
                super::gateway_aware_reasoning_effort(auto_level, model, Some(base_url));
        }
    }

    // GLM-5.x defaults to `reasoning_effort = max` when omitted, burning the whole
    // completion budget on thinking before returning text or tool calls. Always send
    // explicit `low` when thinking is off/unset so responses stay fast and reliable.
    if resolved_effort.is_none() && super::is_glm5_model(model) {
        resolved_effort = Some("low");
    }

    // DeepSeek Flash defaults to unbounded thinking when `reasoning_effort` is omitted
    // on OpenAI-compatible gateways: explicitly pin unset (non-off) requests to `"low"`.
    if resolved_effort.is_none() && !thinking_disabled && super::is_deepseek_flash_model(model) {
        resolved_effort = Some("low");
    }

    if let Some(effort) = resolved_effort
        && !super::is_explicit_non_reasoning_openai_model(model)
    {
        body["reasoning_effort"] = json!(effort);
    }

    if base_url.to_ascii_lowercase().contains("deepseek") && raw_effort.is_some() {
        body["thinking"] = if resolved_effort.is_none() {
            json!({ "type": "disabled" })
        } else {
            json!({ "type": "enabled" })
        };
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect(),
        );
    }
    body
}

/// Chat Completions rejects media on a `tool` message. The text stays on
/// the tool message so every `tool_call_id` is answered in place, and the
/// images (plus audio and video) are re-sent as one user message after the
/// tool group — the role this API accepts media on.
#[allow(dead_code)]
fn history_to_wire(history: &[Message], reasoning_key: Option<&str>) -> Vec<Value> {
    history_to_wire_with_options(history, reasoning_key, false)
}

/// Convert history to OpenAI Chat Completions messages.
///
/// When `strip_prior_turn_reasoning` is enabled (DeepSeek models only),
/// `reasoning_content` is stripped from assistant messages in *completed prior
/// turns* (strictly before the last `Role::User` message) while preserved on
/// assistant messages inside the current active turn (required by DeepSeek's
/// Thinking Mode spec for multi-step tool calls). This prevents multi-turn
/// reasoning length priming and cuts context bloat without affecting other models.
fn history_to_wire_with_options(
    history: &[Message],
    reasoning_key: Option<&str>,
    strip_prior_turn_reasoning: bool,
) -> Vec<Value> {
    let last_user_idx = if strip_prior_turn_reasoning {
        // Use `is_real_user_prompt()` rather than raw `Role::User` so runtime
        // injections appended mid-turn (e.g. Plan/Goal/Todo/`[DeepSeek Thinking Guard]`)
        // never shift the cutoff past the current turn's active tool-call messages.
        history.iter().rposition(Message::is_real_user_prompt)
    } else {
        None
    };
    let mut messages = Vec::with_capacity(history.len());
    let mut pending_media = Vec::new();
    for (index, message) in history.iter().enumerate() {
        let include_reasoning = match last_user_idx {
            Some(cut) => index >= cut,
            None => true,
        };
        if message.role != Role::Tool {
            flush_tool_media(&mut messages, &mut pending_media);
            messages.push(message_to_wire_with_options(
                message,
                reasoning_key,
                include_reasoning,
            ));
            continue;
        }
        messages.push(message_to_wire_with_options(
            message,
            reasoning_key,
            include_reasoning,
        ));
        pending_media.extend(media_wire_parts(message));
    }
    flush_tool_media(&mut messages, &mut pending_media);
    messages
}

fn flush_tool_media(messages: &mut Vec<Value>, pending_media: &mut Vec<Value>) {
    if pending_media.is_empty() {
        return;
    }
    let parts = std::mem::take(pending_media);
    messages.push(json!({ "role": "user", "content": parts }));
}

fn media_wire_parts(message: &Message) -> Vec<Value> {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::ImageUrl { image_url } => Some(json!({
                "type": "image_url",
                "image_url": media_url_value(image_url),
            })),
            ContentPart::VideoUrl { video_url } => Some(json!({
                "type": "video_url",
                "video_url": media_url_value(video_url),
            })),
            ContentPart::AudioUrl { audio_url } => Some(json!({
                "type": "audio_url",
                "audio_url": media_url_value(audio_url),
            })),
            ContentPart::Text { .. } | ContentPart::Think { .. } => None,
        })
        .collect()
}

#[allow(dead_code)]
fn message_to_wire(message: &Message, reasoning_key: Option<&str>) -> Value {
    message_to_wire_with_options(message, reasoning_key, true)
}

fn message_to_wire_with_options(
    message: &Message,
    reasoning_key: Option<&str>,
    include_reasoning: bool,
) -> Value {
    match message.role {
        Role::System => json!({ "role": "system", "content": message.text() }),
        Role::User => {
            let has_media = message.content.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::ImageUrl { .. }
                        | ContentPart::VideoUrl { .. }
                        | ContentPart::AudioUrl { .. }
                )
            });
            if has_media {
                let parts: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text } => Some(json!({ "type": "text", "text": text })),
                        ContentPart::ImageUrl { image_url } => Some(json!({
                            "type": "image_url",
                            "image_url": media_url_value(image_url),
                        })),
                        ContentPart::VideoUrl { video_url } => Some(json!({
                            "type": "video_url",
                            "video_url": media_url_value(video_url),
                        })),
                        ContentPart::AudioUrl { audio_url } => Some(json!({
                            "type": "audio_url",
                            "audio_url": media_url_value(audio_url),
                        })),
                        ContentPart::Think { .. } => None,
                    })
                    .collect();
                json!({ "role": "user", "content": parts })
            } else {
                json!({ "role": "user", "content": message.text() })
            }
        }
        Role::Assistant => {
            let text = message.text();
            let mut value = json!({
                "role": "assistant",
                "content": if text.is_empty() { Value::Null } else { json!(text) },
            });
            if include_reasoning {
                let mut reasoning = String::new();
                for part in &message.content {
                    if let ContentPart::Think {
                        think, redacted, ..
                    } = part
                        && !*redacted
                    {
                        reasoning.push_str(think);
                    }
                }
                if !reasoning.is_empty() {
                    let key = reasoning_key.unwrap_or("reasoning_content");
                    value[key] = json!(reasoning);
                }
            }
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments.clone().unwrap_or_default(),
                                }
                            })
                        })
                        .collect(),
                );
            }
            value
        }
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
            "content": message.text(),
        }),
    }
}

/// `{ url, id? }` for an OpenAI-compatible media part (the id is omitted
/// when absent, mirroring the TS conversion).
fn media_url_value(media: &crate::message::ImageUrl) -> Value {
    match &media.id {
        Some(id) => json!({ "url": media.url, "id": id }),
        None => json!({ "url": media.url }),
    }
}

pub(crate) fn extract_error_message(body: &str) -> String {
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

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    #[serde(default)]
    delta: ChunkDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ChunkDelta {
    #[serde(default)]
    content: Option<String>,
    /// DeepSeek / Qwen-style reasoning field.
    #[serde(default)]
    reasoning_content: Option<String>,
    /// Alternative reasoning field used by some gateways.
    #[serde(default)]
    reasoning: Option<String>,
    /// OpenRouter / gateway reasoning details array.
    #[serde(default)]
    reasoning_details: Option<Value>,
    #[serde(default)]
    tool_calls: Option<Vec<ChunkToolCall>>,
    /// Any custom vendor reasoning key (configured via `reasoning_key`).
    #[serde(flatten)]
    extra: HashMap<String, Value>,
}

impl ChunkDelta {
    fn reasoning(&self, reasoning_key: Option<&str>) -> Option<String> {
        if let Some(key) = reasoning_key {
            let from_key = match key {
                "reasoning_content" => self.reasoning_content.clone(),
                "reasoning" => self.reasoning.clone(),
                "reasoning_details" => self
                    .reasoning_details
                    .as_ref()
                    .and_then(extract_reasoning_value),
                other => self.extra.get(other).and_then(extract_reasoning_value),
            };
            if from_key.as_deref().is_some_and(|s| !s.is_empty()) {
                return from_key;
            }
        }
        if let Some(s) = self.reasoning_content.as_deref().filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        if let Some(s) = self.reasoning.as_deref().filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        self.reasoning_details
            .as_ref()
            .and_then(extract_reasoning_value)
    }
}

fn extract_reasoning_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    out.push_str(s);
                } else if let Some(s) = item.get("text").and_then(Value::as_str) {
                    out.push_str(s);
                } else if let Some(s) = item.get("summary").and_then(Value::as_str) {
                    out.push_str(s);
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ChunkToolCall {
    #[serde(default)]
    index: Option<u64>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<ChunkFunction>,
}

#[derive(Debug, Deserialize)]
struct ChunkFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_with_tool_result() -> Vec<Message> {
        vec![
            Message::user("read a.txt"),
            Message::assistant(
                vec![],
                vec![ToolCall::new(
                    "call_1",
                    "Read",
                    Some("{\"path\":\"a.txt\"}".to_string()),
                )],
            ),
            Message::tool_result("call_1", "hello"),
        ]
    }

    #[test]
    fn builds_openai_request_body() {
        let tools = vec![Tool {
            name: "Read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({"type": "object"}),
        }];
        let body = build_request_body("gpt-4o", "be nice", &tools, &history_with_tool_result());

        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["stream"], true);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be nice");
        assert_eq!(messages[1]["role"], "user");
        // assistant message carries tool_calls with null content
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], Value::Null);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "Read");
        // tool message answers the call
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[3]["content"], "hello");
        // tool schema
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "Read");
    }

    #[test]
    fn omits_tools_field_when_empty() {
        let body = build_request_body("m", "s", &[], &[]);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn extracts_structured_api_error_message() {
        let body = r#"{"error":{"message":"rate limited","type":"rate_limit"}}"#;
        assert_eq!(extract_error_message(body), "rate limited");
        assert_eq!(extract_error_message(""), "(empty response body)");
        assert_eq!(extract_error_message("plain text"), "plain text");
    }

    #[test]
    fn rejects_provider_without_model() {
        let config = ProviderConfig {
            name: "p".to_string(),
            provider_type: crate::providers::ProviderType::OpenAi,
            model: "  ".to_string(),
            ..Default::default()
        };
        assert!(OpenAiChatProvider::new(config).is_err());
    }

    #[test]
    fn user_messages_with_media_use_content_arrays() {
        let message = Message {
            role: crate::message::Role::User,
            name: None,
            content: vec![
                ContentPart::Text {
                    text: "look".to_string(),
                },
                ContentPart::VideoUrl {
                    video_url: crate::message::ImageUrl {
                        url: "ms://file-1".to_string(),
                        id: Some("file-1".to_string()),
                    },
                },
            ],
            tool_calls: Vec::new(),
            tool_call_id: None,
            partial: None,
            origin: None,
        };
        let wire = message_to_wire(&message, None);
        assert_eq!(wire["role"], "user");
        assert_eq!(
            wire["content"][0],
            json!({ "type": "text", "text": "look" })
        );
        assert_eq!(
            wire["content"][1],
            json!({ "type": "video_url", "video_url": { "url": "ms://file-1", "id": "file-1" } })
        );

        // Audio parts serialize with the same `{ url, id? }` shape.
        let audio = Message {
            role: crate::message::Role::User,
            name: None,
            content: vec![ContentPart::AudioUrl {
                audio_url: crate::message::ImageUrl {
                    url: "ms://audio-2".to_string(),
                    id: None,
                },
            }],
            tool_calls: Vec::new(),
            tool_call_id: None,
            partial: None,
            origin: None,
        };
        let wire = message_to_wire(&audio, None);
        assert_eq!(
            wire["content"][0],
            json!({ "type": "audio_url", "audio_url": { "url": "ms://audio-2" } })
        );

        // Plain text messages keep the string form.
        let plain = message_to_wire(&Message::user("hi"), None);
        assert_eq!(plain["content"], "hi");
    }

    #[test]
    fn tool_result_images_are_redelivered_as_the_following_user_message() {
        // A screenshot has to reach the model, but Chat Completions refuses
        // media on `tool` messages. The text stays on the tool message and
        // the images follow the whole tool group as one user message.
        let history = vec![
            Message::user("Look at the window"),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "Capturing.".to_string(),
                }],
                vec![
                    ToolCall::new("call_1", "add", Some("{}".to_string())),
                    ToolCall::new("call_2", "multiply", Some("{}".to_string())),
                ],
            ),
            Message::tool_result_parts(
                "call_1",
                vec![
                    ContentPart::Text {
                        text: "first".to_string(),
                    },
                    ContentPart::ImageUrl {
                        image_url: crate::message::ImageUrl {
                            url: "https://example.com/first.png".to_string(),
                            id: None,
                        },
                    },
                ],
            ),
            Message::tool_result_parts(
                "call_2",
                vec![
                    ContentPart::Text {
                        text: "second".to_string(),
                    },
                    ContentPart::ImageUrl {
                        image_url: crate::message::ImageUrl {
                            url: "https://example.com/second.png".to_string(),
                            id: None,
                        },
                    },
                    ContentPart::AudioUrl {
                        audio_url: crate::message::ImageUrl {
                            url: "https://example.com/second.mp3".to_string(),
                            id: None,
                        },
                    },
                ],
            ),
        ];
        let body = build_request_body("gpt-4o", "", &[], &history);
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "user"]);
        assert_eq!(messages[2]["content"], "first");
        assert_eq!(messages[2]["tool_call_id"], "call_1");
        assert!(messages[2]["content"].is_string());
        assert_eq!(messages[3]["content"], "second");
        assert_eq!(messages[3]["tool_call_id"], "call_2");
        assert_eq!(
            messages[4]["content"],
            json!([
                { "type": "image_url", "image_url": { "url": "https://example.com/first.png" } },
                { "type": "image_url", "image_url": { "url": "https://example.com/second.png" } },
                { "type": "audio_url", "audio_url": { "url": "https://example.com/second.mp3" } }
            ])
        );
        // The stored tool result still carries the image. Folding is a wire
        // conversion, not a rewrite of the conversation.
        assert!(matches!(
            history[2].content[1],
            ContentPart::ImageUrl { .. }
        ));
    }

    #[test]
    fn round_trips_thinking_content_effort_and_max_output_size() {
        let history = vec![
            Message::user("solve"),
            Message::assistant(
                vec![
                    ContentPart::Think {
                        think: "chain of thought".to_string(),
                        encrypted: None,
                        redacted: false,
                        provider: Some("openai".to_string()),
                    },
                    ContentPart::Text {
                        text: "answer".to_string(),
                    },
                ],
                vec![ToolCall::new("c1", "Read", Some("{}".to_string()))],
            ),
        ];
        let body = build_request_body_with_options(
            "deepseek-reasoner",
            "https://api.deepseek.com/v1",
            "",
            &[],
            &history,
            Some(16384),
            Some("custom_reasoning"),
            Some("high"),
        );
        assert_eq!(body["max_tokens"], 16384);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["messages"][1]["custom_reasoning"], "chain of thought");

        let off_body = build_request_body_with_options(
            "o3-mini",
            "https://api.deepseek.com/v1",
            "",
            &[],
            &history,
            Some(8192),
            None,
            Some("off"),
        );
        assert_eq!(off_body["max_completion_tokens"], 8192);
        assert!(off_body.get("reasoning_effort").is_none());
        assert_eq!(off_body["thinking"]["type"], "disabled");
        assert_eq!(
            off_body["messages"][1]["reasoning_content"],
            "chain of thought"
        );
    }

    #[test]
    fn inbound_chunk_delta_reads_custom_reasoning_key_and_details() {
        let custom: ChunkDelta = serde_json::from_value(json!({ "my_thought": "step 1" })).unwrap();
        assert_eq!(
            custom.reasoning(Some("my_thought")).as_deref(),
            Some("step 1")
        );

        let details: ChunkDelta = serde_json::from_value(json!({
            "reasoning_details": [{ "type": "reasoning.text", "text": "part A" }, { "summary": " part B" }]
        }))
        .unwrap();
        assert_eq!(details.reasoning(None).as_deref(), Some("part A part B"));
    }

    #[test]
    fn gateway_aware_thinking_handles_glm5_mimo_max_and_non_reasoning_models() {
        let hist = vec![Message::user("hi")];
        // GLM-5.3 via opencode-go: medium -> low, off -> low, max -> max
        let glm_med = build_request_body_with_options(
            "glm-5.3",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("medium"),
        );
        assert_eq!(glm_med["reasoning_effort"], "low");

        let glm_off = build_request_body_with_options(
            "glm-5.3-flash",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("off"),
        );
        assert_eq!(glm_off["reasoning_effort"], "low");

        let glm_max = build_request_body_with_options(
            "glm-5.4",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("max"),
        );
        assert_eq!(glm_max["reasoning_effort"], "max");

        // MiMo folds max -> high
        let mimo_max = build_request_body_with_options(
            "mimo-v2.6-pro",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("max"),
        );
        assert_eq!(mimo_max["reasoning_effort"], "high");

        // Custom gateway passes max natively for DeepSeek/Kimi; official OpenAI maps max -> xhigh
        let custom_max = build_request_body_with_options(
            "kimi-k3",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("max"),
        );
        assert_eq!(custom_max["reasoning_effort"], "max");

        let official_max = build_request_body_with_options(
            "o3",
            "https://api.openai.com/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("max"),
        );
        assert_eq!(official_max["reasoning_effort"], "xhigh");

        // Non-reasoning gpt-4o never sends reasoning_effort
        let gpt4o = build_request_body_with_options(
            "gpt-4o",
            "https://api.openai.com/v1",
            "",
            &[],
            &hist,
            None,
            None,
            Some("high"),
        );
        assert!(gpt4o.get("reasoning_effort").is_none());
    }

    #[test]
    fn parallel_tool_calls_without_index_receive_independent_slots() {
        let mut state = StreamState {
            byte_stream: Box::pin(stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            pending_tool_calls: HashMap::new(),
            emitted_tool_calls: HashMap::new(),
            wire_index_map: HashMap::new(),
            id_to_slot: HashMap::new(),
            last_tool_index: None,
            next_synthetic_index: 1,
            finished: false,
            summary: Arc::new(Mutex::new(StreamSummary::default())),
            reasoning_key: None,
        };
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: None,
                id: Some("call_a".to_string()),
                function: Some(ChunkFunction {
                    name: Some("Read".to_string()),
                    arguments: Some("{\"path\":\"a".to_string()),
                }),
            },
        );
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: None,
                id: None,
                function: Some(ChunkFunction {
                    name: None,
                    arguments: Some(".rs\"}".to_string()),
                }),
            },
        );
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: None,
                id: Some("call_b".to_string()),
                function: Some(ChunkFunction {
                    name: Some("Read".to_string()),
                    arguments: Some("{\"path\":\"b.rs\"}".to_string()),
                }),
            },
        );
        flush_pending_tool_calls(&mut state);
        let parts: Vec<StreamedMessagePart> =
            state.pending.into_iter().map(Result::unwrap).collect();
        let (_, calls) = crate::generate::assemble_parts(parts);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].arguments.as_deref(), Some("{\"path\":\"a.rs\"}"));
        assert_eq!(calls[1].id, "call_b");
        assert_eq!(calls[1].arguments.as_deref(), Some("{\"path\":\"b.rs\"}"));
    }

    #[test]
    fn reused_wire_index_routes_both_idless_and_repeated_id_continuations_cleanly() {
        let mut state = StreamState {
            byte_stream: Box::pin(stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            pending_tool_calls: HashMap::new(),
            emitted_tool_calls: HashMap::new(),
            wire_index_map: HashMap::new(),
            id_to_slot: HashMap::new(),
            last_tool_index: None,
            next_synthetic_index: 1,
            finished: false,
            summary: Arc::new(Mutex::new(StreamSummary::default())),
            reasoning_key: None,
        };
        // Call 1 binds wire index 0.
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: Some(0),
                id: Some("call_1".to_string()),
                function: Some(ChunkFunction {
                    name: Some("Read".to_string()),
                    arguments: Some("{\"path\":\"a.rs\"}".to_string()),
                }),
            },
        );
        // Call 2 ALSO arrives with wire index 0, remapped to synthetic slot 1.
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: Some(0),
                id: Some("call_2".to_string()),
                function: Some(ChunkFunction {
                    name: Some("Bash".to_string()),
                    arguments: Some("{\"command\":".to_string()),
                }),
            },
        );
        // Continuation WITHOUT id on wire index 0 must route to Call 2 (not Call 1).
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: Some(0),
                id: None,
                function: Some(ChunkFunction {
                    name: None,
                    arguments: Some("\"ls".to_string()),
                }),
            },
        );
        // Continuation REPEATING id="call_2" on wire index 0 must also route to Call 2 (no phantom call).
        handle_tool_call_delta(
            &mut state,
            ChunkToolCall {
                index: Some(0),
                id: Some("call_2".to_string()),
                function: Some(ChunkFunction {
                    name: None,
                    arguments: Some("\"}".to_string()),
                }),
            },
        );
        flush_pending_tool_calls(&mut state);
        let parts: Vec<StreamedMessagePart> =
            state.pending.into_iter().map(Result::unwrap).collect();
        let (_, calls) = crate::generate::assemble_parts(parts);
        assert_eq!(calls.len(), 2, "must emit exactly 2 calls with no phantom");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments.as_deref(), Some("{\"path\":\"a.rs\"}"));
        assert_eq!(calls[1].id, "call_2");
        assert_eq!(calls[1].arguments.as_deref(), Some("{\"command\":\"ls\"}"));
    }

    #[test]
    fn mid_stream_sse_error_maps_status_and_dot_gpt5_uses_max_completion_tokens() {
        let mut state = StreamState {
            byte_stream: Box::pin(stream::empty()),
            utf8: crate::sse::Utf8StreamDecoder::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            pending_tool_calls: HashMap::new(),
            emitted_tool_calls: HashMap::new(),
            wire_index_map: HashMap::new(),
            id_to_slot: HashMap::new(),
            last_tool_index: None,
            next_synthetic_index: 1,
            finished: false,
            summary: Arc::new(Mutex::new(StreamSummary::default())),
            reasoning_key: None,
        };
        handle_sse_data(
            &mut state,
            r#"{"error":{"code":429,"message":"Rate limit exceeded"}}"#,
        );
        let err = state.pending.pop_front().unwrap().unwrap_err();
        assert!(matches!(err, LlmError::Api { status: 429, .. }));

        let body_dot = build_request_body_with_options(
            "gpt-5.2",
            "https://api.openai.com/v1",
            "",
            &[],
            &[Message::user("hi")],
            Some(4096),
            None,
            None,
        );
        assert_eq!(body_dot["max_completion_tokens"], 4096);
        assert!(body_dot.get("max_tokens").is_none());

        let body_routed = build_request_body_with_options(
            "openai/o3",
            "https://openrouter.ai/api/v1",
            "",
            &[],
            &[Message::user("hi")],
            Some(2048),
            None,
            None,
        );
        assert_eq!(body_routed["max_completion_tokens"], 2048);
    }

    #[test]
    fn deepseek_optimization_calibrates_flash_effort_and_strips_only_prior_turn_reasoning() {
        let multi_turn_history = vec![
            Message::user("turn 1"),
            Message::assistant(
                vec![
                    ContentPart::Think {
                        think: "old massive turn-1 reasoning".to_string(),
                        encrypted: None,
                        redacted: false,
                        provider: Some("openai".to_string()),
                    },
                    ContentPart::Text {
                        text: "turn 1 answer".to_string(),
                    },
                ],
                vec![],
            ),
            Message::user("turn 2"),
            Message::assistant(
                vec![ContentPart::Think {
                    think: "current turn tool reasoning".to_string(),
                    encrypted: None,
                    redacted: false,
                    provider: Some("openai".to_string()),
                }],
                vec![ToolCall::new("c1", "Read", Some("{}".to_string()))],
            ),
            Message::tool_result("c1", "file body"),
            // Mid-turn runtime injection (`Role::User` with `MessageOrigin::Injection`)
            // must NOT cause current-turn tool-call `reasoning_content` to be stripped.
            Message::user("[DeepSeek Thinking Guard] keep thinking brief").with_origin(
                crate::message::MessageOrigin::Injection {
                    variant: Some("runtime_state".to_string()),
                },
            ),
        ];

        // DeepSeek-V4.1-Flash-1214:
        // - prior-turn reasoning_content stripped, current-turn reasoning_content kept;
        // - effort calibrated down one notch (high -> medium, medium -> low, None -> low, off -> omitted).
        let ds_high = build_request_body_with_options(
            "DEEPSEEK-V4.1-FLASH-1214",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &multi_turn_history,
            None,
            None,
            Some("high"),
        );
        assert_eq!(ds_high["reasoning_effort"], "medium");
        assert!(ds_high["messages"][1].get("reasoning_content").is_none());
        assert_eq!(
            ds_high["messages"][3]["reasoning_content"],
            "current turn tool reasoning"
        );

        let ds_med = build_request_body_with_options(
            "deepseek-v4.1-flash",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &multi_turn_history,
            None,
            None,
            Some("medium"),
        );
        assert_eq!(ds_med["reasoning_effort"], "low");

        let ds_unset = build_request_body_with_options(
            "deepseek-v4.1-flash",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &[Message::user("hi")],
            None,
            None,
            None,
        );
        assert_eq!(ds_unset["reasoning_effort"], "low");

        let ds_off = build_request_body_with_options(
            "deepseek-v4.1-flash",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &[Message::user("hi")],
            None,
            None,
            Some("off"),
        );
        assert!(ds_off.get("reasoning_effort").is_none());

        // Non-DeepSeek model (`kimi-k3`): prior-turn reasoning_content untouched & effort untouched.
        let kimi_high = build_request_body_with_options(
            "kimi-k3",
            "https://opencode.ai/zen/go/v1",
            "",
            &[],
            &multi_turn_history,
            None,
            None,
            Some("high"),
        );
        assert_eq!(kimi_high["reasoning_effort"], "high");
        assert_eq!(
            kimi_high["messages"][1]["reasoning_content"],
            "old massive turn-1 reasoning"
        );
    }
}
