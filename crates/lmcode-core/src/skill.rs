//! Skill discovery — scans the same directories as the TS implementation and
//! renders the skill list injected into the system prompt.
//!
//! Lookup order: project (`.lmcode/skills`, `.agents/skills`) wins over user
//! (`~/.lmcode/skills`, `~/.agents/skills`) on name collisions. Each skill is
//! either a directory containing `SKILL.md` or a standalone `.md` file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    User,
    Project,
    Builtin,
}

impl SkillSource {
    fn title(&self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::User => "User",
            Self::Builtin => "Builtin",
        }
    }
}

/// One discovered skill.
#[derive(Debug, Clone)]
pub struct SkillDefinition {
    pub name: String,
    pub description: String,
    /// Path of the skill's markdown file (or virtual path for built-in skills).
    pub path: PathBuf,
    pub source: SkillSource,
    /// Optional embedded instructions for built-in skills (takes precedence over `path`).
    pub inline_body: Option<String>,
}

const MAX_SKILL_BYTES: u64 = 256 * 1024;

fn read_skill_file_bounded(path: &Path) -> Result<String, String> {
    use std::io::Read;

    if let Some(blocked) = crate::permission::sensitive_file_block(&path.to_string_lossy()) {
        return Err(blocked);
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("failed to read skill file {}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("failed to inspect skill file {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "skill file {} is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_SKILL_BYTES {
        return Err(format!(
            "skill file {} exceeds maximum size ({MAX_SKILL_BYTES} bytes)",
            path.display()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SKILL_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|error| format!("failed to read skill file {}: {error}", path.display()))?;
    if buf.len() as u64 > MAX_SKILL_BYTES {
        return Err(format!(
            "skill file {} exceeds maximum size ({MAX_SKILL_BYTES} bytes)",
            path.display()
        ));
    }
    String::from_utf8(buf)
        .map_err(|error| format!("skill file {} is not valid UTF-8: {error}", path.display()))
}

impl SkillDefinition {
    /// Load the full instructions (the file body, frontmatter stripped).
    pub fn load_body(&self) -> Result<String, String> {
        if let Some(body) = &self.inline_body {
            return Ok(body.clone());
        }
        let content = read_skill_file_bounded(&self.path)?;
        Ok(strip_frontmatter(&content).to_string())
    }
}

const BUILTIN_DREAM_BODY: &str = "\
# Memory Consolidation (Dream)

Consolidate the cross-session memory store to remove duplicates, merge overlapping memos, and resolve contradictions:

1. Call `MemoryConsolidatePlan` to inspect candidate clusters and stale or conflicting memos.
2. Review each cluster carefully:
   - Merge overlapping memos into one concise, high-signal memo retaining the newest accurate details.
   - Resolve contradictions in favor of the newer/verified behavior.
   - Leave genuinely distinct memos untouched.
3. Call `MemoryConsolidateApply` with the replacement memos and obsolete IDs (it creates replacements before deleting old memos).
4. Summarize concisely what was consolidated, updated, or removed.";

/// Built-in skills shipped with LMcode (can be overridden by project/user skills of the same name).
pub fn builtin_skills() -> Vec<SkillDefinition> {
    vec![SkillDefinition {
        name: "dream".to_string(),
        description: "Consolidate and deduplicate cross-session memory memos.".to_string(),
        path: PathBuf::from("<builtin>/dream/SKILL.md"),
        source: SkillSource::Builtin,
        inline_body: Some(BUILTIN_DREAM_BODY.to_string()),
    }]
}

/// Discover skills from project and user directories, plus built-in skills.
pub fn discover_skills(cwd: &Path) -> Vec<SkillDefinition> {
    let lmcode_home = crate::config::lmcode_home();
    let user_home = dirs::home_dir();
    discover_skills_with_homes(cwd, &lmcode_home, user_home.as_deref())
}

fn discover_skills_with_homes(
    cwd: &Path,
    lmcode_home: &Path,
    user_home: Option<&Path>,
) -> Vec<SkillDefinition> {
    let mut skills: Vec<SkillDefinition> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for directory in [
        cwd.join(".lmcode").join("skills"),
        cwd.join(".agents").join("skills"),
    ] {
        collect_directory(&directory, SkillSource::Project, &mut skills, &mut seen);
    }

    let custom_lmcode_skills = lmcode_home.join("skills");
    collect_directory(
        &custom_lmcode_skills,
        SkillSource::User,
        &mut skills,
        &mut seen,
    );
    if let Some(home) = user_home {
        let default_lmcode_skills = home.join(".lmcode").join("skills");
        if default_lmcode_skills != custom_lmcode_skills {
            collect_directory(
                &default_lmcode_skills,
                SkillSource::User,
                &mut skills,
                &mut seen,
            );
        }
        collect_directory(
            &home.join(".agents").join("skills"),
            SkillSource::User,
            &mut skills,
            &mut seen,
        );
    }
    for builtin in builtin_skills() {
        if seen.insert(builtin.name.clone()) {
            skills.push(builtin);
        }
    }

    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// Discover skills from explicit directories (CLI `--skills-dir`).
///
/// Mirrors the legacy CLI contract: when directories are given explicitly,
/// automatic project/user discovery is skipped entirely.
pub fn discover_skills_in(dirs: &[std::path::PathBuf]) -> Vec<SkillDefinition> {
    let mut skills: Vec<SkillDefinition> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for directory in dirs {
        collect_directory(directory, SkillSource::Project, &mut skills, &mut seen);
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn collect_directory(
    directory: &Path,
    source: SkillSource,
    skills: &mut Vec<SkillDefinition>,
    seen: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let skill_file = if path.is_dir() {
            path.join("SKILL.md")
        } else if path
            .extension()
            .map(|extension| extension == "md")
            .unwrap_or(false)
        {
            path.clone()
        } else {
            continue;
        };
        if !skill_file.is_file() {
            continue;
        }
        if let Some(skill) = parse_skill_file(&skill_file, source)
            && seen.insert(skill.name.clone())
        {
            skills.push(skill);
        }
    }
}

fn parse_skill_file(path: &Path, source: SkillSource) -> Option<SkillDefinition> {
    let content = read_skill_file_bounded(path).ok()?;
    let frontmatter = extract_frontmatter(&content)?;
    let name = frontmatter_field(&frontmatter, "name")?;
    if name.trim().is_empty() {
        return None;
    }
    let description = frontmatter_field(&frontmatter, "description").unwrap_or_default();
    Some(SkillDefinition {
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        path: path.to_path_buf(),
        source,
        inline_body: None,
    })
}

/// Find the byte offsets `(fm_start, fm_end, body_start)` for YAML frontmatter
/// delimited by exact `---` lines (handling both LF and CRLF line endings).
fn locate_frontmatter(content: &str) -> Option<(usize, usize, usize)> {
    let bytes = content.as_bytes();
    let first_nl = content.find('\n')?;
    let first_line = content[..first_nl].trim_end_matches('\r');
    if first_line != "---" {
        return None;
    }
    let mut offset = first_nl + 1;
    let fm_start = offset;
    while offset <= bytes.len() {
        let rest = &content[offset..];
        let (line, next_offset) = match rest.find('\n') {
            Some(nl) => (&rest[..nl], offset + nl + 1),
            None => (rest, bytes.len() + 1),
        };
        if line.trim_end_matches('\r') == "---" {
            let fm_end = offset;
            let body_start = next_offset.min(bytes.len());
            return Some((fm_start, fm_end, body_start));
        }
        if next_offset > bytes.len() {
            break;
        }
        offset = next_offset;
    }
    None
}

/// Extract the text between the opening and closing `---` fences.
fn extract_frontmatter(content: &str) -> Option<String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let (fm_start, fm_end, _) = locate_frontmatter(content)?;
    Some(content[fm_start..fm_end].to_string())
}

/// Strip the frontmatter block from a skill file body.
fn strip_frontmatter(content: &str) -> &str {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    if let Some((_, _, body_start)) = locate_frontmatter(content) {
        return content
            .get(body_start..)
            .unwrap_or(content)
            .trim_start_matches(['\r', '\n']);
    }
    content
}

fn frontmatter_field(frontmatter: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    for line in frontmatter.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix(&prefix) {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(value);
            let value = value
                .strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
                .unwrap_or(value);
            return Some(value.to_string());
        }
    }
    None
}

/// Render the skill list injected into the system prompt.
pub fn render_skill_prompt(skills: &[SkillDefinition]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut lines =
        vec!["DISREGARD any earlier skill listings. Current available skills:".to_string()];
    for source in [
        SkillSource::Project,
        SkillSource::User,
        SkillSource::Builtin,
    ] {
        let group: Vec<&SkillDefinition> = skills
            .iter()
            .filter(|skill| skill.source == source)
            .collect();
        if group.is_empty() {
            continue;
        }
        lines.push(format!("### {}", source.title()));
        for skill in group {
            lines.push(format!("- {}: {}", skill.name, skill.description));
            lines.push(format!("  Path: {}", skill.path.display()));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(dir: &Path, name: &str, description: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: {description}\n---\n\n# Body\ninstructions here\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn extracts_frontmatter_with_quotes_and_bom() {
        let content = "\u{feff}---\nname: \"my-skill\"\ndescription: 'Does things'\n---\nbody";
        let frontmatter = extract_frontmatter(content).unwrap();
        assert_eq!(frontmatter_field(&frontmatter, "name").unwrap(), "my-skill");
        assert_eq!(
            frontmatter_field(&frontmatter, "description").unwrap(),
            "Does things"
        );
        assert!(frontmatter_field(&frontmatter, "missing").is_none());
    }

    #[test]
    fn strip_frontmatter_returns_the_body() {
        let content = "---\nname: x\ndescription: y\n---\n\n# Heading\ntext";
        assert_eq!(strip_frontmatter(content), "# Heading\ntext");
        assert_eq!(strip_frontmatter("no frontmatter"), "no frontmatter");
    }

    #[test]
    fn discovers_project_and_user_skills_with_project_priority() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_skill(
            &project.path().join(".agents").join("skills"),
            "shared",
            "project version",
        );
        write_skill(
            &project.path().join(".agents").join("skills"),
            "only-project",
            "p",
        );
        write_skill(
            &home.path().join(".agents").join("skills"),
            "shared",
            "user version",
        );
        write_skill(
            &home.path().join(".agents").join("skills"),
            "only-user",
            "u",
        );

        // discover_skills uses dirs::home_dir(); simulate by scanning directly.
        let mut skills = Vec::new();
        let mut seen = HashSet::new();
        collect_directory(
            &project.path().join(".agents").join("skills"),
            SkillSource::Project,
            &mut skills,
            &mut seen,
        );
        collect_directory(
            &home.path().join(".agents").join("skills"),
            SkillSource::User,
            &mut skills,
            &mut seen,
        );
        skills.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(
            skills.len(),
            3,
            "duplicate name collapses to project version"
        );
        let shared = skills.iter().find(|skill| skill.name == "shared").unwrap();
        assert_eq!(shared.source, SkillSource::Project);
        assert_eq!(shared.description, "project version");
    }

    #[test]
    fn renders_grouped_skill_prompt() {
        let skills = vec![
            SkillDefinition {
                name: "alpha".to_string(),
                description: "first".to_string(),
                path: PathBuf::from("/p/alpha/SKILL.md"),
                source: SkillSource::Project,
                inline_body: None,
            },
            SkillDefinition {
                name: "beta".to_string(),
                description: "second".to_string(),
                path: PathBuf::from("/u/beta/SKILL.md"),
                source: SkillSource::User,
                inline_body: None,
            },
        ];
        let rendered = render_skill_prompt(&skills);
        assert!(rendered.starts_with("DISREGARD any earlier skill listings."));
        assert!(rendered.contains("### Project"));
        assert!(rendered.contains("### User"));
        assert!(rendered.contains("- alpha: first"));
        assert!(rendered.contains("Path: /p/alpha/SKILL.md"));
        assert!(render_skill_prompt(&[]).is_empty());
    }

    #[test]
    fn loads_skill_body_without_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "demo", "d");
        let skill =
            parse_skill_file(&dir.path().join("demo").join("SKILL.md"), SkillSource::User).unwrap();
        let body = skill.load_body().unwrap();
        assert!(body.starts_with("# Body"), "got: {body:?}");
        assert!(!body.contains("name: demo"));
    }

    #[test]
    fn parses_crlf_frontmatter_and_preserves_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.md");
        std::fs::write(
            &path,
            "---\r\nname: crlf-skill\r\ndescription: works on windows\r\n---\r\n# Instructions\r\nUse --- inline safely\r\n",
        )
        .unwrap();
        let skill = parse_skill_file(&path, SkillSource::Project).unwrap();
        assert_eq!(skill.name, "crlf-skill");
        assert_eq!(skill.description, "works on windows");
        let body = skill.load_body().unwrap();
        assert!(body.starts_with("# Instructions"), "got: {body:?}");
        assert!(body.contains("Use --- inline safely"), "got: {body:?}");
    }

    #[test]
    fn custom_lmcode_home_skills_take_priority_over_default_home() {
        let project = tempfile::tempdir().unwrap();
        let custom_home = tempfile::tempdir().unwrap();
        let user_home = tempfile::tempdir().unwrap();

        write_skill(&custom_home.path().join("skills"), "shared", "from custom");
        write_skill(&custom_home.path().join("skills"), "only-custom", "c");
        write_skill(
            &user_home.path().join(".lmcode").join("skills"),
            "shared",
            "from default",
        );

        let skills =
            discover_skills_with_homes(project.path(), custom_home.path(), Some(user_home.path()));
        let shared = skills.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(shared.description, "from custom");
        assert!(skills.iter().any(|s| s.name == "only-custom"));
    }
}
