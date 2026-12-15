//! Slash command parsing for the TUI.

/// Commands understood by the TUI input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Clear,
    Exit,
    Model,
    Sessions,
    Mcp,
    Usage,
    Plan(String),
    Compact(String),
    Revoke(usize),
    Permission(String),
    Rename(String),
    Skills,
    Dream,
}

impl SlashCommand {
    /// Parse an input line; `None` when it is not a known slash command.
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix('/')?;
        let mut split = rest.splitn(2, char::is_whitespace);
        let raw_name = split.next().unwrap_or("");
        if raw_name.is_empty() || raw_name.contains('/') {
            return None;
        }
        let args = split.next().unwrap_or("").trim().to_string();
        match raw_name.to_ascii_lowercase().as_str() {
            "help" | "h" | "?" => Some(Self::Help),
            "clear" | "new" => Some(Self::Clear),
            "exit" | "quit" | "q" => Some(Self::Exit),
            "model" | "models" => Some(Self::Model),
            "sessions" | "resume" => Some(Self::Sessions),
            "mcp" => Some(Self::Mcp),
            "usage" => Some(Self::Usage),
            "plan" => Some(Self::Plan(args)),
            "compact" => Some(Self::Compact(args)),
            "revoke" | "undo" => {
                let count = if args.is_empty() {
                    1
                } else {
                    args.parse::<usize>().ok().filter(|n| *n > 0)?
                };
                Some(Self::Revoke(count))
            }
            "permission" => Some(Self::Permission(args)),
            "auto" => Some(Self::Permission("auto".to_string())),
            "yolo" | "yes" => Some(Self::Permission("yolo".to_string())),
            "manual" => Some(Self::Permission("manual".to_string())),
            "rename" | "title" => Some(Self::Rename(args)),
            "skills" => Some(Self::Skills),
            "dream" => Some(Self::Dream),
            _ => None,
        }
    }

    /// True only when `input` looks like an unrecognized slash command (starts
    /// with `/name` without a second `/` in `name`), so POSIX paths such as
    /// `/etc/hosts` or `/usr/local/bin` pass through as normal user prompts.
    pub fn is_unknown_command(input: &str) -> bool {
        let trimmed = input.trim();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return false;
        };
        let token = rest.split_whitespace().next().unwrap_or("");
        !token.is_empty() && !token.contains('/') && Self::parse(trimmed).is_none()
    }
}

/// Help text shown by `/help`.
pub const HELP_TEXT: &str = "\
/help                show this help
/clear | /new        clear conversation history
/model               switch the active model
/sessions | /resume  list and resume sessions
/plan [on|off|clear] toggle or inspect plan mode
/compact [hint]      compact earlier conversation turns
/revoke [N]          undo the last N user turns (/undo)
/permission [mode]   set manual, auto, or yolo (/auto, /yolo)
/rename <title>      rename the current session (/title)
/skills              list discovered skills
/dream               consolidate cross-session memories
/mcp                 manage MCP servers (Enter toggle · p policy · d uninstall)
/usage               show session token usage
/exit                quit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_commands_with_aliases_and_whitespace() {
        assert_eq!(SlashCommand::parse("/help"), Some(SlashCommand::Help));
        assert_eq!(SlashCommand::parse("  /quit  "), Some(SlashCommand::Exit));
        assert_eq!(SlashCommand::parse("/models"), Some(SlashCommand::Model));
        assert_eq!(
            SlashCommand::parse("/sessions extra args"),
            Some(SlashCommand::Sessions)
        );
        assert_eq!(SlashCommand::parse("/mcp"), Some(SlashCommand::Mcp));
        assert_eq!(SlashCommand::parse("/usage"), Some(SlashCommand::Usage));
        assert_eq!(
            SlashCommand::parse("/plan on"),
            Some(SlashCommand::Plan("on".to_string()))
        );
        assert_eq!(
            SlashCommand::parse("/revoke 2"),
            Some(SlashCommand::Revoke(2))
        );
        assert_eq!(SlashCommand::parse("/undo"), Some(SlashCommand::Revoke(1)));
        assert_eq!(
            SlashCommand::parse("/auto"),
            Some(SlashCommand::Permission("auto".to_string()))
        );
        assert_eq!(
            SlashCommand::parse("/rename Sprint 4"),
            Some(SlashCommand::Rename("Sprint 4".to_string()))
        );
        assert_eq!(SlashCommand::parse("/dream"), Some(SlashCommand::Dream));
    }

    #[test]
    fn rejects_non_commands_and_passes_through_posix_paths() {
        assert_eq!(SlashCommand::parse("hello"), None);
        assert_eq!(SlashCommand::parse("/nope"), None);
        assert!(SlashCommand::is_unknown_command("/nope"));
        assert_eq!(SlashCommand::parse(""), None);
        assert_eq!(SlashCommand::parse("/"), None);
        assert!(!SlashCommand::is_unknown_command("/"));
        assert_eq!(SlashCommand::parse("/etc/hosts"), None);
        assert!(!SlashCommand::is_unknown_command("/etc/hosts"));
        assert!(!SlashCommand::is_unknown_command(
            "/usr/local/bin/lm please check"
        ));
    }
}
