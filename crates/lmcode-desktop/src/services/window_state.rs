//! Persistent desktop UI preferences (window geometry, theme, pinned
//! sessions, recent project directories, sidebar state) stored at
//! `~/.lmcode/desktop-state.json`.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

const MAX_RECENT_PROJECTS: usize = 20;

/// Canonical path key for cross-separator deduplication; case-folded only on
/// Windows, where paths are case-insensitive. On case-sensitive filesystems
/// `/home/Dev/app` and `/home/dev/app` are distinct projects and must not merge.
pub fn normalize_project_key(work_dir: &str) -> String {
    let mut norm = work_dir.trim().replace('\\', "/");
    while norm.len() > 3 && norm.ends_with('/') {
        norm.pop();
    }
    if cfg!(windows) {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopState {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default = "default_width")]
    pub window_width: f32,
    #[serde(default = "default_height")]
    pub window_height: f32,
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    #[serde(default)]
    pub pinned_sessions: Vec<String>,
    #[serde(default)]
    pub recent_projects: Vec<String>,
    #[serde(default)]
    pub last_work_dir: Option<String>,
    #[serde(default)]
    pub last_session_id: Option<String>,
    #[serde(default)]
    pub default_thinking: Option<String>,
    #[serde(default = "default_font_scale")]
    pub font_scale: f32,
    #[serde(default)]
    pub send_with_ctrl_enter: bool,
    #[serde(default = "default_true")]
    pub show_welcome_starters: bool,
}

fn default_width() -> f32 {
    1280.0
}

fn default_height() -> f32 {
    820.0
}

fn default_true() -> bool {
    true
}

fn default_font_scale() -> f32 {
    1.0
}

impl Default for DesktopState {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            window_width: default_width(),
            window_height: default_height(),
            sidebar_open: true,
            pinned_sessions: Vec::new(),
            recent_projects: Vec::new(),
            last_work_dir: None,
            last_session_id: None,
            default_thinking: None,
            font_scale: default_font_scale(),
            send_with_ctrl_enter: false,
            show_welcome_starters: true,
        }
    }
}

impl DesktopState {
    pub fn state_path() -> PathBuf {
        lmcode_core::config::lmcode_home().join("desktop-state.json")
    }

    pub fn load() -> Self {
        let path = Self::state_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut parsed: Self =
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
        if !parsed.window_width.is_finite() {
            parsed.window_width = default_width();
        }
        if !parsed.window_height.is_finite() {
            parsed.window_height = default_height();
        }
        parsed.window_width = parsed.window_width.clamp(920.0, 3840.0);
        parsed.window_height = parsed.window_height.clamp(620.0, 2160.0);
        if !parsed.font_scale.is_finite() {
            parsed.font_scale = default_font_scale();
        }
        parsed.font_scale = parsed.font_scale.clamp(0.85, 1.25);
        parsed
    }

    pub fn save(&self) {
        if cfg!(test) {
            return;
        }
        let path = Self::state_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            // PID-unique temp file so multiple concurrent desktop windows never collide on write.
            let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    pub fn is_pinned(&self, session_id: &str) -> bool {
        self.pinned_sessions.iter().any(|id| id == session_id)
    }

    pub fn toggle_pin(&mut self, session_id: &str) -> bool {
        if let Some(pos) = self.pinned_sessions.iter().position(|id| id == session_id) {
            self.pinned_sessions.remove(pos);
            false
        } else {
            self.pinned_sessions.insert(0, session_id.to_string());
            true
        }
    }

    pub fn record_project(&mut self, work_dir: &str) {
        let trimmed = work_dir.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_key = normalize_project_key(trimmed);
        self.recent_projects
            .retain(|dir| normalize_project_key(dir) != target_key);
        self.recent_projects.insert(0, trimmed.to_string());
        self.recent_projects.truncate(MAX_RECENT_PROJECTS);
        self.last_work_dir = Some(trimmed.to_string());
    }

    pub fn deduped_projects(&self, extra: &[String]) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for dir in self.recent_projects.iter().chain(extra.iter()) {
            let key = normalize_project_key(dir);
            if !key.is_empty() && seen.insert(key) {
                out.push(dir.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_pin_and_record_project_deduplicate_across_slashes() {
        let mut state = DesktopState::default();
        assert!(state.toggle_pin("s1"));
        assert!(state.is_pinned("s1"));
        assert!(!state.toggle_pin("s1"));
        assert!(!state.is_pinned("s1"));

        state.record_project("E:\\repo-a\\");
        state.record_project("E:\\repo-b");
        state.record_project("e:/repo-a");
        assert_eq!(state.recent_projects, vec!["e:/repo-a", "E:\\repo-b"]);
    }

    #[cfg(unix)]
    #[test]
    fn project_keys_stay_case_sensitive_off_windows() {
        assert_ne!(
            normalize_project_key("/home/Dev/app"),
            normalize_project_key("/home/dev/app")
        );
        let mut state = DesktopState::default();
        state.record_project("/home/Dev/app");
        state.record_project("/home/dev/app");
        assert_eq!(state.recent_projects.len(), 2);
    }
}
