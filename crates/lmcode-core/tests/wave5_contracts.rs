//! Wave 5 contract tests for Bash compound-rule enforcement, leap-day cron
//! scheduling, token usage cache accounting, and canonical path containment.

use chrono::{Datelike, Local, TimeZone};
use lmcode_core::cron_expr::CronExpression;
use lmcode_core::tools::{BashTool, Tool};
use lmcode_llm::usage::TokenUsage;
use serde_json::json;

#[test]
fn bash_wildcard_allow_fails_closed_on_compound_subshell_and_redirection() {
    let bash = BashTool::new();

    // Safe single command and pure fd-to-fd dup match wildcard allow rules.
    assert!(bash.matches_rule_for_decision(&json!({"command": "git status"}), "git *", true));
    assert!(bash.matches_rule_for_decision(&json!({"command": "git status 2>&1"}), "git *", true));

    // Compound chains, command substitution, and file redirections must NOT be
    // allowed by `Bash(git *)`.
    assert!(!bash.matches_rule_for_decision(
        &json!({"command": "git status && rm -rf /"}),
        "git *",
        true
    ));
    assert!(!bash.matches_rule_for_decision(
        &json!({"command": "git status; cat /etc/passwd"}),
        "git *",
        true
    ));
    assert!(!bash.matches_rule_for_decision(
        &json!({"command": "git status $(whoami)"}),
        "git *",
        true
    ));
    assert!(!bash.matches_rule_for_decision(
        &json!({"command": "git status > /tmp/out"}),
        "git *",
        true
    ));

    // Deny/ask rules (`allow_decision = false`) match any subcommand in a chain.
    assert!(bash.matches_rule_for_decision(
        &json!({"command": "git status && rm -rf /"}),
        "rm *",
        false
    ));
}

#[test]
fn cron_handles_leap_day_and_rejects_impossible_dates_fast() {
    let leap = CronExpression::parse("0 0 29 2 *").expect("parse leap day");
    let start = Local
        .with_ymd_and_hms(2025, 3, 1, 0, 0, 0)
        .single()
        .expect("local time");
    let next = leap.next_after(&start).expect("leap day exists in 2028");
    assert_eq!(next.year(), 2028);
    assert_eq!(next.month(), 2);
    assert_eq!(next.day(), 29);

    let impossible = CronExpression::parse("0 0 31 2 *").expect("parse feb 31");
    assert!(impossible.next_after(&start).is_none());
}

#[test]
fn token_usage_accounts_for_anthropic_cache_without_double_counting_openai() {
    let anthropic = TokenUsage {
        input_tokens: 100,
        output_tokens: 50,
        cache_read_tokens: Some(400),
        cache_creation_tokens: Some(200),
        input_excludes_cache: true,
    };
    assert_eq!(anthropic.total_input(), 700);
    assert_eq!(anthropic.total(), 750);

    let openai = TokenUsage {
        input_tokens: 500,
        output_tokens: 50,
        cache_read_tokens: Some(400),
        cache_creation_tokens: None,
        input_excludes_cache: false,
    };
    assert_eq!(openai.total_input(), 500);
    assert_eq!(openai.total(), 550);
}
