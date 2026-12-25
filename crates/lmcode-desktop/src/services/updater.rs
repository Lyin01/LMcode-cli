//! Native GitHub Releases auto-updater (`Lyin01/LMcode-desktop`).
//!
//! Checks `/releases/latest`, compares semver (including prereleases),
//! downloads the platform installer with fail-closed SHA-256 verification
//! (GitHub asset digest or `SHA256SUMS.txt` fallback), and launches it cleanly.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_LATEST_URL: &str =
    "https://api.github.com/repos/Lyin01/LMcode-desktop/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    Available(ReleaseInfo),
    Downloading {
        version: String,
    },
    ReadyToInstall {
        version: String,
        installer_path: PathBuf,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub notes: String,
    pub html_url: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

pub async fn check_for_updates() -> Result<Option<ReleaseInfo>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent(format!("LMCODE-Desktop/{CURRENT_VERSION}"))
        .build()
        .map_err(|err| err.to_string())?;

    let resp = client
        .get(GITHUB_LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| format!("检查更新失败: {err}"))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API 返回 HTTP {}", resp.status()));
    }

    let release: GithubRelease = resp
        .json()
        .await
        .map_err(|err| format!("解析发布信息失败: {err}"))?;

    let remote_version = release.tag_name.trim_start_matches('v').to_string();
    if !is_newer_version(CURRENT_VERSION, &remote_version) {
        return Ok(None);
    }

    let asset = pick_platform_asset(&release.assets);
    let mut expected_sha256 = asset
        .and_then(|a| a.digest.as_deref())
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_sha256_hex(s));

    // Fallback: look up digest in published `SHA256SUMS.txt` / `*.sha256` asset when GitHub digest is absent.
    if expected_sha256.is_none()
        && let Some(target_asset) = asset
        && let Some(sums_asset) = release.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower == "sha256sums.txt"
                || lower == "sha256sums"
                || lower == format!("{}.sha256", target_asset.name.to_ascii_lowercase())
        })
        && let Ok(r) = client.get(&sums_asset.browser_download_url).send().await
        && r.status().is_success()
        && let Ok(text) = r.text().await
    {
        expected_sha256 = parse_sha256_sums(&text, &target_asset.name);
    }

    Ok(Some(ReleaseInfo {
        version: remote_version,
        tag_name: release.tag_name,
        notes: release.body.unwrap_or_default(),
        html_url: release.html_url,
        download_url: asset.map(|a| a.browser_download_url.clone()),
        asset_name: asset.map(|a| sanitize_asset_filename(&a.name)),
        expected_sha256,
    }))
}

pub async fn download_update(info: &ReleaseInfo) -> Result<PathBuf, String> {
    let url = info.download_url.as_deref().ok_or_else(|| {
        "该版本未提供当前平台安装包，请前往 GitHub Release 页面手动下载".to_string()
    })?;
    let expected = info
        .expected_sha256
        .as_deref()
        .filter(|s| is_valid_sha256_hex(s))
        .ok_or_else(|| {
            "发布资产缺少有效的 SHA-256 校验摘要，出于安全原因拒绝自动下载，请前往 GitHub Release 页面手动安装".to_string()
        })?;
    let file_name =
        sanitize_asset_filename(info.asset_name.as_deref().unwrap_or("LMCODE-Setup.exe"));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .user_agent(format!("LMCODE-Desktop/{CURRENT_VERSION}"))
        .build()
        .map_err(|err| err.to_string())?;

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("下载安装包失败: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载返回 HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| format!("读取安装包字节失败: {err}"))?;

    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err(format!(
            "安装包 SHA-256 校验失败（预期 {expected}，实际 {actual}）"
        ));
    }

    let target_dir = lmcode_core::config::lmcode_home().join("updates");
    std::fs::create_dir_all(&target_dir).map_err(|err| err.to_string())?;
    let target = target_dir.join(&file_name);
    std::fs::write(&target, &bytes).map_err(|err| format!("保存安装包失败: {err}"))?;
    Ok(target)
}

pub fn launch_installer(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("安装包文件不存在".to_string());
    }
    // Use OS shell association (`ShellExecuteW` on Windows) so UAC elevation prompts work cleanly.
    open::that(path).map_err(|err| format!("启动安装程序失败: {err}"))
}

fn sanitize_asset_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("LMCODE-Setup.exe");
    let clean: String = base
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '\0') && !c.is_control())
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        "LMCODE-Setup.exe".to_string()
    } else {
        clean
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_sha256_sums(text: &str, target_name: &str) -> Option<String> {
    let target_lower = target_name.to_ascii_lowercase();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let hash_lower = hash.to_ascii_lowercase();
        if !is_valid_sha256_hex(&hash_lower) {
            continue;
        }
        let rest = trimmed[hash.len()..].trim();
        if !rest.is_empty() {
            let clean = rest.trim_start_matches('*').to_ascii_lowercase();
            let base = clean.rsplit(['/', '\\']).next().unwrap_or(&clean);
            if base == target_lower {
                return Some(hash_lower);
            }
        } else if text.lines().filter(|l| !l.trim().is_empty()).count() == 1 {
            // Single-hash `.sha256` sidecar file without filename column.
            return Some(hash_lower);
        }
    }
    None
}

fn pick_platform_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    let matches_arch = |lower: &str| -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            lower.contains("arm64") || lower.contains("aarch64")
        }
        #[cfg(target_arch = "x86_64")]
        {
            lower.contains("x64")
                || lower.contains("x86_64")
                || lower.contains("amd64")
                || (!lower.contains("arm64") && !lower.contains("aarch64"))
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = lower;
            true
        }
    };

    #[cfg(windows)]
    {
        assets
            .iter()
            .find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower.ends_with(".exe") && !lower.contains("blockmap") && matches_arch(&lower)
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.ends_with(".msi") && matches_arch(&lower)
                })
            })
    }
    #[cfg(target_os = "macos")]
    {
        assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.ends_with(".dmg") && matches_arch(&lower)
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.ends_with(".appimage") && matches_arch(&lower)
        })
    }
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    #[derive(PartialEq, Eq)]
    enum PreIdent {
        Num(u64),
        Str(String),
    }
    impl Ord for PreIdent {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            match (self, other) {
                (Self::Num(a), Self::Num(b)) => a.cmp(b),
                // SemVer 2.0.0 §11.4.3: numeric identifiers have lower precedence than non-numeric.
                (Self::Num(_), Self::Str(_)) => std::cmp::Ordering::Less,
                (Self::Str(_), Self::Num(_)) => std::cmp::Ordering::Greater,
                (Self::Str(a), Self::Str(b)) => a.cmp(b),
            }
        }
    }
    impl PartialOrd for PreIdent {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Semver {
        major: u64,
        minor: u64,
        patch: u64,
        /// `true` for stable releases (sorts greater than prerelease `false`).
        is_stable: bool,
        prerelease: Vec<PreIdent>,
    }

    let parse = |s: &str| -> Semver {
        let stripped = s
            .trim()
            .trim_start_matches('v')
            .split('+')
            .next()
            .unwrap_or("");
        let (core, pre) = match stripped.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (stripped, None),
        };
        let mut parts = core.split('.');
        let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let prerelease = pre
            .map(|p| {
                p.split('.')
                    .map(|ident| match ident.parse::<u64>() {
                        Ok(n) => PreIdent::Num(n),
                        Err(_) => PreIdent::Str(ident.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Semver {
            major,
            minor,
            patch,
            is_stable: pre.is_none(),
            prerelease,
        }
    };
    parse(candidate) > parse(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_and_prereleases_correctly() {
        assert!(is_newer_version("0.10.2", "0.10.3"));
        assert!(is_newer_version("0.10.3", "v1.0.0"));
        assert!(is_newer_version("0.10.3-rc.1", "0.10.3"));
        assert!(is_newer_version("0.10.3-rc.2", "0.10.3-rc.10"));
        assert!(!is_newer_version("0.10.3-rc.10", "0.10.3-rc.2"));
        assert!(!is_newer_version("0.10.3", "0.10.3-rc.1"));
        assert!(!is_newer_version("0.10.3", "0.10.3"));
        assert!(!is_newer_version("0.10.3", "0.10.2"));
    }

    #[test]
    fn parses_sha256_sums_and_sanitizes_filenames() {
        let hash = "a".repeat(64);
        let body = format!("{hash}  *LMCODE Setup 0.10.4 x64.exe\n");
        assert_eq!(
            parse_sha256_sums(&body, "LMCODE Setup 0.10.4 x64.exe").as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(
            sanitize_asset_filename("../../evil/installer.exe"),
            "installer.exe"
        );
    }
}
