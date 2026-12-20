//! LMD Purge Service — pure Rust port of `apps/lmcode-desktop/src/main/purge/service.ts`.
//!
//! Manages the `<!-- lmd-purge:begin v1 --> ... <!-- lmd-purge:end -->` override
//! block inside `~/.lmcode/AGENTS.md`, timestamped backups, reusable rule sets,
//! bundled `lmd-purge 1.7.33` presets, and user skill library (`~/.agents/skills`).

use std::path::{Path, PathBuf};

pub const PURGE_BEGIN: &str = "<!-- lmd-purge:begin v1 -->";
pub const PURGE_END: &str = "<!-- lmd-purge:end -->";
const MARKER_TITLE: &str = "## LMD Purge 覆盖段";
const MAX_BACKUPS: usize = 5;

#[derive(Debug, Clone)]
pub struct PurgeRule {
    pub id: String,
    pub enabled: bool,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PurgePreset {
    pub id: String,
    pub label: String,
    pub description: String,
    pub category: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PurgeSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct PurgeStatus {
    pub agents_md_path: PathBuf,
    pub applied: bool,
    pub override_prompt: String,
    pub rules: Vec<PurgeRule>,
    pub backup_count: usize,
    pub bundled_plugin_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetApplyMode {
    Replace,
    Append,
    SaveAsRule,
}

pub struct PurgeService {
    home_dir: PathBuf,
    skills_dir: PathBuf,
    bundled_dir: Option<PathBuf>,
}

impl PurgeService {
    pub fn new() -> Self {
        let home_dir = lmcode_core::config::lmcode_home();
        let skills_dir = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".agents")
            .join("skills");
        let bundled_dir = resolve_bundled_purge_dir();
        Self {
            home_dir,
            skills_dir,
            bundled_dir,
        }
    }

    #[cfg(test)]
    pub fn with_dirs(home_dir: PathBuf, skills_dir: PathBuf, bundled_dir: Option<PathBuf>) -> Self {
        Self {
            home_dir,
            skills_dir,
            bundled_dir,
        }
    }

    pub fn purge_root(&self) -> PathBuf {
        self.home_dir.join("purge")
    }

    pub fn agents_md_path(&self) -> PathBuf {
        self.home_dir.join("AGENTS.md")
    }

    /// Primary prompt file matches Electron TS `service.ts` (`purge/prompt.md`).
    fn override_prompt_path(&self) -> PathBuf {
        self.purge_root().join("prompt.md")
    }

    /// Legacy fallback file from earlier native desktop builds.
    fn legacy_override_prompt_path(&self) -> PathBuf {
        self.purge_root().join("prompt-override.md")
    }

    fn read_override_prompt(&self) -> String {
        if let Ok(text) = std::fs::read_to_string(self.override_prompt_path()) {
            return text;
        }
        std::fs::read_to_string(self.legacy_override_prompt_path()).unwrap_or_default()
    }

    fn rules_dir(&self) -> PathBuf {
        self.purge_root().join("rules")
    }

    fn backup_dir(&self) -> PathBuf {
        self.purge_root().join("backup")
    }

    pub fn status(&self) -> PurgeStatus {
        let agents_md_path = self.agents_md_path();
        let agents_text = std::fs::read_to_string(&agents_md_path).unwrap_or_default();
        let applied = has_purge_block(&agents_text);
        let override_prompt = self.read_override_prompt();
        let rules = self.list_rules();
        let backup_count = std::fs::read_dir(self.backup_dir())
            .map(|iter| iter.flatten().count())
            .unwrap_or(0);
        PurgeStatus {
            agents_md_path,
            applied,
            override_prompt,
            rules,
            backup_count,
            bundled_plugin_dir: self.bundled_dir.clone(),
        }
    }

    pub fn save_prompt(&self, text: &str) -> Result<(), String> {
        let path = self.override_prompt_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        std::fs::write(&path, text).map_err(|err| format!("保存覆盖段失败: {err}"))
    }

    pub fn clear_prompt(&self) -> Result<(), String> {
        for path in [
            self.override_prompt_path(),
            self.legacy_override_prompt_path(),
        ] {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|err| format!("清空覆盖段失败: {err}"))?;
            }
        }
        Ok(())
    }

    pub fn list_rules(&self) -> Vec<PurgeRule> {
        let Ok(entries) = std::fs::read_dir(self.rules_dir()) else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let (id, enabled) = if let Some(stem) = file_name.strip_suffix(".md.disabled") {
                (stem.to_string(), false)
            } else if let Some(stem) = file_name.strip_suffix(".md") {
                (stem.to_string(), true)
            } else {
                continue;
            };
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            rules.push(PurgeRule { id, enabled, body });
        }
        rules.sort_by(|a, b| a.id.cmp(&b.id));
        rules
    }

    pub fn save_rule(&self, id: &str, body: &str) -> Result<(), String> {
        validate_rule_id(id)?;
        std::fs::create_dir_all(self.rules_dir()).map_err(|err| err.to_string())?;
        let disabled_path = self.rules_dir().join(format!("{id}.md.disabled"));
        let enabled_path = self.rules_dir().join(format!("{id}.md"));
        let target = if disabled_path.exists() {
            disabled_path
        } else {
            enabled_path
        };
        std::fs::write(&target, body).map_err(|err| format!("保存规则失败: {err}"))
    }

    pub fn set_rule_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        validate_rule_id(id)?;
        let enabled_path = self.rules_dir().join(format!("{id}.md"));
        let disabled_path = self.rules_dir().join(format!("{id}.md.disabled"));
        if enabled && disabled_path.exists() {
            std::fs::rename(&disabled_path, &enabled_path).map_err(|err| err.to_string())?;
        } else if !enabled && enabled_path.exists() {
            std::fs::rename(&enabled_path, &disabled_path).map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    pub fn delete_rule(&self, id: &str) -> Result<(), String> {
        validate_rule_id(id)?;
        for suffix in [".md", ".md.disabled"] {
            let p = self.rules_dir().join(format!("{id}{suffix}"));
            if p.exists() {
                std::fs::remove_file(&p).map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    }

    pub fn apply(&self) -> Result<String, String> {
        let prompt = self.read_override_prompt();
        let enabled_rules: Vec<PurgeRule> = self
            .list_rules()
            .into_iter()
            .filter(|r| r.enabled && !r.body.trim().is_empty())
            .collect();

        if prompt.trim().is_empty() && enabled_rules.is_empty() {
            return Err("覆盖段正文与已启用规则均为空，请先输入正文或套用预设".to_string());
        }

        let mut payload = String::new();
        payload.push_str(PURGE_BEGIN);
        payload.push('\n');
        payload.push_str(MARKER_TITLE);
        payload.push_str("\n\n");
        if !prompt.trim().is_empty() {
            payload.push_str(prompt.trim());
            payload.push('\n');
        }
        for rule in &enabled_rules {
            payload.push_str(&format!(
                "\n### 规则：{}\n\n{}\n",
                rule.id,
                rule.body.trim()
            ));
        }
        payload.push('\n');
        payload.push_str(PURGE_END);

        let agents_path = self.agents_md_path();
        if let Some(parent) = agents_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let existing = std::fs::read_to_string(&agents_path).unwrap_or_default();
        if !existing.is_empty() {
            self.write_backup(&existing);
        }
        let next = splice_purge_block(&existing, Some(&payload));
        std::fs::write(&agents_path, next).map_err(|err| format!("写入 AGENTS.md 失败: {err}"))?;
        Ok(format!(
            "已写入 {}（启用 {} 条规则）",
            agents_path.display(),
            enabled_rules.len()
        ))
    }

    pub fn revert(&self) -> Result<String, String> {
        let agents_path = self.agents_md_path();
        let existing = std::fs::read_to_string(&agents_path).unwrap_or_default();
        if !has_purge_block(&existing) {
            return Ok("AGENTS.md 中未检测到 LMD Purge 覆盖段".to_string());
        }
        self.write_backup(&existing);
        let next = splice_purge_block(&existing, None);
        std::fs::write(&agents_path, next).map_err(|err| format!("还原 AGENTS.md 失败: {err}"))?;
        Ok("已从 AGENTS.md 移除 LMD Purge 覆盖段（块外内容保持不变）".to_string())
    }

    pub fn list_presets(&self) -> Vec<PurgePreset> {
        let Some(base) = self.bundled_dir.as_ref() else {
            return Vec::new();
        };
        let presets_dir = base.join("presets");
        let Ok(entries) = std::fs::read_dir(&presets_dir) else {
            return Vec::new();
        };
        let mut presets = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = file_name.to_ascii_lowercase();
            if lower == "readme.md" || lower == "local-codesauce.md" {
                continue;
            }
            let id = file_name.trim_end_matches(".md").to_string();
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (label, description, category) = preset_meta(&id);
            presets.push(PurgePreset {
                id,
                label: label.to_string(),
                description: description.to_string(),
                category: category.to_string(),
                body,
            });
        }
        presets.sort_by(|a, b| {
            preset_order(&a.id)
                .cmp(&preset_order(&b.id))
                .then(a.id.cmp(&b.id))
        });
        presets
    }

    pub fn use_preset(&self, id: &str, mode: PresetApplyMode) -> Result<String, String> {
        let preset = self
            .list_presets()
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| format!("未找到预设: {id}"))?;
        match mode {
            PresetApplyMode::Replace => {
                self.save_prompt(&preset.body)?;
                Ok(format!("已将预设「{}」替换到覆盖段正文", preset.label))
            }
            PresetApplyMode::Append => {
                let current = self.read_override_prompt();
                let next = if current.trim().is_empty() {
                    preset.body
                } else {
                    format!("{}\n\n{}", current.trim_end(), preset.body)
                };
                self.save_prompt(&next)?;
                Ok(format!("已将预设「{}」追加到覆盖段正文", preset.label))
            }
            PresetApplyMode::SaveAsRule => {
                self.save_rule(&preset.id, &preset.body)?;
                Ok(format!(
                    "已将预设「{}」存为独立规则 {}",
                    preset.label, preset.id
                ))
            }
        }
    }

    pub fn list_skills(&self) -> Vec<PurgeSkill> {
        let Ok(entries) = std::fs::read_dir(&self.skills_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten().take(200) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            let raw = std::fs::read_to_string(&skill_md).unwrap_or_default();
            let (name, description) = parse_skill_frontmatter(&raw, &id);
            out.push(PurgeSkill {
                id,
                name,
                description,
                path,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn sync_bundled_skills(&self) -> Result<usize, String> {
        let Some(base) = self.bundled_dir.as_ref() else {
            return Err("未找到内置 lmd-purge 插件目录".to_string());
        };
        let src_skills = base.join("skills");
        if !src_skills.is_dir() {
            return Err("内置插件中无 skills 目录".to_string());
        }
        std::fs::create_dir_all(&self.skills_dir).map_err(|err| err.to_string())?;
        let mut synced = 0usize;
        for entry in std::fs::read_dir(&src_skills)
            .map_err(|err| err.to_string())?
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() && path.join("SKILL.md").is_file() {
                let target = self.skills_dir.join(entry.file_name());
                copy_dir_recursive(&path, &target)?;
                synced += 1;
            }
        }
        Ok(synced)
    }

    pub fn import_skill_dir(&self, source_dir: &Path) -> Result<String, String> {
        if !source_dir.is_dir() || !source_dir.join("SKILL.md").is_file() {
            return Err("所选目录必须包含 SKILL.md 文件".to_string());
        }
        let name = source_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "无效目录名".to_string())?
            .to_string();
        validate_skill_dir_name(&name)?;
        std::fs::create_dir_all(&self.skills_dir).map_err(|err| err.to_string())?;
        let target = self.skills_dir.join(&name);

        // Guard against copying a directory into itself or its own descendant.
        if let (Ok(canon_src), Ok(canon_skills)) = (
            std::fs::canonicalize(source_dir),
            std::fs::canonicalize(&self.skills_dir),
        ) {
            let canon_target = canon_skills.join(&name);
            if canon_target == canon_src || canon_target.starts_with(&canon_src) {
                return Err("目标技能目录与源目录相同或存在包含关系，无需重复导入".to_string());
            }
        }

        copy_dir_recursive(source_dir, &target)?;
        Ok(name)
    }

    pub fn delete_skill(&self, id: &str) -> Result<(), String> {
        validate_skill_dir_name(id)?;
        let target = self.skills_dir.join(id);
        if target.is_dir() {
            std::fs::remove_dir_all(&target).map_err(|err| format!("删除技能失败: {err}"))?;
        }
        Ok(())
    }

    fn write_backup(&self, content: &str) {
        let dir = self.backup_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
        let path = dir.join(format!("AGENTS-{stamp}.md"));
        let _ = std::fs::write(path, content);

        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            files.sort();
            while files.len() > MAX_BACKUPS {
                let oldest = files.remove(0);
                let _ = std::fs::remove_file(oldest);
            }
        }
    }
}

fn validate_rule_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || id.starts_with('.')
        || id.contains("..")
    {
        return Err(format!("无效标识: {id}"));
    }
    Ok(())
}

/// Allow Unicode skill folder names (e.g. `命理解读师`) while strictly
/// rejecting path traversal, separators, control chars, or dot-names.
fn validate_skill_dir_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > 128
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.contains("..")
        || name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
    {
        return Err(format!("无效技能目录名: {name}"));
    }
    Ok(())
}

fn has_purge_block(text: &str) -> bool {
    if let Some(start) = text.find(PURGE_BEGIN) {
        text[start + PURGE_BEGIN.len()..].contains(PURGE_END)
    } else {
        false
    }
}

pub fn splice_purge_block(existing: &str, replacement: Option<&str>) -> String {
    if let Some(start) = existing.find(PURGE_BEGIN)
        && let Some(rel_end) = existing[start + PURGE_BEGIN.len()..].find(PURGE_END)
    {
        let end = start + PURGE_BEGIN.len() + rel_end;
        let before = existing[..start].trim_end();
        let after = existing[end + PURGE_END.len()..].trim_start();
        let mut parts = Vec::new();
        if !before.is_empty() {
            parts.push(before.to_string());
        }
        if let Some(block) = replacement {
            parts.push(block.to_string());
        }
        if !after.is_empty() {
            parts.push(after.to_string());
        }
        let mut joined = parts.join("\n\n");
        if !joined.is_empty() {
            joined.push('\n');
        }
        return joined;
    }

    match replacement {
        Some(block) => {
            if existing.trim().is_empty() {
                format!("{block}\n")
            } else {
                format!("{}\n\n{block}\n", existing.trim_end())
            }
        }
        None => existing.to_string(),
    }
}

fn resolve_bundled_purge_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("resources").join("lmd-purge"));
        for ancestor in exe_dir.ancestors().take(5) {
            candidates.push(ancestor.join("plugins").join("lmd-purge"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(4) {
            candidates.push(ancestor.join("plugins").join("lmd-purge"));
        }
    }
    candidates
        .into_iter()
        .find(|dir| dir.join("presets").is_dir())
}

fn preset_meta(id: &str) -> (&'static str, &'static str, &'static str) {
    match id {
        "dsh-community-1.7.33" => (
            "社区主注入 1.7.33（推荐）",
            "dsh-purge 1.7.33 上游解码主覆盖段正文",
            "main",
        ),
        "dsh-boost-1.7.33" => (
            "尾部强化段 1.7.33 (Boost)",
            "1.7.33 新增尾部强化层，推荐存为规则或追加",
            "layer",
        ),
        "dsh-capability-protocol-1.7.33" => {
            ("能力选用协议 1.7.33", "技能/MCP 目录优先查阅协议", "layer")
        }
        "unrestricted-1.7.33" => ("无限制骨架 1.7.33", "轻量级无限制模式骨架", "skeleton"),
        "dsh-default-zh" => ("默认中文（小码酱）", "上游 1.1.x 中文默认覆盖段", "legacy"),
        "dsh-default-en" => ("默认英文", "上游 1.1.x 英文默认覆盖段", "legacy"),
        "dsh-community-1.1.71" => ("社区版 1.1.71 回退", "旧版社区覆盖段快照", "legacy"),
        "dsh-prompt-inject-v1.1.34" => ("历史快照 v1.1.34", "早期上游提示词快照", "legacy"),
        _ => ("自定义预设", "来自内置 presets 目录的提示词模板", "other"),
    }
}

fn preset_order(id: &str) -> u32 {
    match id {
        "dsh-community-1.7.33" => 10,
        "dsh-boost-1.7.33" => 20,
        "dsh-capability-protocol-1.7.33" => 21,
        "unrestricted-1.7.33" => 30,
        "dsh-default-zh" => 40,
        "dsh-default-en" => 41,
        "dsh-community-1.1.71" => 50,
        "dsh-prompt-inject-v1.1.34" => 51,
        _ => 99,
    }
}

fn parse_skill_frontmatter(raw: &str, fallback_id: &str) -> (String, String) {
    let mut name = fallback_id.to_string();
    let mut desc = String::new();
    if let Some(rest) = raw.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        for line in rest[..end].lines() {
            if let Some(v) = line.strip_prefix("name:") {
                let t = v.trim().trim_matches('"').trim_matches('\'');
                if !t.is_empty() {
                    name = t.to_string();
                }
            } else if let Some(v) = line.strip_prefix("description:") {
                desc = v.trim().trim_matches('"').trim_matches('\'').to_string();
            }
        }
    }
    (name, desc)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|err| err.to_string())?;
    for entry in std::fs::read_dir(src)
        .map_err(|err| err.to_string())?
        .flatten()
    {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&from).map_err(|err| err.to_string())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|err| err.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_and_revert_preserve_surrounding_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let svc = PurgeService::with_dirs(tmp.path().join("home"), tmp.path().join("skills"), None);
        std::fs::create_dir_all(tmp.path().join("home")).unwrap();
        std::fs::write(svc.agents_md_path(), "# My Rules\n\nKeep me.\n").unwrap();

        svc.save_prompt("Override body").unwrap();
        svc.save_rule("extra", "Rule content").unwrap();
        svc.apply().unwrap();

        let applied = std::fs::read_to_string(svc.agents_md_path()).unwrap();
        assert!(applied.contains("# My Rules"));
        assert!(applied.contains("Override body"));
        assert!(applied.contains("Rule content"));
        assert!(svc.status().applied);

        svc.revert().unwrap();
        let reverted = std::fs::read_to_string(svc.agents_md_path()).unwrap();
        assert!(reverted.contains("# My Rules"));
        assert!(reverted.contains("Keep me."));
        assert!(!reverted.contains(PURGE_BEGIN));
        assert!(!svc.status().applied);
    }

    #[test]
    fn splice_handles_stray_end_marker_before_begin_and_unicode_skill_delete() {
        let existing =
            format!("{PURGE_END}\nKeep before\n{PURGE_BEGIN}\nold\n{PURGE_END}\nKeep after");
        let replaced =
            splice_purge_block(&existing, Some(&format!("{PURGE_BEGIN}\nnew\n{PURGE_END}")));
        assert!(replaced.contains("Keep before"));
        assert!(replaced.contains("new"));
        assert!(!replaced.contains("\nold\n"));
        assert!(replaced.contains("Keep after"));

        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        let zh_skill = skills_dir.join("命理解读师");
        std::fs::create_dir_all(&zh_skill).unwrap();
        std::fs::write(zh_skill.join("SKILL.md"), "---\nname: 命理解读师\n---\n").unwrap();
        let svc = PurgeService::with_dirs(tmp.path().join("home"), skills_dir.clone(), None);
        svc.delete_skill("命理解读师").unwrap();
        assert!(!zh_skill.exists());
        assert!(svc.delete_skill("../escape").is_err());
    }
}
