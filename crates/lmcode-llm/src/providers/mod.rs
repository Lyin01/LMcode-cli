//! Provider registry and factory — mirrors `packages/liumir/src/providers/index.ts`.

pub mod anthropic;
pub mod genai;
pub mod lmcode;
pub mod openai;
pub mod responses;
pub mod vertex;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::error::LlmError;
use crate::provider::ChatProvider;

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Build a `reqwest::Client` configured with bounded connect and per-chunk read
/// timeouts so wedged connections never hang a turn forever.
pub(crate) fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Insert (overriding any previous value) a single header into `headers`.
/// Using `HeaderMap::insert` instead of `RequestBuilder::header` guarantees
/// custom or per-request headers override defaults/auth instead of emitting
/// duplicate HTTP headers on the wire.
pub(crate) fn set_header(headers: &mut reqwest::header::HeaderMap, name: &str, value: &str) {
    if let (Ok(header_name), Ok(header_value)) = (
        reqwest::header::HeaderName::from_bytes(name.as_bytes()),
        reqwest::header::HeaderValue::from_str(value),
    ) {
        headers.insert(header_name, header_value);
    }
}

/// Apply provider-level and per-request headers in override order.
pub(crate) fn apply_headers<'a>(
    headers: &mut reqwest::header::HeaderMap,
    extra: impl IntoIterator<Item = (&'a String, &'a String)>,
) {
    for (name, value) in extra {
        set_header(headers, name, value);
    }
}

/// Provider backend type, mirroring `ProviderTypeSchema` in the TS config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderType {
    #[default]
    OpenAi,
    Anthropic,
    Lmcode,
    GoogleGenai,
    OpenAiResponses,
    VertexAi,
}

impl ProviderType {
    /// Parse the `type` string from `config.toml`.
    pub fn parse(raw: &str) -> Result<Self, LlmError> {
        match raw {
            "openai" => Ok(Self::OpenAi),
            "anthropic" => Ok(Self::Anthropic),
            "lmcode" => Ok(Self::Lmcode),
            "google-genai" => Ok(Self::GoogleGenai),
            "openai_responses" => Ok(Self::OpenAiResponses),
            "vertexai" => Ok(Self::VertexAi),
            other => Err(LlmError::Config(format!("unknown provider type `{other}`"))),
        }
    }
}

/// Fully resolved provider settings (config + model alias already applied).
#[derive(Debug, Clone, Default)]
pub struct ProviderConfig {
    /// Config-level provider name (e.g. `opencode-go`).
    pub name: String,
    pub provider_type: ProviderType,
    /// Wire model name sent to the API (e.g. `deepseek-v4.1-flash`).
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// Custom headers from the provider config (e.g. gateway session headers).
    pub headers: HashMap<String, String>,
    /// Vertex AI: GCP project id.
    pub project: Option<String>,
    /// Vertex AI: region (defaults to `us-central1`).
    pub location: Option<String>,
    /// Vertex AI: path to a service account JSON key file.
    pub credentials: Option<String>,
    /// Optional configured output token budget (from `[models.<alias>].max_output_size`).
    pub max_output_size: Option<u64>,
    /// Optional custom wire field name for reasoning deltas/round-trip on OpenAI-compatible gateways.
    pub reasoning_key: Option<String>,
}

/// True when `model` belongs to the DeepSeek model family (including routed ids
/// such as `opencode-go/deepseek-v4.1-flash` or `DEEPSEEK-V4.1-FLASH-1214`).
pub fn is_deepseek_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("deepseek")
}

/// True when `model` is a DeepSeek Flash reasoning model (e.g. `deepseek-v4.1-flash`,
/// `deepseek-v4.1-flash-1214`, `deepseek-flash`), which benefits from tighter
/// anti-overthinking effort calibration.
pub fn is_deepseek_flash_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("deepseek") && lower.contains("flash")
}

/// True when `model` is a GLM / ChatGLM family id (including routed names).
pub(crate) fn is_glm_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("glm")
        || lower.contains("/glm")
        || lower.contains("-glm")
        || lower.contains("_glm")
        || lower.contains(".glm")
}

/// True when `model` is GLM-5.x (forced-thinking tiers such as 5.3 / 5.4 / Flash).
pub(crate) fn is_glm5_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("glm-5")
        || lower.starts_with("glm5")
        || lower.contains("/glm-5")
        || lower.contains("/glm5")
        || lower.contains("-glm-5")
        || lower.contains("_glm-5")
}

/// True when `model` is a MiMo (Xiaomi) family id (including routed names).
pub(crate) fn is_mimo_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("mimo")
        || lower.contains("/mimo")
        || lower.contains("-mimo")
        || lower.contains("_mimo")
        || lower.contains(".mimo")
}

/// True for explicit non-reasoning OpenAI models that reject `reasoning_effort` with HTTP 400.
pub(crate) fn is_explicit_non_reasoning_openai_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("gpt-4o") || lower.starts_with("gpt-4.1") || lower.starts_with("gpt-3.5")
}

/// True when `base_url` points to official `api.openai.com` (or is unset/empty).
pub(crate) fn is_official_openai_base_url(base_url: Option<&str>) -> bool {
    let Some(raw) = base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "api.openai.com" || host.ends_with(".api.openai.com")
}

/// Map normalized thinking effort (`off|low|medium|high|xhigh|max`) to an
/// OpenAI-compatible `reasoning_effort` value adjusted for gateway quirks
/// (mirrors `gatewayAwareReasoningEffort` in `packages/liumir/src/providers/openai-common.ts`).
pub(crate) fn gateway_aware_reasoning_effort(
    effort: &str,
    model: &str,
    base_url: Option<&str>,
) -> Option<&'static str> {
    let normalized = effort.trim().to_ascii_lowercase();
    let mapped = match normalized.as_str() {
        "off" | "none" | "" => return None,
        "low" | "minimal" => "low",
        "medium" | "med" => "medium",
        "high" => "high",
        "xhigh" | "max" => "xhigh",
        _ => return None,
    };
    if is_glm_model(model) {
        return Some(match mapped {
            "xhigh" => "max",
            "medium" => "low",
            other => other,
        });
    }
    if is_mimo_model(model) {
        return Some(if mapped == "xhigh" { "high" } else { mapped });
    }
    if is_deepseek_flash_model(model) {
        // DeepSeek Flash variants overthink heavily at standard effort levels;
        // step each tier down one notch while preserving explicit `max` escalation.
        return Some(match mapped {
            "low" | "medium" => "low",
            "high" => "medium",
            "xhigh" => "high",
            other => other,
        });
    }
    if normalized == "max" && !is_official_openai_base_url(base_url) {
        return Some("max");
    }
    Some(mapped)
}

/// Parse `retry-after-ms` or numeric `retry-after` (seconds) HTTP response
/// headers into milliseconds for rate-limit / overload backoff.
pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        return Some(ms.round() as u64);
    }
    if let Some(secs) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        return Some((secs * 1000.0).round() as u64);
    }
    None
}

/// Build a streaming chat provider for the given settings.
pub fn create_provider(config: ProviderConfig) -> Result<Arc<dyn ChatProvider>, LlmError> {
    match config.provider_type {
        ProviderType::OpenAi => Ok(Arc::new(openai::OpenAiChatProvider::new(config)?)),
        ProviderType::Anthropic => Ok(Arc::new(anthropic::AnthropicProvider::new(config)?)),
        ProviderType::OpenAiResponses => Ok(Arc::new(responses::ResponsesProvider::new(config)?)),
        ProviderType::GoogleGenai => Ok(Arc::new(genai::GenaiProvider::new(config)?)),
        ProviderType::VertexAi => Ok(Arc::new(vertex::VertexProvider::new(config)?)),
        ProviderType::Lmcode => Ok(Arc::new(lmcode::LmcodeProvider::new(config)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_types_and_rejects_unknown() {
        assert_eq!(ProviderType::parse("openai").unwrap(), ProviderType::OpenAi);
        assert_eq!(
            ProviderType::parse("openai_responses").unwrap(),
            ProviderType::OpenAiResponses
        );
        assert_eq!(
            ProviderType::parse("google-genai").unwrap(),
            ProviderType::GoogleGenai
        );
        assert!(ProviderType::parse("mystery").is_err());
    }

    #[test]
    fn vertex_provider_requires_project_and_credentials() {
        let config = ProviderConfig {
            name: "test".to_string(),
            provider_type: ProviderType::VertexAi,
            model: "gemini-2.5-flash".to_string(),
            ..Default::default()
        };
        let error = match create_provider(config) {
            Err(error) => error,
            Ok(_) => panic!("expected vertex without project to fail"),
        };
        assert!(error.to_string().contains("project"));
    }
}
