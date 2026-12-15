//! Terminal rendering for the turn loop: streaming text, dim reasoning,
//! tool activity, and approval prompts.
//!
//! All output goes through `anstream`, which strips ANSI sequences when the
//! output is not a terminal and enables VT processing on Windows consoles.

use anstream::{eprintln, print, println};
use anstyle::{AnsiColor, Color, Style};
use lmcode_core::agent::TurnUi;

/// Accent style (brand cyan).
fn accent() -> Style {
    Style::new().fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
}
/// Dim style for secondary text and reasoning output.
fn dim() -> Style {
    Style::new().fg_color(Some(Color::Ansi(AnsiColor::BrightBlack)))
}
fn green() -> Style {
    Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)))
}
fn red() -> Style {
    Style::new().fg_color(Some(Color::Ansi(AnsiColor::Red)))
}
fn yellow() -> Style {
    Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
}

/// Terminal UI sink.
pub struct TerminalUi {
    /// Whether a dim reasoning run is currently open (needs a style reset).
    thinking_open: bool,
}

impl TerminalUi {
    pub fn new() -> Self {
        Self {
            thinking_open: false,
        }
    }

    pub fn banner(&self, model: &str) {
        let accent = accent();
        let dim = dim();
        println!();
        println!("{accent}LMcode{accent:#} {dim}·{dim:#} {model}");
        println!("{dim}/help for commands · Ctrl+C interrupts a response · /exit to quit{dim:#}");
        println!();
    }

    pub fn prompt(&self) {
        let accent = accent();
        print!("{accent}❯{accent:#} ");
        flush_stdout();
    }

    /// Close any open reasoning run and end the assistant's output block.
    pub fn finish_turn(&mut self) {
        if self.thinking_open {
            self.thinking_open = false;
            let dim = dim();
            print!("{dim:#}");
        }
        println!();
    }

    pub fn info(&self, message: &str) {
        let dim = dim();
        eprintln!("{dim}{message}{dim:#}");
    }

    pub fn error(&self, message: &str) {
        let red = red();
        eprintln!("{red}error:{red:#} {message}");
    }

    pub fn help(&self) {
        let accent = accent();
        let dim = dim();
        println!("{accent}commands{accent:#}");
        println!("  {dim}/help{dim:#}                show this help");
        println!("  {dim}/clear{dim:#}               clear conversation history");
        println!("  {dim}/sessions{dim:#}            list sessions for this directory");
        println!("  {dim}/plan [on|off|clear]{dim:#} toggle or clear plan mode");
        println!("  {dim}/compact [hint]{dim:#}      compact earlier conversation turns");
        println!("  {dim}/revoke [N]{dim:#}          undo the last N user turns (/undo)");
        println!("  {dim}/permission [mode]{dim:#}   set manual, auto, or yolo (/auto, /yolo)");
        println!("  {dim}/rename <title>{dim:#}      rename the current session");
        println!("  {dim}/skills{dim:#}              list discovered skills");
        println!("  {dim}/dream{dim:#}               consolidate cross-session memories");
        println!("  {dim}/exit{dim:#}                quit");
    }
}

#[async_trait::async_trait]
impl TurnUi for TerminalUi {
    async fn text_delta(&mut self, text: &str) {
        if self.thinking_open {
            self.thinking_open = false;
            let dim = dim();
            print!("\n{dim:#}");
        }
        print!("{text}");
        flush_stdout();
    }

    async fn think_delta(&mut self, text: &str) {
        let dim = dim();
        if !self.thinking_open {
            self.thinking_open = true;
            print!("\n{dim}💭 ");
        }
        print!("{dim}{text}{dim:#}");
        flush_stdout();
    }

    async fn tool_start(&mut self, _id: &str, name: &str, arguments: &str) {
        if self.thinking_open {
            self.thinking_open = false;
            let dim = dim();
            print!("{dim:#}");
        }
        let yellow = yellow();
        let dim = dim();
        let clean_name = sanitize_tty_single_line(name);
        let clean_args = sanitize_tty_single_line(arguments);
        println!(
            "\n{yellow}⚙ {clean_name}{yellow:#} {dim}{}{dim:#}",
            truncate(&clean_args, 200)
        );
    }

    async fn tool_end(&mut self, _id: &str, name: &str, ok: bool, result: &str) {
        let (marker, style) = if ok { ("✓", green()) } else { ("✗", red()) };
        let clean_name = sanitize_tty_single_line(name);
        println!("  {style}{marker} {clean_name}{style:#}");
        // Show a short preview of the tool output (dim), capped at 8 lines.
        let dim = dim();
        let clean_result = sanitize_tty_text(result);
        for line in clean_result.lines().take(8) {
            println!("{dim}    {line}{dim:#}");
        }
        let total = clean_result.lines().count();
        if total > 8 {
            println!("{dim}    … ({total} lines total){dim:#}");
        }
    }

    async fn step_retrying(
        &mut self,
        next_attempt: u32,
        max_attempts: u32,
        _delay_ms: u64,
        reason: &str,
    ) {
        if self.thinking_open {
            self.thinking_open = false;
            let dim = dim();
            print!("\n{dim:#}");
        }
        let dim = dim();
        let clean = sanitize_tty_single_line(reason);
        println!(
            "\n{dim}· 网络/模型异常，正在重试 ({next_attempt}/{max_attempts}): {clean}{dim:#}"
        );
    }

    async fn approve(&mut self, name: &str, arguments: &str) -> bool {
        // Every call reaching `TurnUi::approve` has already been evaluated by
        // `lmcode_core::permission_chain::decide` and explicitly requires user
        // confirmation (even in Auto/Yolo modes for ask-rules, outside-cwd
        // writes, sensitive paths, or ExitPlanMode).
        let yellow = yellow();
        let dim = dim();
        let clean_name = sanitize_tty_single_line(name);
        let clean_args = sanitize_tty_single_line(arguments);
        println!(
            "{yellow}  approve {clean_name}?{yellow:#} {dim}{}{dim:#}",
            truncate(&clean_args, 300)
        );
        print!("  [y/N] ");
        flush_stdout();
        match read_line_async().await {
            Ok(Some(line)) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            _ => false,
        }
    }

    async fn ask_user(
        &mut self,
        questions: &[lmcode_core::tools::ask_user::UserQuestion],
    ) -> lmcode_core::tools::ask_user::AskUserAnswer {
        // A question is the interaction. Auto-approve does not skip it.
        let mut answers = serde_json::Map::new();
        for (index, question) in questions.iter().enumerate() {
            let accent = accent();
            let dim = dim();
            println!();
            println!(
                "{accent}Q{}{accent:#} {}",
                index + 1,
                sanitize_tty_text(&question.question)
            );
            if !question.header.is_empty() {
                println!(
                    "{dim}  {}{dim:#}",
                    sanitize_tty_single_line(&question.header)
                );
            }
            for (option_index, option) in question.options.iter().enumerate() {
                println!(
                    "  {accent}{}{accent:#} {}",
                    option_index + 1,
                    sanitize_tty_single_line(&option.label)
                );
                if !option.description.is_empty() {
                    println!(
                        "{dim}     {}{dim:#}",
                        sanitize_tty_text(&option.description)
                    );
                }
            }
            let hint = if question.multi_select {
                "numbers separated by commas, or type your own answer"
            } else {
                "a number, or type your own answer"
            };
            print!("{dim}  {hint} (blank to dismiss): {dim:#}");
            flush_stdout();
            let line = match read_line_async().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    return lmcode_core::tools::ask_user::AskUserAnswer::Payload(
                        serde_json::Value::Null,
                    );
                }
                Err(error) => {
                    return lmcode_core::tools::ask_user::AskUserAnswer::Failed(error.to_string());
                }
            };
            if line.trim().is_empty() {
                return lmcode_core::tools::ask_user::AskUserAnswer::Payload(
                    serde_json::Value::Null,
                );
            }
            answers.insert(
                question.question.clone(),
                answer_value(line.trim(), question),
            );
        }
        lmcode_core::tools::ask_user::AskUserAnswer::Payload(serde_json::Value::Object(answers))
    }

    async fn notice(&mut self, message: &str) {
        let dim = dim();
        let clean = sanitize_tty_text(message);
        eprintln!("{dim}{clean}{dim:#}");
    }
}

/// Map one readline onto an option label, a list of labels, or free text.
fn answer_value(
    line: &str,
    question: &lmcode_core::tools::ask_user::UserQuestion,
) -> serde_json::Value {
    let parts: Vec<&str> = line
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect();
    let indexes: Option<Vec<usize>> = parts
        .iter()
        .map(|part| part.parse::<usize>().ok())
        .collect();
    if let Some(indexes) = indexes {
        let in_range = |index: usize| (1..=question.options.len()).contains(&index);
        if question.multi_select && !indexes.is_empty() && indexes.iter().copied().all(in_range) {
            return serde_json::Value::Array(
                indexes
                    .into_iter()
                    .map(|index| {
                        serde_json::Value::String(question.options[index - 1].label.clone())
                    })
                    .collect(),
            );
        }
        if !question.multi_select && indexes.len() == 1 && in_range(indexes[0]) {
            return serde_json::Value::String(question.options[indexes[0] - 1].label.clone());
        }
    }
    serde_json::Value::String(line.to_string())
}

type StdinRx =
    tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<std::io::Result<Option<String>>>>;

/// Single dedicated OS thread reading stdin lines.
///
/// Avoids spawning competing `spawn_blocking` readers when an approval or
/// prompt future is cancelled (e.g. Ctrl+C), and prevents Tokio runtime
/// shutdown from hanging indefinitely on a blocked blocking-pool stdin read.
fn stdin_line_receiver() -> &'static StdinRx {
    static STDIN_RX: std::sync::OnceLock<StdinRx> = std::sync::OnceLock::new();
    STDIN_RX.get_or_init(|| {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = std::thread::Builder::new()
            .name("lm-stdin-reader".to_string())
            .spawn(move || {
                let stdin = std::io::stdin();
                loop {
                    let mut line = String::new();
                    match stdin.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(Ok(None));
                            break;
                        }
                        Ok(_) => {
                            if tx.send(Ok(Some(line))).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error));
                            break;
                        }
                    }
                }
            });
        tokio::sync::Mutex::new(rx)
    })
}

/// Read one line from stdin asynchronously without spawning competing readers.
pub async fn read_line_async() -> std::io::Result<Option<String>> {
    let mut rx = stdin_line_receiver().lock().await;
    match rx.recv().await {
        Some(result) => result,
        None => Ok(None),
    }
}

/// Strip ANSI CSI/OSC escape sequences and dangerous control characters while
/// preserving newlines and expanding tabs.
fn sanitize_tty_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        match ch {
            '\t' => out.push_str("    "),
            '\r' => {}
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Sanitize and flatten to a single display line (used for tool names and approval prompts).
fn sanitize_tty_single_line(text: &str) -> String {
    sanitize_tty_text(text).replace('\n', " ")
}

fn flush_stdout() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::answer_value;
    use lmcode_core::tools::ask_user::{UserQuestion, UserQuestionOption};

    fn question(multi_select: bool) -> UserQuestion {
        UserQuestion {
            question: "Which database?".to_string(),
            header: String::new(),
            options: vec![
                UserQuestionOption {
                    label: "Postgres".to_string(),
                    description: String::new(),
                },
                UserQuestionOption {
                    label: "SQLite".to_string(),
                    description: String::new(),
                },
            ],
            multi_select,
        }
    }

    #[test]
    fn numbered_answers_map_to_labels_and_other_text_passes_through() {
        let single = question(false);
        assert_eq!(answer_value("2", &single), serde_json::json!("SQLite"));
        assert_eq!(answer_value("9", &single), serde_json::json!("9"));
        assert_eq!(
            answer_value("sqlite on disk", &single),
            serde_json::json!("sqlite on disk")
        );

        let multi = question(true);
        assert_eq!(
            answer_value("1, 2", &multi),
            serde_json::json!(["Postgres", "SQLite"])
        );
        assert_eq!(
            answer_value("1 2", &multi),
            serde_json::json!(["Postgres", "SQLite"])
        );
        assert_eq!(
            answer_value("both, please", &multi),
            serde_json::json!("both, please")
        );
    }

    #[test]
    fn sanitize_tty_strips_ansi_osc_and_cr_spoofing() {
        let spoof = "\x1b[31mBash\x1b[0m\r\x1b]0;title\x07\t{\"cmd\":\"echo hi\nrm -rf /\"}";
        assert_eq!(
            super::sanitize_tty_single_line(spoof),
            "Bash    {\"cmd\":\"echo hi rm -rf /\"}"
        );
    }
}
