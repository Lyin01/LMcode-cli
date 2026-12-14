//! Embedding engines for vector-assisted memory search.
//!
//! Mirrors the `EmbeddingEngine` interface of `packages/memory/src/embeddings.ts`.
//! The TS implementation runs a local fastembed model (`bge-small-zh-v1.5`);
//! the Rust port ships an OpenAI-compatible `/embeddings` engine instead —
//! zero heavy dependencies and it degrades to pure rule scoring whenever the
//! endpoint is unavailable. A local ONNX engine is a later-batch option.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::memo::MemoryMemo;

const EMBEDDING_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_EMBEDDING_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Text embedded for a memo (mirrors `buildEmbeddingText`).
pub fn build_embedding_text(memo: &MemoryMemo) -> String {
    format!(
        "{} {} {} {}",
        memo.user_need, memo.approach, memo.what_failed, memo.what_worked
    )
}

/// Pluggable embedding backend.
#[async_trait]
pub trait EmbeddingEngine: Send + Sync {
    /// Whether the engine can produce embeddings right now.
    fn available(&self) -> bool;

    /// Model identifier stored alongside vectors; vectors from different
    /// models are never compared (cosine across models is meaningless).
    fn model(&self) -> &str;

    /// Embed a batch of texts. `None` on any failure — callers fall back to
    /// pure rule scoring.
    async fn embed(&self, texts: &[String]) -> Option<Vec<Vec<f32>>>;
}

/// OpenAI-compatible `/embeddings` engine.
pub struct OpenAiEmbeddingEngine {
    client: reqwest::Client,
    base_url: Option<String>,
    api_key: Option<String>,
    model: String,
}

impl OpenAiEmbeddingEngine {
    pub const DEFAULT_MODEL: &'static str = "text-embedding-3-small";

    pub fn new(base_url: Option<String>, api_key: Option<String>, model: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(EMBEDDING_HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            base_url: base_url.filter(|url| !url.trim().is_empty()),
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            model: model.unwrap_or_else(|| Self::DEFAULT_MODEL.to_string()),
        }
    }
}

#[async_trait]
impl EmbeddingEngine for OpenAiEmbeddingEngine {
    fn available(&self) -> bool {
        self.base_url.is_some() && self.api_key.is_some()
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Some(Vec::new());
        }
        let base_url = self.base_url.as_deref()?;
        let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
        let mut request = self
            .client
            .post(&url)
            .json(&json!({ "model": self.model, "input": texts }));
        if let Some(api_key) = &self.api_key {
            request = request.bearer_auth(api_key);
        }

        let mut response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        if let Some(len) = response.content_length()
            && len as usize > MAX_EMBEDDING_RESPONSE_BYTES
        {
            return None;
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len().saturating_add(chunk.len()) > MAX_EMBEDDING_RESPONSE_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&body).ok()?;
        parse_openai_embeddings_value(&value, texts.len())
    }
}

pub(crate) fn parse_openai_embeddings_value(
    value: &Value,
    expected_count: usize,
) -> Option<Vec<Vec<f32>>> {
    let data = value.get("data")?.as_array()?;
    if data.len() != expected_count {
        return None;
    }
    let mut vectors: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    let mut expected_dim: Option<usize> = None;
    for (position, item) in data.iter().enumerate() {
        let embedding = item.get("embedding")?.as_array()?;
        if embedding.is_empty() {
            return None;
        }
        let mut vector = Vec::with_capacity(embedding.len());
        for element in embedding {
            let num = element.as_f64()? as f32;
            if !num.is_finite() {
                return None;
            }
            vector.push(num);
        }
        match expected_dim {
            Some(dim) if dim != vector.len() => return None,
            None => expected_dim = Some(vector.len()),
            _ => {}
        }
        // Sort by the response's own index so non-conforming gateways that
        // reply out of order still map vectors to the right texts, while
        // rejecting duplicate or out-of-range indices.
        let index = match item.get("index") {
            Some(raw) => usize::try_from(raw.as_u64()?).ok()?,
            None => position,
        };
        if index >= expected_count {
            return None;
        }
        vectors.push((index, vector));
    }
    vectors.sort_by_key(|(index, _)| *index);
    for (expected_index, (actual_index, _)) in vectors.iter().enumerate() {
        if *actual_index != expected_index {
            return None;
        }
    }
    Some(vectors.into_iter().map(|(_, vector)| vector).collect())
}

/// Local ONNX engine (fastembed `bge-small-zh-v1.5`), compiled in behind the
/// `local-embeddings` feature. The model initialises lazily on first use;
/// when initialisation fails (offline first run, unsupported platform) the
/// engine reports itself unavailable and callers fall back to rule scoring.
#[cfg(feature = "local-embeddings")]
pub struct LocalEmbeddingEngine {
    model: String,
    available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    state: std::sync::Arc<std::sync::Mutex<LocalState>>,
}

#[cfg(feature = "local-embeddings")]
enum LocalState {
    Uninitialized,
    Ready(Box<fastembed::TextEmbedding>),
    Failed,
}

#[cfg(feature = "local-embeddings")]
impl LocalEmbeddingEngine {
    /// Stable model identifier stored alongside vectors.
    pub const MODEL: &'static str = "fastembed-bge-small-zh-v1.5";

    pub fn new() -> Self {
        Self {
            model: Self::MODEL.to_string(),
            available: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            state: std::sync::Arc::new(std::sync::Mutex::new(LocalState::Uninitialized)),
        }
    }
}

#[cfg(feature = "local-embeddings")]
impl Default for LocalEmbeddingEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "local-embeddings")]
#[async_trait]
impl EmbeddingEngine for LocalEmbeddingEngine {
    fn available(&self) -> bool {
        self.available.load(std::sync::atomic::Ordering::Acquire)
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        if !self.available() {
            return None;
        }
        let state_arc = std::sync::Arc::clone(&self.state);
        let available_arc = std::sync::Arc::clone(&self.available);
        let texts_owned = texts.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut state = state_arc.lock().ok()?;
            if matches!(*state, LocalState::Failed) {
                available_arc.store(false, std::sync::atomic::Ordering::Release);
                return None;
            }
            if matches!(*state, LocalState::Uninitialized) {
                let options =
                    fastembed::TextInitOptions::new(fastembed::EmbeddingModel::BGESmallZHV15)
                        .with_show_download_progress(false);
                match fastembed::TextEmbedding::try_new(options) {
                    Ok(model) => *state = LocalState::Ready(Box::new(model)),
                    Err(_) => {
                        *state = LocalState::Failed;
                        available_arc.store(false, std::sync::atomic::Ordering::Release);
                        return None;
                    }
                }
            }
            let LocalState::Ready(model) = &mut *state else {
                return None;
            };
            model.embed(&texts_owned, None).ok()
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memo::MemoKind;
    #[test]
    fn builds_embedding_text_from_all_experience_fields() {
        let mut memo = MemoryMemo::new(
            "修复 redis 泄漏",
            "调连接池",
            "完成",
            "s1",
            "/p",
            MemoKind::Task,
            vec![],
        );
        memo.what_failed = "加大超时无效".to_string();
        memo.what_worked = "限制最大连接".to_string();
        let text = build_embedding_text(&memo);
        assert!(text.contains("修复 redis 泄漏"));
        assert!(text.contains("调连接池"));
        assert!(text.contains("加大超时无效"));
        assert!(text.contains("限制最大连接"));
    }

    #[test]
    fn engine_availability_requires_url_and_key() {
        let missing = OpenAiEmbeddingEngine::new(None, Some("k".to_string()), None);
        assert!(!missing.available());
        let missing_key = OpenAiEmbeddingEngine::new(Some("https://x/v1".to_string()), None, None);
        assert!(!missing_key.available());
        let ready = OpenAiEmbeddingEngine::new(
            Some("https://x/v1".to_string()),
            Some("k".to_string()),
            None,
        );
        assert!(ready.available());
        assert_eq!(ready.model(), OpenAiEmbeddingEngine::DEFAULT_MODEL);
    }

    #[test]
    fn parse_openai_embeddings_rejects_malformed_and_duplicate_entries() {
        let non_numeric = serde_json::json!({
            "data": [{ "index": 0, "embedding": [1.0, "bad"] }]
        });
        assert!(parse_openai_embeddings_value(&non_numeric, 1).is_none());

        let dup_index = serde_json::json!({
            "data": [
                { "index": 0, "embedding": [1.0, 2.0] },
                { "index": 0, "embedding": [3.0, 4.0] }
            ]
        });
        assert!(parse_openai_embeddings_value(&dup_index, 2).is_none());

        let mismatched_dim = serde_json::json!({
            "data": [
                { "index": 0, "embedding": [1.0, 2.0] },
                { "index": 1, "embedding": [3.0] }
            ]
        });
        assert!(parse_openai_embeddings_value(&mismatched_dim, 2).is_none());

        let valid_reordered = serde_json::json!({
            "data": [
                { "index": 1, "embedding": [3.0, 4.0] },
                { "index": 0, "embedding": [1.0, 2.0] }
            ]
        });
        let parsed = parse_openai_embeddings_value(&valid_reordered, 2).unwrap();
        assert_eq!(parsed, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
    }
}

#[cfg(all(test, feature = "local-embeddings"))]
mod local_tests {
    use super::*;

    #[test]
    fn local_engine_starts_available_and_names_the_model() {
        let engine = LocalEmbeddingEngine::new();
        assert!(engine.available());
        assert_eq!(engine.model(), LocalEmbeddingEngine::MODEL);
    }

    #[tokio::test]
    #[ignore = "downloads the ONNX model on first run"]
    async fn local_engine_embeds_text() {
        let engine = LocalEmbeddingEngine::new();
        let vectors = engine
            .embed(&["修复 redis 泄漏".to_string()])
            .await
            .expect("local model should embed");
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].len(), 512); // bge-small-zh-v1.5 dimension
    }
}
