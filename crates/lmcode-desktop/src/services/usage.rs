//! Provider API balance and subscription quota fetcher.
//!
//! Queries configured enabled providers (DeepSeek, Moonshot, Kimi Code, OpenCode Go)
//! concurrently over HTTPS with an 8-second timeout, no redirect token leakage,
//! and structured error reporting.

use std::time::Duration;

use futures_util::future::join_all;
use lmcode_core::config::RawConfig;
use serde_json::Value;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub struct ProviderUsageEntry {
    pub provider_id: String,
    pub label: String,
    pub summary: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderUsageSnapshot {
    pub entries: Vec<ProviderUsageEntry>,
    pub fetched_at: String,
}

enum UsageQuery {
    DeepSeek {
        provider_id: String,
        api_key: String,
    },
    Moonshot {
        provider_id: String,
        host: &'static str,
        api_key: String,
    },
    KimiCode {
        provider_id: String,
        api_key: String,
    },
    OpenCodeGo {
        provider_id: String,
        api_key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsageHost {
    DeepSeek,
    MoonshotCn,
    MoonshotAi,
    KimiCode,
    OpenCodeGo,
}

/// Strictly classify a provider `base_url` by parsing it and checking `https`
/// plus exact hostname — never matching substrings in paths or query params.
pub(crate) fn classify_usage_host(base_url: &str) -> Option<UsageHost> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    match url.host_str()?.to_ascii_lowercase().as_str() {
        "api.deepseek.com" => Some(UsageHost::DeepSeek),
        "api.moonshot.cn" => Some(UsageHost::MoonshotCn),
        "api.moonshot.ai" => Some(UsageHost::MoonshotAi),
        "api.kimi.com" => Some(UsageHost::KimiCode),
        "opencode.ai" | "api.opencode.ai" => Some(UsageHost::OpenCodeGo),
        _ => None,
    }
}

pub async fn fetch_provider_usage(raw: &RawConfig) -> ProviderUsageSnapshot {
    let Ok(client) = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("LMCODE-Desktop/{}", env!("CARGO_PKG_VERSION")))
        .build()
    else {
        return ProviderUsageSnapshot {
            entries: Vec::new(),
            fetched_at: chrono::Local::now().format("%H:%M:%S").to_string(),
        };
    };

    let mut keys: Vec<String> = raw.providers.keys().cloned().collect();
    keys.sort();

    let mut queries = Vec::new();
    for provider_id in keys {
        let Some(provider) = raw.providers.get(&provider_id) else {
            continue;
        };
        if provider.enabled == Some(false) {
            continue;
        }
        let Some(api_key) = resolve_provider_key(provider) else {
            continue;
        };
        let Some(host) = classify_usage_host(provider.base_url.as_deref().unwrap_or_default())
        else {
            continue;
        };
        match host {
            UsageHost::DeepSeek => queries.push(UsageQuery::DeepSeek {
                provider_id,
                api_key,
            }),
            UsageHost::MoonshotCn => queries.push(UsageQuery::Moonshot {
                provider_id,
                host: "https://api.moonshot.cn",
                api_key,
            }),
            UsageHost::MoonshotAi => queries.push(UsageQuery::Moonshot {
                provider_id,
                host: "https://api.moonshot.ai",
                api_key,
            }),
            UsageHost::KimiCode => queries.push(UsageQuery::KimiCode {
                provider_id,
                api_key,
            }),
            UsageHost::OpenCodeGo => queries.push(UsageQuery::OpenCodeGo {
                provider_id,
                api_key,
            }),
        }
    }

    let futs = queries.into_iter().map(|q| {
        let client = client.clone();
        async move {
            match q {
                UsageQuery::DeepSeek {
                    provider_id,
                    api_key,
                } => fetch_deepseek(&client, &provider_id, &api_key).await,
                UsageQuery::Moonshot {
                    provider_id,
                    host,
                    api_key,
                } => fetch_moonshot(&client, &provider_id, host, &api_key).await,
                UsageQuery::KimiCode {
                    provider_id,
                    api_key,
                } => fetch_kimi_code(&client, &provider_id, &api_key).await,
                UsageQuery::OpenCodeGo {
                    provider_id,
                    api_key,
                } => fetch_opencode_go(&client, &provider_id, &api_key).await,
            }
        }
    });

    let entries = join_all(futs).await;

    ProviderUsageSnapshot {
        entries,
        fetched_at: chrono::Local::now().format("%H:%M:%S").to_string(),
    }
}

fn resolve_provider_key(provider: &lmcode_core::config::RawProvider) -> Option<String> {
    if let Some(key) = provider.api_key.as_deref() {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn json_number_as_string(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(f) = val.as_f64() {
        return Some(format!("{f:.2}"));
    }
    if let Some(i) = val.as_i64() {
        return Some(i.to_string());
    }
    None
}

async fn fetch_deepseek(
    client: &reqwest::Client,
    provider_id: &str,
    api_key: &str,
) -> ProviderUsageEntry {
    let resp = client
        .get("https://api.deepseek.com/user/balance")
        .bearer_auth(api_key)
        .send()
        .await;
    match resp {
        Ok(res) if res.status().is_success() => {
            if let Ok(json) = res.json::<Value>().await {
                let balances: Vec<String> = json["balance_infos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| {
                        let currency = row["currency"].as_str()?;
                        let total = json_number_as_string(&row["total_balance"])?;
                        Some(format!("{total} {currency}"))
                    })
                    .collect();
                let summary = if balances.is_empty() {
                    "可用余额信息为空".to_string()
                } else {
                    format!("余额: {}", balances.join(" / "))
                };
                ProviderUsageEntry {
                    provider_id: provider_id.to_string(),
                    label: "DeepSeek".to_string(),
                    summary,
                    is_error: false,
                }
            } else {
                err_entry(provider_id, "DeepSeek", "响应 JSON 解析失败")
            }
        }
        Ok(res) => err_entry(provider_id, "DeepSeek", &format!("HTTP {}", res.status())),
        Err(err) => err_entry(provider_id, "DeepSeek", &err.to_string()),
    }
}

async fn fetch_moonshot(
    client: &reqwest::Client,
    provider_id: &str,
    host: &str,
    api_key: &str,
) -> ProviderUsageEntry {
    let url = format!("{host}/v1/users/me/balance");
    match client.get(&url).bearer_auth(api_key).send().await {
        Ok(res) if res.status().is_success() => {
            if let Ok(json) = res.json::<Value>().await {
                let avail = json_number_as_string(&json["data"]["available_balance"])
                    .unwrap_or_else(|| "?".to_string());
                ProviderUsageEntry {
                    provider_id: provider_id.to_string(),
                    label: "Moonshot".to_string(),
                    summary: format!("可用余额: {avail}"),
                    is_error: false,
                }
            } else {
                err_entry(provider_id, "Moonshot", "响应解析失败")
            }
        }
        Ok(res) => err_entry(provider_id, "Moonshot", &format!("HTTP {}", res.status())),
        Err(err) => err_entry(provider_id, "Moonshot", &err.to_string()),
    }
}

async fn fetch_kimi_code(
    client: &reqwest::Client,
    provider_id: &str,
    api_key: &str,
) -> ProviderUsageEntry {
    match client
        .get("https://api.kimi.com/coding/v1/usages")
        .bearer_auth(api_key)
        .send()
        .await
    {
        Ok(res) if res.status().is_success() => {
            if let Ok(json) = res.json::<Value>().await {
                let used = json["usage"]["used"]
                    .as_i64()
                    .or_else(|| json["usage"]["used"].as_str().and_then(|s| s.parse().ok()))
                    .unwrap_or(0);
                let limit = json["usage"]["limit"]
                    .as_i64()
                    .or_else(|| json["usage"]["limit"].as_str().and_then(|s| s.parse().ok()))
                    .unwrap_or(0);
                ProviderUsageEntry {
                    provider_id: provider_id.to_string(),
                    label: "Kimi Code".to_string(),
                    summary: if limit > 0 {
                        format!("订阅配额: {used} / {limit}")
                    } else {
                        "订阅状态正常".to_string()
                    },
                    is_error: false,
                }
            } else {
                err_entry(provider_id, "Kimi Code", "响应解析失败")
            }
        }
        Ok(res) => err_entry(provider_id, "Kimi Code", &format!("HTTP {}", res.status())),
        Err(err) => err_entry(provider_id, "Kimi Code", &err.to_string()),
    }
}

async fn fetch_opencode_go(
    client: &reqwest::Client,
    provider_id: &str,
    api_key: &str,
) -> ProviderUsageEntry {
    match client
        .get("https://opencode.ai/zen/go/v1/usage")
        .bearer_auth(api_key)
        .send()
        .await
    {
        Ok(res) if res.status().is_success() => {
            let summary = if let Ok(json) = res.json::<Value>().await {
                let mut parts = Vec::new();
                for (key, label) in [
                    ("rollingUsage", "5h"),
                    ("weeklyUsage", "周"),
                    ("monthlyUsage", "月"),
                ] {
                    if let Some(pct) = json[key]["usagePercent"]
                        .as_f64()
                        .or_else(|| json[key]["percent"].as_f64())
                    {
                        parts.push(format!("{label}: {pct:.0}%"));
                    }
                }
                if !parts.is_empty() {
                    format!("已用配额 {}", parts.join(" · "))
                } else if let Some(rem) = json_number_as_string(&json["remaining"]) {
                    format!("剩余额度: {rem}")
                } else {
                    "配额状态正常".to_string()
                }
            } else {
                "配额状态正常".to_string()
            };
            ProviderUsageEntry {
                provider_id: provider_id.to_string(),
                label: "OpenCode Go".to_string(),
                summary,
                is_error: false,
            }
        }
        Ok(res) => err_entry(
            provider_id,
            "OpenCode Go",
            &format!("HTTP {}", res.status()),
        ),
        Err(err) => err_entry(provider_id, "OpenCode Go", &err.to_string()),
    }
}

fn err_entry(provider_id: &str, label: &str, msg: &str) -> ProviderUsageEntry {
    ProviderUsageEntry {
        provider_id: provider_id.to_string(),
        label: label.to_string(),
        summary: format!("查询失败: {msg}"),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_usage_host_requires_https_and_exact_hostname() {
        assert_eq!(
            classify_usage_host("https://api.deepseek.com/v1"),
            Some(UsageHost::DeepSeek)
        );
        assert_eq!(
            classify_usage_host("https://api.moonshot.cn/v1"),
            Some(UsageHost::MoonshotCn)
        );
        assert_eq!(
            classify_usage_host("https://api.moonshot.ai/v1"),
            Some(UsageHost::MoonshotAi)
        );
        assert_eq!(
            classify_usage_host("https://api.kimi.com/coding/v1"),
            Some(UsageHost::KimiCode)
        );
        assert_eq!(
            classify_usage_host("https://opencode.ai/zen/go/v1"),
            Some(UsageHost::OpenCodeGo)
        );
        // Relay / proxy / HTTP URLs containing vendor domains in path or subdomain must be rejected!
        assert_eq!(
            classify_usage_host("https://evil.example/api.deepseek.com/v1"),
            None
        );
        assert_eq!(
            classify_usage_host("https://api.deepseek.com.evil.example/v1"),
            None
        );
        assert_eq!(classify_usage_host("http://api.deepseek.com/v1"), None);
    }
}
