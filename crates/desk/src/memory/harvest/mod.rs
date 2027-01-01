//! Each engine's harvester: one record line, already parsed, as the
//! [`Part`](super::record::Part)s of the conversation it holds. Thinking and
//! reasoning are never read: only what the engine said and did is kept.

mod claude;
mod codex;

pub use claude::claude_part;
pub(crate) use claude::claude_part_with;
pub(crate) use claude::claude_said;
pub use codex::{codex_part, CodexParts};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::record::{Asker, Part};

/// One record line as its conversation reads it.
#[derive(Debug, Default)]
pub(crate) struct Said {
    pub at: Option<DateTime<Utc>>,
    pub parts: Vec<Part>,
    /// Nothing in it says its prompt is anyone's but the person's.
    pub theirs: bool,
    /// Its prompt may be written once more, as a turn of its own.
    pub again: bool,
    /// A slash or shell command the person typed, or what it printed.
    pub command: bool,
}

pub(crate) fn time(v: &Value, pointer: &str) -> Option<DateTime<Utc>> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.to_utc())
}

/// Who wrote a prompt: a message on Desk's line carries its marker and says
/// who it is from (another session names its engine and hop; anything
/// else marked is Desk's), an engine's own wake-up prompt is no one's, and
/// the rest are the person's words.
pub fn asker_of(text: &str) -> Asker {
    if crate::line::is_delivery(text).is_some() {
        return match text.contains(" session, hop ") {
            true => Asker::Session,
            false => Asker::Desk,
        };
    }
    if crate::claude::ENGINE_PROMPTS
        .iter()
        .any(|p| text.trim_start().starts_with(p))
    {
        return Asker::Unknown;
    }
    Asker::Person
}

/// A call's input as one line: compact JSON, or the text itself.
fn one_line(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::record::tests::Plain;
    use crate::memory::record::{fold, Exchange};

    /// The ledger's fixtures, carried on with more of the same conversations.
    const CLAUDE: &str = concat!(
        include_str!("../../../fixtures/ledger/claude.jsonl"),
        include_str!("../../../fixtures/memory/claude-more.jsonl")
    );
    const CODEX: &str = concat!(
        include_str!("../../../fixtures/ledger/codex-rollout.jsonl"),
        include_str!("../../../fixtures/memory/codex-more.jsonl")
    );

    fn claude(lines: &[&str]) -> Vec<Part> {
        lines
            .iter()
            .flat_map(|l| crate::ledger::claude_read(l.as_bytes(), false, true).parts)
            .collect()
    }

    fn codex(lines: &[&str], state: &mut CodexParts) -> Vec<Part> {
        lines
            .iter()
            .flat_map(|l| crate::ledger::codex_read(l.as_bytes(), None, Some(state)).parts)
            .collect()
    }

    /// The closed exchanges of `lines` folded `at` a time, the open one
    /// carried between reads as its cursor keeps it.
    fn in_steps(
        lines: &[&str],
        at: usize,
        parts: &mut dyn FnMut(&[&str]) -> Vec<Part>,
    ) -> (Option<Exchange>, Vec<Exchange>) {
        let mut open: Option<Exchange> = None;
        let mut all = Vec::new();
        for chunk in lines.chunks(at.max(1)) {
            let kept =
                open.map(|x| serde_json::from_value(serde_json::to_value(x).unwrap()).unwrap());
            let (still, closed) = fold(kept, parts(chunk), &Plain);
            open = still;
            all.extend(closed);
        }
        (open, all)
    }

    #[test]
    fn a_claude_transcript_folds_into_its_exchanges() {
        let lines: Vec<&str> = CLAUDE.lines().collect();
        let (open, closed) = fold(None, claude(&lines), &Plain);
        let keys: Vec<&str> = closed.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(keys, ["u-01", "u-03", "u-07", "u-08", "u-09", "u-12"]);

        let race = &closed[0];
        assert_eq!(race.ask, "Fix the login race in acme-web");
        assert_eq!(race.answer, "The race is fixed and the tests pass.");
        assert_eq!(race.commands, ["cargo test"]);
        assert_eq!(race.steps[0].result, "test result: ok");
        assert_eq!(
            race.ended.unwrap().to_rfc3339(),
            "2026-10-31T09:00:44+00:00",
            "its turn ended where the reply stopped"
        );

        let cookie = &closed[1];
        assert_eq!(cookie.asker, Asker::Person);
        assert_eq!(
            cookie.files.iter().collect::<Vec<_>>(),
            ["/Users/allan/dev/acme-web/src/session.ts"]
        );
        assert_eq!(cookie.errors, ["Edit: Error: file changed on disk"]);
        assert!(cookie.steps[0].result.ends_with("base64,[binary, 1 KB]"));
        let all = serde_json::to_string(&closed).unwrap();
        assert!(!all.contains("Private reasoning"), "thinking is never kept");
        assert!(
            !all.contains("sub-agent's own words"),
            "a sub-agent's lines are its parent's step"
        );
        assert!(
            !all.contains("Caveat:"),
            "Claude Code's own messages are no one's"
        );
        assert!(
            !all.contains("No response requested"),
            "nor its synthetic replies"
        );

        assert_eq!(closed[2].asker, Asker::Session);
        assert!(closed[3].compaction && closed[3].answer.contains("cookie is HttpOnly"));
        let pr = &closed[4];
        assert_eq!(
            (pr.ask.as_str(), pr.answer.as_str()),
            ("Open the PR", "Opening it now.")
        );
        assert_eq!(
            pr.ended.unwrap().to_rfc3339(),
            "2026-10-31T09:11:30+00:00",
            "the person stopping it ends it, and isn't asked"
        );
        let banner = &closed[5];
        assert!(
            banner.ask.starts_with("<div"),
            "a prompt opening with a tag is still the person's"
        );
        assert_eq!(banner.asker, Asker::Person);
        assert_eq!(
            banner.steps[0].result, "step 1\u{FFFD}step 2",
            "a NUL can't be stored"
        );
        assert!(banner.ended.is_some(), "its token limit ended the turn");
        assert!(open.is_none());
    }

    #[test]
    fn a_claude_transcript_read_in_any_steps_folds_the_same() {
        let lines: Vec<&str> = CLAUDE.lines().collect();
        let whole = fold(None, claude(&lines), &Plain);
        for at in 1..lines.len() {
            assert_eq!(
                in_steps(&lines, at, &mut |l| claude(l)),
                whole,
                "{at} lines at a time"
            );
        }
    }

    /// Claude Code writes a message's thinking and its reply on lines of
    /// their own, both saying the turn ended: the turn ends with its reply,
    /// which is its answer.
    #[test]
    fn a_claude_turn_whose_thinking_has_a_line_of_its_own_ends_with_its_reply() {
        let lines = [
            r#"{"uuid":"u-1","type":"user","timestamp":"2026-12-08T07:50:00.000Z","message":{"role":"user","content":"Review acme/web#7."}}"#,
            r#"{"uuid":"a-1","type":"assistant","timestamp":"2026-12-08T07:56:33.000Z","message":{"id":"msg_9","model":"claude-opus-5-5","role":"assistant","stop_reason":"end_turn","content":[{"type":"thinking","thinking":"Weighing it up","signature":"c2ln"}]}}"#,
            r#"{"uuid":"a-2","type":"assistant","timestamp":"2026-12-08T07:56:45.000Z","message":{"id":"msg_9","model":"claude-opus-5-5","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"It needs changes.\n\nREVIEW: changes 1111111111111111111111111111111111111111"}]}}"#,
        ];
        let whole = fold(None, claude(&lines), &Plain);
        let (open, closed) = &whole;
        assert!(open.is_none());
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(
            closed[0].answer,
            "It needs changes.\n\nREVIEW: changes 1111111111111111111111111111111111111111"
        );
        assert_eq!(
            closed[0].ended.unwrap().to_rfc3339(),
            "2026-12-08T07:56:45+00:00"
        );
        for at in 1..lines.len() {
            assert_eq!(&in_steps(&lines, at, &mut |l| claude(l)), &whole, "{at}");
        }
    }

    /// A turn its token limit stopped while it was still thinking ends on
    /// that thinking: no reply follows.
    #[test]
    fn a_claude_turn_its_token_limit_stopped_mid_thought_ends_there() {
        let lines = [
            r#"{"uuid":"u-1","type":"user","timestamp":"2026-12-08T07:50:00.000Z","message":{"role":"user","content":"Review acme/web#7."}}"#,
            r#"{"uuid":"a-1","type":"assistant","timestamp":"2026-12-08T07:56:33.000Z","message":{"id":"msg_9","model":"claude-opus-5-5","role":"assistant","stop_reason":"max_tokens","content":[{"type":"thinking","thinking":"Weighing it up","signature":"c2ln"}]}}"#,
        ];
        let (open, closed) = fold(None, claude(&lines), &Plain);
        assert!(open.is_none());
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(
            closed[0].ended.unwrap().to_rfc3339(),
            "2026-12-08T07:56:33+00:00"
        );
    }

    /// A web search Codex ran is a step of its exchange, as Claude Code's are.
    #[test]
    fn a_codex_web_search_is_a_step() {
        let lines = [
            r#"{"timestamp":"2026-10-31T10:05:00.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
            r#"{"timestamp":"2026-10-31T10:05:00.300Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"What changed in v2?"}]}}"#,
            r#"{"timestamp":"2026-10-31T10:05:01.000Z","type":"response_item","payload":{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"atlas v2 changelog"}}}"#,
            r#"{"timestamp":"2026-10-31T10:05:02.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"It drops v1 tokens."}]}}"#,
            r#"{"timestamp":"2026-10-31T10:05:02.100Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}"#,
        ];
        let (_, closed) = fold(None, codex(&lines, &mut CodexParts::default()), &Plain);
        assert_eq!(
            closed[0]
                .steps
                .iter()
                .map(|s| (s.tool.as_str(), s.input.as_str()))
                .collect::<Vec<_>>(),
            [("web_search", "atlas v2 changelog")]
        );
    }

    #[test]
    fn a_codex_rollout_folds_into_its_exchanges() {
        let lines: Vec<&str> = CODEX.lines().collect();
        let mut state = CodexParts::default();
        let (open, closed) = fold(None, codex(&lines, &mut state), &Plain);
        let keys: Vec<&str> = closed.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            ["turn-2:2", "turn-2:8:compacted"],
            "Codex's own context isn't asked"
        );
        let tests = &closed[0];
        assert_eq!(tests.ask, "Run the atlas tests and fix what fails");
        assert_eq!(tests.answer, "Fixed the login test; all pass.");
        assert_eq!(tests.commands, ["cargo test -p atlas"]);
        assert_eq!(tests.errors, ["shell: test auth::login ... FAILED"]);
        assert_eq!(tests.files.iter().collect::<Vec<_>>(), ["src/auth.rs"]);
        assert_eq!(
            tests
                .steps
                .iter()
                .map(|s| (s.tool.as_str(), s.failed))
                .collect::<Vec<_>>(),
            [("shell", true), ("apply_patch", false)]
        );
        assert!(!serde_json::to_string(&closed)
            .unwrap()
            .contains("encrypted"));
        assert!(closed[1].compaction);
        let open = open.unwrap();
        assert_eq!(
            (open.key.as_str(), open.commands.as_slice()),
            ("turn-3:2", &["git log -1".to_string()][..])
        );
        assert_eq!(
            state,
            CodexParts {
                turn: Some("turn-3".into()),
                item: 3
            }
        );

        let whole = (Some(open), closed);
        for at in 1..lines.len() {
            let mut state = CodexParts::default();
            assert_eq!(
                in_steps(&lines, at, &mut |l| codex(l, &mut state)),
                whole,
                "{at} lines at a time"
            );
        }
    }

    #[test]
    fn one_read_serves_the_ledger_and_the_harvest_alike() {
        let lines: Vec<&str> = CLAUDE.lines().collect();
        for l in &lines {
            let both = crate::ledger::claude_read(l.as_bytes(), true, true);
            assert_eq!(both.spend, crate::ledger::claude_line(l.as_bytes()));
            assert_eq!(
                both.parts,
                crate::ledger::claude_read(l.as_bytes(), false, true).parts
            );
        }
        let (mut spent, mut seen) = (crate::ledger::CodexState::default(), CodexParts::default());
        let mut alone = crate::ledger::CodexState::default();
        for l in CODEX.lines() {
            let both = crate::ledger::codex_read(l.as_bytes(), Some(&mut spent), Some(&mut seen));
            assert_eq!(
                both.spend,
                crate::ledger::codex_line(l.as_bytes(), &mut alone)
            );
        }
        assert_eq!(spent, alone);
    }

    #[test]
    fn a_prompts_marker_says_who_asked() {
        assert_eq!(asker_of("Fix the login race"), Asker::Person);
        assert_eq!(
            asker_of("[Desk m:7f3a09bc] atlas-web (a Codex session, hop 1) tells you: done"),
            Asker::Session
        );
        assert_eq!(
            asker_of("The desk plugin sent a message: [Desk m:7f3a09bc] Desk, the person's overseer on Desk asks you: why?"),
            Asker::Desk
        );
        assert_eq!(
            asker_of("<task-notification>\n<task-id>b</task-id>"),
            Asker::Unknown
        );
    }
}
