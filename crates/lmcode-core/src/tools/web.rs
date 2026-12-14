//! Web tools: `FetchURL` (real HTTP fetch + HTML text extraction) and
//! `WebSearch` (provider-backed; registered only when a provider exists) —
//! mirrors `tools/builtin/web`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::Tool;

const MAX_FETCH_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const FETCH_OVERALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How fetched content relates to the original response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlFetchKind {
    /// The body was already text/markdown — returned verbatim.
    Passthrough,
    /// An HTML page — main text extracted.
    Extracted,
}

/// One search result from a provider.
#[derive(Debug, Clone)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub date: Option<String>,
    pub content: Option<String>,
}

/// Host-injected search backend (mirrors `WebSearchProvider`).
#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    async fn search(
        &self,
        query: &str,
        limit: Option<u64>,
        include_content: bool,
    ) -> Result<Vec<WebSearchResult>, String>;
}

/// `FetchURL` — fetch a URL and return its text (verbatim or extracted).
pub struct FetchUrlTool {
    #[cfg(test)]
    allow_private_for_test: bool,
}

impl FetchUrlTool {
    pub fn new() -> Self {
        Self {
            #[cfg(test)]
            allow_private_for_test: false,
        }
    }

    #[cfg(test)]
    fn new_allowing_loopback_for_test() -> Self {
        Self {
            allow_private_for_test: true,
        }
    }
}

impl Default for FetchUrlTool {
    fn default() -> Self {
        Self::new()
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 0.0.0.0/8 ("this network")
        || octets[0] == 0
        // 100.64.0.0/10 (CGNAT / Tailscale / shared address space)
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // 198.18.0.0/15 (benchmarking)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        // 240.0.0.0/4 (reserved)
        || octets[0] >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    // Deprecated IPv4-compatible IPv6 addresses (`::a.b.c.d`)
    if let Some(v4) = ip.to_ipv4() {
        return is_blocked_ipv4(v4);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local addresses (fc00::/7)
        || (segments[0] & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (segments[0] & 0xffc0) == 0xfe80
        // Site-local deprecated (fec0::/10)
        || (segments[0] & 0xffc0) == 0xfec0
        // Documentation (2001:db8::/32)
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // NAT64 well-known prefix (64:ff9b::/96) and local-use (64:ff9b:1::/48)
        || (segments[0] == 0x0064
            && segments[1] == 0xff9b
            && (segments[2] == 0x0001
                || (segments[2] == 0 && segments[3] == 0 && segments[4] == 0 && segments[5] == 0)))
        // IPv4-translated (::ffff:0:0:0/96)
        || (segments[0] == 0
            && segments[1] == 0
            && segments[2] == 0
            && segments[3] == 0
            && segments[4] == 0xffff
            && segments[5] == 0)
        // 6to4 (2002::/16) and Teredo (2001::/32) can embed arbitrary private IPv4 targets
        || segments[0] == 0x2002
        || (segments[0] == 0x2001 && segments[1] == 0x0000)
        // Discard-only (100::/64)
        || (segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0)
}

pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_hostname(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized.is_empty()
        || normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized == "metadata.google.internal"
    {
        return true;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return is_blocked_ip(ip);
    }
    false
}

/// Validate that a URL is public `http(s)` and resolve its DNS addresses while
/// verifying every resolved IP is globally routable (prevents SSRF against
/// localhost, RFC1918 LAN services, link-local cloud metadata, and IPv6-mapped
/// private addresses).
async fn resolve_public_target(
    url: &reqwest::Url,
    allow_private: bool,
) -> Result<(String, Vec<SocketAddr>), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only public http(s) URLs are supported".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with embedded credentials are not supported".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL is missing a host".to_string())?;
    if !allow_private && is_blocked_hostname(host) {
        return Err(format!("refusing to fetch private or local host `{host}`"));
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL is missing a valid port".to_string())?;
    let clean_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if !allow_private && is_blocked_ip(ip) {
            return Err(format!("refusing to fetch non-public IP `{ip}`"));
        }
        return Ok((host.to_string(), vec![SocketAddr::new(ip, port)]));
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
        .await
        .map_err(|error| format!("Failed to resolve host `{host}`: {error}"))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("host `{host}` did not resolve to any address"));
    }
    if !allow_private {
        for addr in &resolved {
            if is_blocked_ip(addr.ip()) {
                return Err(format!(
                    "refusing to fetch `{host}`: resolves to non-public address {}",
                    addr.ip()
                ));
            }
        }
    }
    Ok((host.to_string(), resolved))
}

#[async_trait]
impl Tool for FetchUrlTool {
    fn name(&self) -> &str {
        "FetchURL"
    }

    fn description(&self) -> &str {
        "Fetch content from a URL. Returns the main text content extracted from the page. Only \
         public http(s) URLs are supported."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The URL to fetch content from."
                }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent_safe(&self) -> bool {
        true
    }

    fn supports_arg_rule(&self) -> bool {
        true
    }

    fn matches_rule(&self, arguments: &Value, pattern: &str) -> bool {
        let Some(url) = arguments["url"].as_str() else {
            return false;
        };
        super::glob_arg_match(pattern, url)
    }

    async fn execute(&self, arguments: &Value, _cwd: &Path) -> Result<String, String> {
        let raw_url = arguments["url"].as_str().ok_or("missing `url` argument")?;
        let mut current = reqwest::Url::parse(raw_url)
            .map_err(|_| "only public http(s) URLs are supported".to_string())?;

        let allow_private = {
            #[cfg(test)]
            {
                self.allow_private_for_test
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        let deadline = tokio::time::Instant::now() + FETCH_OVERALL_TIMEOUT;
        let response = {
            let mut hops = 0usize;
            loop {
                let (host, addrs) = tokio::time::timeout_at(
                    deadline,
                    resolve_public_target(&current, allow_private),
                )
                .await
                .map_err(|_| format!("Timed out resolving URL: {current}"))??;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(format!("Timed out fetching URL: {current}"));
                }
                let client = reqwest::Client::builder()
                    .timeout(remaining)
                    .no_proxy()
                    .user_agent("lmcode-rust/0.1")
                    .redirect(reqwest::redirect::Policy::none())
                    .resolve_to_addrs(&host, &addrs)
                    .build()
                    .map_err(|error| format!("Failed to initialize HTTP client: {error}"))?;
                let response =
                    tokio::time::timeout_at(deadline, client.get(current.clone()).send())
                        .await
                        .map_err(|_| format!("Timed out fetching URL: {current}"))?
                        .map_err(|error| {
                            format!("Failed to fetch URL due to network error: {current}. {error}")
                        })?;
                if response.status().is_redirection() {
                    if hops >= MAX_REDIRECT_HOPS {
                        return Err(format!(
                            "Failed to fetch URL: exceeded {MAX_REDIRECT_HOPS} redirects"
                        ));
                    }
                    let Some(location) = response
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                    else {
                        return Err(format!(
                            "Failed to fetch URL. Status: {} without Location header",
                            response.status().as_u16()
                        ));
                    };
                    let next = current
                        .join(location)
                        .map_err(|error| format!("Invalid redirect URL: {error}"))?;
                    if current.scheme() == "https" && next.scheme() == "http" {
                        return Err(
                            "refusing to follow redirect downgrade from https to http".to_string()
                        );
                    }
                    current = next;
                    hops += 1;
                    continue;
                }
                break response;
            }
        };

        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "Failed to fetch URL. Status: {}. {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            ));
        }
        if let Some(len) = response.content_length()
            && len as usize > MAX_FETCH_BYTES
        {
            return Err(format!(
                "Response body too large ({len} bytes; max {MAX_FETCH_BYTES} bytes)"
            ));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| format!("Timed out reading response body: {current}"))?
        {
            let chunk = chunk.map_err(|error| {
                format!("Failed to fetch URL due to network error: {current}. {error}")
            })?;
            if bytes.len().saturating_add(chunk.len()) > MAX_FETCH_BYTES {
                return Err(format!(
                    "Response body exceeded maximum allowed size ({MAX_FETCH_BYTES} bytes)"
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        if body.trim().is_empty() {
            return Ok("The response body is empty.".to_string());
        }
        let (content, kind) = if content_type.contains("text/html") {
            (html_to_text(&body), UrlFetchKind::Extracted)
        } else {
            (body, UrlFetchKind::Passthrough)
        };
        let note = match kind {
            UrlFetchKind::Passthrough => {
                "The returned content is the full response body, returned verbatim."
            }
            UrlFetchKind::Extracted => {
                "The returned content is the main text extracted from the page."
            }
        };
        Ok(format!("[{note}]\n{content}"))
    }
}

/// `WebSearch` — provider-backed search (mirrors the TS host-injection
/// contract: without a provider the host does not register this tool).
pub struct WebSearchTool {
    provider: Arc<dyn WebSearchProvider>,
}

impl WebSearchTool {
    pub fn new(provider: Arc<dyn WebSearchProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "WebSearch"
    }

    fn description(&self) -> &str {
        "Search the web for information. Use this when you need up-to-date information from the \
         internet. Each result includes its title, URL, snippet, and—when available—a publication \
         date. When `include_content` is enabled, the full page content—when available—is \
         appended after the snippet."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results"
                },
                "include_content": {
                    "type": "boolean",
                    "description": "Include the full page content when available"
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent_safe(&self) -> bool {
        true
    }

    async fn execute(&self, arguments: &Value, _cwd: &Path) -> Result<String, String> {
        let query = arguments["query"]
            .as_str()
            .ok_or("missing `query` argument")?;
        let limit = arguments["limit"].as_u64();
        let include_content = arguments["include_content"].as_bool() == Some(true);
        let results = self
            .provider
            .search(query, limit, include_content)
            .await
            .map_err(classify_search_error)?;
        if results.is_empty() {
            return Ok("No search results found.".to_string());
        }
        let mut output = String::new();
        for (index, result) in results.iter().enumerate() {
            if index > 0 {
                output.push_str("---\n\n");
            }
            output.push_str(&format!("Title: {}\n", result.title));
            if let Some(date) = &result.date {
                output.push_str(&format!("Date: {date}\n"));
            }
            output.push_str(&format!("URL: {}\n", result.url));
            output.push_str(&format!("Snippet: {}\n\n", result.snippet));
            if let Some(content) = &result.content {
                output.push_str(content);
                output.push_str("\n\n");
            }
        }
        Ok(output)
    }
}

/// Categorised search error text (mirrors `classifySearchError`).
fn classify_search_error(message: String) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("abort") {
        return format!("Search cancelled: {message}");
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return format!("Search timed out: {message}");
    }
    if lower.contains("401") || lower.contains("unauthorized") || lower.contains("auth") {
        return format!("Search failed (authentication): {message}");
    }
    if lower.contains("http ") || lower.contains("network") || lower.contains("fetch") {
        return format!("Search failed (network): {message}");
    }
    format!("Search failed: {message}")
}

/// Small HTML→text pass: drops scripts/styles/tags, decodes the common
/// entities, and collapses whitespace (a lighter stand-in for the host
/// extractor in the TS build).
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut output = String::with_capacity(html.len() / 2);
    let mut index = 0usize;
    while index < html.len() {
        let Some(relative) = html[index..].find('<') else {
            output.push_str(&html[index..]);
            break;
        };
        let tag_start = index + relative;
        output.push_str(&html[index..tag_start]);
        let Some(relative_end) = html[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + relative_end;
        let tag = &lower[tag_start + 1..tag_end];
        let name = tag
            .trim_start_matches('/')
            .split(|ch: char| ch.is_whitespace() || ch == '/')
            .next()
            .unwrap_or("");
        if !tag.starts_with('/') && (name == "script" || name == "style") {
            // Skip the whole element, including its contents.
            let close = format!("</{name}");
            if let Some(close_start) = lower[tag_end..].find(&close) {
                index = tag_end + close_start;
                if let Some(close_end) = html[index..].find('>') {
                    index += close_end + 1;
                    continue;
                }
            }
            break;
        }
        if matches!(
            name,
            "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        ) {
            output.push('\n');
        }
        index = tag_end + 1;
    }
    collapse_whitespace(&decode_entities(&output))
}

fn decode_entities(text: &str) -> String {
    // `&amp;` last so it does not re-decode other entities.
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn collapse_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut pending_space = false;
    let mut newlines = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                output.push('\n');
            }
            pending_space = false;
        } else if ch.is_whitespace() {
            if !pending_space && newlines == 0 {
                output.push(' ');
                pending_space = true;
            }
        } else {
            newlines = 0;
            pending_space = false;
            output.push(ch);
        }
    }
    output.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_extraction_strips_tags_and_scripts() {
        let html = "<html><head><style>body{}</style><script>var x = 1 < 2;</script></head>\
                    <body><h1>Title</h1><p>Hello &amp; welcome</p><p>Second&nbsp;line</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Title"), "{text}");
        assert!(text.contains("Hello & welcome"), "{text}");
        assert!(text.contains("Second line"), "{text}");
        assert!(!text.contains("var x"), "{text}");
        assert!(!text.contains("body{}"), "{text}");
        assert!(!text.contains('<'), "{text}");
    }

    #[tokio::test]
    async fn fetch_url_extracts_html_and_reports_status_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve(response: String) -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            });
            addr
        }

        let body = "<html><body><p>fetched <b>content</b></p></body></html>";
        let addr = serve(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let tool = FetchUrlTool::new_allowing_loopback_for_test();
        let output = tool
            .execute(&json!({ "url": format!("http://{addr}/") }), Path::new("."))
            .await
            .unwrap();
        assert!(output.contains("extracted from the page"), "{output}");
        assert!(output.contains("fetched content"), "{output}");

        let addr = serve(
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        )
        .await;
        let error = tool
            .execute(
                &json!({ "url": format!("http://{addr}/missing") }),
                Path::new("."),
            )
            .await
            .unwrap_err();
        assert!(error.contains("Status: 404"), "{error}");

        let error = tool
            .execute(&json!({ "url": "file:///etc/passwd" }), Path::new("."))
            .await
            .unwrap_err();
        assert!(error.contains("http(s)"), "{error}");
    }

    struct FakeProvider;

    #[async_trait]
    impl WebSearchProvider for FakeProvider {
        async fn search(
            &self,
            _query: &str,
            _limit: Option<u64>,
            _include_content: bool,
        ) -> Result<Vec<WebSearchResult>, String> {
            Ok(vec![WebSearchResult {
                title: "Result".to_string(),
                url: "https://example.com".to_string(),
                snippet: "A snippet".to_string(),
                date: Some("2026-01-01".to_string()),
                content: Some("Full content".to_string()),
            }])
        }
    }

    struct FailingProvider;

    #[async_trait]
    impl WebSearchProvider for FailingProvider {
        async fn search(
            &self,
            _query: &str,
            _limit: Option<u64>,
            _include_content: bool,
        ) -> Result<Vec<WebSearchResult>, String> {
            Err("request timed out after 30s".to_string())
        }
    }

    #[tokio::test]
    async fn web_search_formats_results_and_classifies_errors() {
        let tool = WebSearchTool::new(Arc::new(FakeProvider));
        let output = tool
            .execute(&json!({ "query": "rust" }), Path::new("."))
            .await
            .unwrap();
        assert!(output.contains("Title: Result"), "{output}");
        assert!(output.contains("Date: 2026-01-01"), "{output}");
        assert!(output.contains("URL: https://example.com"), "{output}");
        assert!(output.contains("Full content"), "{output}");

        let failing = WebSearchTool::new(Arc::new(FailingProvider));
        let error = failing
            .execute(&json!({ "query": "rust" }), Path::new("."))
            .await
            .unwrap_err();
        assert!(error.starts_with("Search timed out:"), "{error}");
    }

    #[tokio::test]
    async fn fetch_url_blocks_private_loopback_metadata_and_non_http() {
        let tool = FetchUrlTool::new();
        for blocked in [
            "file:///etc/passwd",
            "http://127.0.0.1:8080/secret",
            "http://[::1]/secret",
            "http://[::ffff:127.0.0.1]/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/",
            "http://localhost./api",
            "http://foo.local/api",
        ] {
            let err = tool
                .execute(&json!({ "url": blocked }), Path::new("."))
                .await
                .unwrap_err();
            assert!(
                err.contains("refusing") || err.contains("only public http(s)"),
                "expected SSRF block for {blocked}, got: {err}"
            );
        }
    }

    #[test]
    fn blocks_embedded_ipv4_and_special_ipv6_ssrf_ranges() {
        for addr in [
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::10.0.0.1",
            "::ffff:0:127.0.0.1",
            "2002:7f00:0001::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "100::1",
        ] {
            let ip: std::net::Ipv6Addr = addr.parse().unwrap();
            assert!(is_blocked_ipv6(ip), "expected blocked IPv6: {addr}");
        }
        let public_v6: std::net::Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        assert!(!is_blocked_ipv6(public_v6));
    }
}
