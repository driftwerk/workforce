//! What a coding round that failed tells the agent: which engine it was,
//! why in plain words (not installed, not signed in, at its limit, or how
//! it exited and what it said went wrong, secrets hidden), and what fixes it.

use eyre::Result;

use workforce_common::settings::FallbackTrigger;
use workforce_orchestrator::workflow::instance::EngineAttempt;

use super::CliRoundResult;
use crate::hub_core::logins::limits::{
    codex_limit_reached, is_rate_limited, is_usage_capped, looks_like_auth_failure,
};

/// An engine as a person knows it: its name, the CLI it runs, how that is
/// installed, and how it is signed in.
struct Named {
    name: &'static str,
    cli: &'static str,
    install: &'static str,
    sign_in: &'static str,
}

fn named(label: &str) -> Named {
    const CLAUDE: Named = Named {
        name: "Claude Code",
        cli: "claude",
        install: "npm install -g @anthropic-ai/claude-code",
        sign_in:
            "run `claude` in a terminal and sign in, or connect a Claude plan in Desk's Accounts",
    };
    match label {
        super::codex::LABEL => Named {
            name: "Codex",
            cli: "codex",
            install: "npm install -g @openai/codex",
            sign_in:
                "run `codex login` in a terminal, or sign in to a ChatGPT plan in Desk's Accounts",
        },
        super::codex::API_LABEL => Named {
            name: "Codex (on an OpenAI API key)",
            cli: "codex",
            install: "npm install -g @openai/codex",
            sign_in: "set a valid OpenAI API key in the vault (`openai/api_key`)",
        },
        super::bedrock::LABEL => Named {
            name: "Claude Code (on Bedrock)",
            sign_in: "check the role in `[coding_session.bedrock]` can call Bedrock",
            ..CLAUDE
        },
        _ => CLAUDE,
    }
}

/// The most lines a failure quotes of what a CLI said.
const QUOTED_LINES: usize = 5;
/// The most lines a round keeps of a failed CLI's stderr.
pub(crate) const KEPT_LINES: usize = 12;
const LINE_CHARS: usize = 300;

/// A line's own words, its terminal colours removed.
fn plain(line: &str) -> std::borrow::Cow<'_, str> {
    static ANSI: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    ANSI.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ansi regex"))
        .replace_all(line, "")
}

/// The log level a line opens with, if it opens with one: in capitals, as
/// a logger prints it, or as logfmt's `level=`.
fn level(line: &str) -> Option<&'static str> {
    line.split_whitespace().take(3).find_map(|token| {
        let token = token.trim_matches(|c: char| c == '[' || c == ']' || c == ':');
        let named = |l: &&str| match token.strip_prefix("level=") {
            Some(value) => value.eq_ignore_ascii_case(l),
            None => token == *l,
        };
        ["ERROR", "WARN", "WARNING", "INFO", "DEBUG", "TRACE"]
            .into_iter()
            .find(named)
    })
}

/// Whether a line is a CLI's routine chatter rather than anything gone wrong.
fn noise(line: &str) -> bool {
    matches!(level(line), Some("INFO" | "DEBUG" | "TRACE")) && !error_line(line)
}

/// Whether a line says what went wrong.
fn error_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    level(line) == Some("ERROR")
        || lower.starts_with("error")
        || lower.starts_with("fatal")
        || lower.contains("panicked at")
}

fn clip(line: &str) -> String {
    match line.char_indices().nth(LINE_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

/// What a CLI's output says went wrong, in at most `most` lines: its error
/// lines first in mind, then its last lines, in the order it wrote them, its
/// routine INFO, DEBUG and TRACE lines left out and its secrets hidden
/// (before any cut, so no cut leaves part of one a pattern no longer finds).
pub(crate) fn said(output: &str, most: usize) -> String {
    let redacted = crate::redact::hide_secrets(output);
    let lines: Vec<String> = redacted
        .lines()
        .map(|l| plain(l).trim_end().to_string())
        .filter(|l| !l.trim().is_empty() && !noise(l))
        .collect();
    let errors = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| error_line(l))
        .map(|(at, _)| at)
        .rev()
        .take(most.div_ceil(2));
    let errors: Vec<usize> = errors.collect();
    let last = (0..lines.len())
        .rev()
        .filter(|at| !errors.contains(at))
        .take(most.saturating_sub(errors.len()));
    let mut kept: Vec<usize> = errors.iter().copied().chain(last).collect();
    kept.sort_unstable();
    kept.into_iter()
        .map(|at| clip(&lines[at]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line a failed round's output names its error in, if one does.
pub(crate) fn error_of(output: &str) -> Option<String> {
    said(output, QUOTED_LINES)
        .lines()
        .rfind(|l| error_line(l))
        .map(str::to_string)
}

/// Whether the CLI says it has no sign-in, or that its sign-in was refused.
fn signed_out(text: &str) -> bool {
    let lower = text.to_lowercase();
    looks_like_auth_failure(text)
        || lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("please run /login")
        || lower.contains("codex login")
        || lower.contains("no auth")
}

/// Whether the CLI could not be found or run at all.
fn missing(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("failed to spawn")
        && (lower.contains("no such file")
            || lower.contains("not found")
            || lower.contains("os error 2"))
}

fn limited(text: &str) -> bool {
    is_rate_limited(text) || is_usage_capped(text) || codex_limit_reached(text)
}

/// The refusal a failed round's own account of itself names, if it names
/// one: a spent limit, or a sign-in that is missing or refused.
pub(super) fn refusal_in(text: &str) -> Option<FallbackTrigger> {
    match (limited(text), signed_out(text)) {
        (true, _) => Some(FallbackTrigger::RateLimited),
        (false, true) => Some(FallbackTrigger::NoToken),
        (false, false) => None,
    }
}

fn not_installed(e: &Named) -> String {
    format!(
        "{} isn't installed on this computer: `{}` wasn't found. Install it with `{}`, then try again.",
        e.name, e.cli, e.install
    )
}

fn not_signed_in(e: &Named) -> String {
    format!(
        "{} isn't signed in, or its sign-in has expired. To fix it, {}.",
        e.name, e.sign_in
    )
}

fn at_limit(e: &Named) -> String {
    format!(
        "{} is at its plan's usage or rate limit. Try again once it resets; it doesn't fall back to a paid API.",
        e.name
    )
}

/// The engine `label` names, as a person knows it.
fn engine_name(label: &str) -> &'static str {
    named(label).name
}

/// Why each engine in `handed` was left; `None` when none was.
fn left(handed: &[EngineAttempt]) -> Option<String> {
    handed
        .iter()
        .map(|a| match a.error.as_deref().filter(|e| !e.is_empty()) {
            Some(error) => format!("{} couldn't start ({error})", engine_name(&a.engine)),
            None => format!("{} couldn't start", engine_name(&a.engine)),
        })
        .reduce(|all, one| format!("{all}, and {one}"))
}

/// The one line saying the round ran on `served` because each engine in
/// `handed` couldn't start it; `None` when nothing was handed over.
pub fn handed_over_line(handed: &[EngineAttempt], served: &str) -> Option<String> {
    left(handed).map(|why| format!("{why}, so this ran on {} instead.", engine_name(served)))
}

/// What a failed round on the engine `label` names says, for the agent to
/// relay, never a secret: led by what each engine the round was handed over
/// from said, then how this one failed and what fixes it.
pub fn round_failure(label: &str, result: &Result<CliRoundResult>) -> String {
    let handed = match result {
        Ok(r) => r.handed_over.clone(),
        Err(e) => super::handed_over(e),
    };
    let e = named(label);
    let failed = failed_on(&e, result);
    match left(&handed) {
        Some(why) => format!("{why}, so it was tried on {} instead.\n\n{failed}", e.name),
        None => failed,
    }
}

fn failed_on(e: &Named, result: &Result<CliRoundResult>) -> String {
    match result {
        Err(error) => {
            let text = format!("{error:#}");
            if missing(&text) {
                not_installed(e)
            } else if limited(&text) {
                at_limit(e)
            } else if signed_out(&text) {
                not_signed_in(e)
            } else {
                format!(
                    "{} couldn't run: {}. Check that `{} --version` works in a terminal on this computer.",
                    e.name,
                    said(&text, QUOTED_LINES),
                    e.cli
                )
            }
        }
        Ok(r) => {
            if limited(&format!("{}\n{}\n{}", r.notice, r.text, r.stderr_tail)) {
                return at_limit(e);
            }
            if signed_out(&r.notice) || signed_out(&r.stderr_tail) || signed_out(&r.text) {
                return not_signed_in(e);
            }
            let how = r
                .crash_kind
                .as_ref()
                .map(|k| k.label())
                .unwrap_or_else(|| format!("exit {}", r.exit_code));
            let what = match r.acted {
                false => "failed to start",
                true => "stopped with an error",
            };
            let quoted = match quoted(r) {
                q if q.is_empty() => String::from(" "),
                q => format!(" What it said:\n\n{q}\n\n"),
            };
            format!(
                "{} {what} ({how}).{quoted}Check that `{} --version` works in a terminal on this computer and that it's signed in ({}). It doesn't fall back to a paid API.",
                e.name, e.cli, e.sign_in
            )
        }
    }
}

/// What a failed round said of why: the error it reported, then what its
/// stderr says, else the last of its own words.
fn quoted(r: &CliRoundResult) -> String {
    let notice = said(&r.notice, 2);
    let stderr = said(&r.stderr_tail, QUOTED_LINES - notice.lines().count());
    let stderr: Vec<&str> = stderr
        .lines()
        .filter(|l| !notice.lines().any(|n| n == *l))
        .collect();
    let both: Vec<&str> = notice.lines().chain(stderr).collect();
    match both.is_empty() {
        true => said(&r.text, QUOTED_LINES),
        false => both.join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(code: i32, stderr: &str) -> Result<CliRoundResult> {
        Ok(CliRoundResult {
            exit_code: code,
            stderr_tail: stderr.to_string(),
            completion: crate::claude_code::Completion::Failed,
            ..CliRoundResult::default()
        })
    }

    #[test]
    fn a_missing_cli_is_named_with_how_to_install_it() {
        let gone = Err(eyre::eyre!(
            "Failed to spawn codex CLI (is it installed in the image?): No such file or directory (os error 2)"
        ));
        let text = round_failure(super::super::codex::LABEL, &gone);
        assert_eq!(
            text,
            "Codex isn't installed on this computer: `codex` wasn't found. Install it with `npm install -g @openai/codex`, then try again."
        );
        let text = round_failure(super::super::claude_code::LABEL, &Err(eyre::eyre!(
            "Failed to spawn claude CLI (is it installed in the image?): No such file or directory (os error 2)"
        )));
        assert!(text.starts_with("Claude Code isn't installed"), "{text}");
        assert!(text.contains("@anthropic-ai/claude-code"), "{text}");
    }

    #[test]
    fn a_cli_that_isnt_signed_in_says_how_to_sign_in() {
        let text = round_failure(
            super::super::codex::LABEL,
            &exited(1, "Error: Not logged in. Please run `codex login`."),
        );
        assert!(text.starts_with("Codex isn't signed in"), "{text}");
        assert!(
            text.contains("codex login") && !text.contains("Claude"),
            "{text}"
        );
        let text = round_failure(
            super::super::claude_code::LABEL,
            &exited(1, "Invalid API key · Please run /login"),
        );
        assert!(text.starts_with("Claude Code isn't signed in"), "{text}");
    }

    #[test]
    fn a_limit_is_said_as_one() {
        let text = round_failure(
            super::super::codex::LABEL,
            &exited(1, "ERROR: You've hit your usage limit. Try again later."),
        );
        assert!(
            text.starts_with("Codex is at its plan's usage or rate limit"),
            "{text}"
        );
    }

    #[test]
    fn a_crash_says_its_exit_and_last_lines_with_secrets_hidden() {
        let key = format!("sk-ant-api03-{}", "A1b2C3d4E5".repeat(9));
        let stderr = format!(
            "loading config\nline 2\nline 3\nline 4\nusing key {key}\nfatal: could not read the workspace"
        );
        let text = round_failure(super::super::claude_code::LABEL, &exited(1, &stderr));
        assert!(
            text.starts_with("Claude Code failed to start (exit 1). What it said:"),
            "{text}"
        );
        assert!(
            text.contains("fatal: could not read the workspace"),
            "{text}"
        );
        assert!(
            !text.contains("loading config"),
            "only its last lines: {text}"
        );
        assert!(
            !text.contains(&key) && !text.contains("A1b2C3d4E5"),
            "{text}"
        );
        assert!(text.contains("REDACTED"), "{text}");
        assert!(text.contains("`claude --version`"), "{text}");
        // A round that did something stopped, rather than failed to start.
        let ran = Ok(CliRoundResult {
            acted: true,
            ..exited(2, "boom").unwrap()
        });
        let text = round_failure(super::super::codex::LABEL, &ran);
        assert!(
            text.starts_with("Codex stopped with an error (exit 2)."),
            "{text}"
        );
    }

    /// What codex-cli wrote on the hub before it exited 1 on 7 Dec: routine
    /// INFO lines around the one that says what went wrong.
    fn codex_stderr(error: &str) -> String {
        [
            "2026-12-07T19:10:01.101Z  INFO codex_core::custom_ca: using the system's certificates",
            "\x1b[2m2026-12-07T19:10:01.180Z\x1b[0m \x1b[32m INFO\x1b[0m codex_state: state db backfill done",
            "2026-12-07T19:10:01.402Z  WARN codex_core::models: Model metadata for `gpt-6.1-sol` not found. Defaulting to fallback metadata",
            error,
            "2026-12-07T19:10:02.020Z  INFO codex_core::session_loop: shutting down",
            "2026-12-07T19:10:02.021Z DEBUG codex_core::session_loop: bye",
        ]
        .join("\n")
    }

    #[test]
    fn what_a_cli_said_leaves_its_routine_lines_out_and_keeps_its_error() {
        let key = format!("sk-proj-{}", "A1b2C3d4E5".repeat(6));
        let stderr = codex_stderr(&format!(
            "2026-12-07T19:10:01.950Z ERROR codex_exec: unexpected status 400 Bad Request (key {key})"
        ));
        let said = said(&stderr, KEPT_LINES);
        assert!(
            said.contains("ERROR codex_exec: unexpected status 400 Bad Request"),
            "{said}"
        );
        assert!(
            said.contains("Model metadata for `gpt-6.1-sol` not found"),
            "{said}"
        );
        for noise in ["custom_ca", "state db backfill", "session_loop", "\x1b["] {
            assert!(!said.contains(noise), "{noise} is left out: {said}");
        }
        assert!(!said.contains(&key) && said.contains("REDACTED"), "{said}");
        assert_eq!(
            error_of(&stderr).as_deref(),
            Some(said.lines().last().unwrap()),
            "the error line is the one named"
        );
    }

    #[test]
    fn an_error_line_outlasts_the_lines_written_after_it() {
        let stderr = std::iter::once("Error: thread 'main' panicked at the config".to_string())
            .chain((0..40).map(|n| format!("WARN still going {n}")))
            .collect::<Vec<_>>()
            .join("\n");
        let said = said(&stderr, 4);
        assert_eq!(
            said,
            "Error: thread 'main' panicked at the config\nWARN still going 37\nWARN still going 38\nWARN still going 39"
        );
        assert_eq!(super::said("INFO only chatter\n\n", 4), "");
        assert_eq!(
            super::said("fatal: trace file missing\nError: info not found", 4),
            "fatal: trace file missing\nError: info not found",
            "a line that says what went wrong is never chatter"
        );
    }

    #[test]
    fn a_failure_quotes_the_error_the_cli_reported_before_its_stderr() {
        let stderr = codex_stderr("2026-12-07T19:10:01.950Z ERROR codex_exec: exiting");
        let failed = Ok(CliRoundResult {
            notice: "The model `gpt-6.1-sol` does not exist or you do not have access to it."
                .into(),
            ..exited(1, &said(&stderr, KEPT_LINES)).unwrap()
        });
        let text = round_failure(super::super::codex::LABEL, &failed);
        let quoted = text
            .split_once("What it said:\n\n")
            .map(|(_, rest)| rest)
            .unwrap_or_default();
        assert!(
            quoted.starts_with("The model `gpt-6.1-sol` does not exist"),
            "{text}"
        );
        assert!(quoted.contains("ERROR codex_exec: exiting"), "{text}");
        assert!(!text.contains("session_loop"), "{text}");
    }

    #[test]
    fn a_round_handed_over_says_so_in_one_line_and_a_failed_one_names_both() {
        let codex = EngineAttempt {
            engine: super::super::codex::LABEL.into(),
            error: Some("unexpected status 400".into()),
            ..Default::default()
        };
        assert_eq!(
            handed_over_line(
                std::slice::from_ref(&codex),
                super::super::claude_code::LABEL
            )
            .as_deref(),
            Some(
                "Codex couldn't start (unexpected status 400), so this ran on Claude Code instead."
            )
        );
        assert_eq!(
            handed_over_line(&[], super::super::claude_code::LABEL),
            None
        );
        let both = Ok(CliRoundResult {
            handed_over: vec![codex],
            ..exited(1, "fatal: not a git repository").unwrap()
        });
        let text = round_failure(super::super::claude_code::LABEL, &both);
        assert!(
            text.starts_with(
                "Codex couldn't start (unexpected status 400), so it was tried on Claude Code instead.\n\nClaude Code failed to start (exit 1)."
            ),
            "{text}"
        );
    }
}
