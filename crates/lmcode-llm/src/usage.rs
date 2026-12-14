//! Token usage accounting.

use serde::{Deserialize, Serialize};

/// Token usage statistics for a single response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default, rename = "inputTokens")]
    pub input_tokens: u64,
    #[serde(default, rename = "outputTokens")]
    pub output_tokens: u64,
    /// Prompt tokens served from a provider-side cache, when reported.
    #[serde(
        default,
        rename = "cacheReadTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read_tokens: Option<u64>,
    /// Prompt tokens written to a provider-side cache, when reported (Anthropic).
    #[serde(
        default,
        rename = "cacheCreationTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_creation_tokens: Option<u64>,
    /// True when `input_tokens` excludes cached tokens (Anthropic), so total
    /// prompt occupancy must add `cache_read_tokens` + `cache_creation_tokens`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub input_excludes_cache: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl TokenUsage {
    /// Total prompt/input tokens including cached tokens across all providers.
    pub fn total_input(&self) -> u64 {
        if self.input_excludes_cache {
            self.input_tokens
                .saturating_add(self.cache_read_tokens.unwrap_or(0))
                .saturating_add(self.cache_creation_tokens.unwrap_or(0))
        } else {
            self.input_tokens
        }
    }

    /// Total tokens (total input + output).
    pub fn total(&self) -> u64 {
        self.total_input().saturating_add(self.output_tokens)
    }
}
