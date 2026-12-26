//! Post-turn commitment enforcement (P1), and the follow-through check that
//! sends a turn back when its answer leaves what was asked undone.
//!
//! A turn can end on "I'll post the report at 5pm" with nothing scheduled to
//! make that happen — the promise silently dies with the turn. These pure
//! helpers back the delivery-site check: a deterministic short-circuit (a
//! successful scheduling-class call this turn is real machinery), then one
//! cheap classifier call over the answer tail, and a visible caveat when an
//! unconditional commitment has no backing.

use serde::Deserialize;
use workforce_agent::carry_on::Blocked;
use workforce_agent::follow_through::Judged;
use workforce_agent::runner::ToolInvocation;
use workforce_common::text::truncate_with_ellipsis;

use crate::turn_extraction::strip_code_fence;

/// Tools whose successful invocation constitutes real machinery behind a
/// future commitment. Exact names plus the heartbeat.* family.
pub(crate) const BACKING_TOOLS: &[&str] = &["scheduler", "reminder", "jobs", "watch", "monitor"];

/// True when any scheduling-class tool call succeeded this turn — the
/// deterministic short-circuit that skips the classifier entirely.
pub fn has_backing_call(invocations: &[ToolInvocation]) -> bool {
    invocations.iter().any(|inv| {
        inv.success
            && (BACKING_TOOLS.contains(&inv.tool_name.as_str())
                || inv.tool_name.starts_with("heartbeat."))
    })
}

/// Chars of answer tail given to the classifier (commitments cluster at the end).
pub const CLASSIFIER_TAIL_CHARS: usize = 6_000;
/// Cap on the echoed commitment text in the caveat.
const COMMITMENT_MAX_CHARS: usize = 200;

/// The char-safe last [`CLASSIFIER_TAIL_CHARS`] characters of the answer.
pub fn answer_tail(answer: &str) -> &str {
    tail_chars(answer, CLASSIFIER_TAIL_CHARS)
}

pub const COMMITMENT_SYSTEM: &str = "You check an assistant's final message for an \
    UNCONDITIONAL commitment by the assistant to take a specific future action itself \
    (e.g. \"I'll post the report at 5pm\", \"I will follow up tomorrow\"). NOT commitments: \
    conditional offers (\"I can do X if you'd like\"), requests that the USER act, \
    descriptions of already-completed work, scheduled jobs the message says were just \
    created, or hypotheticals. Reply with ONLY JSON: \
    {\"commitment\": \"<the quoted commitment, short>\"} if one exists, else \
    {\"commitment\": null}. No prose, no fences.";

#[derive(Deserialize)]
struct RawCommitment {
    commitment: Option<String>,
}

/// Parse the classifier's reply into the (bounded) commitment text. `None` on
/// any parse failure, a `null`, or an empty string — every failure mode reads
/// as "no commitment", never a spurious caveat.
pub fn parse_commitment(text: &str) -> Option<String> {
    let cleaned = strip_code_fence(text.trim());
    let raw: RawCommitment = serde_json::from_str(cleaned).ok()?;
    let commitment = raw.commitment?;
    let trimmed = commitment.trim();
    (!trimmed.is_empty()).then(|| truncate_with_ellipsis(trimmed, COMMITMENT_MAX_CHARS))
}

/// The visible caveat appended when a commitment has no backing machinery.
pub fn caveat_block(commitment: &str) -> String {
    format!(
        "⚠ *Unbacked commitment:* I said I'd {commitment} but nothing is scheduled to \
         make that happen. Say 'do it now' or ask me to schedule it — otherwise it \
         likely won't happen."
    )
}

/// Chars of the person's latest messages given to the follow-through check,
/// the latest last, and of any one of them.
const REQUEST_TAIL_CHARS: usize = 4_000;
const MESSAGE_TAIL_CHARS: usize = 1_500;
/// Cap on each part of the check's verdict echoed back to the agent.
const LEFT_UNDONE_MAX_CHARS: usize = 300;

/// The follow-through check, asked of a person's request whose turn made
/// tool calls, as it would answer.
pub const LEFT_UNDONE_SYSTEM: &str = "You check whether an assistant's final message to a \
    person finishes their REQUEST. You get the REQUEST, any work its tools report as STAGED \
    (made but not yet live) and the end of its FINAL MESSAGE. It is DONE when it does what was \
    asked, or stops where the request said to: only a draft, a prototype, research, a plan or \
    an answer was asked for; the person asked to stop, pause or review first; or it asks the \
    person a question the request leaves open. It is UNDONE when it reports part of the work \
    as not yet done (built but not installed, saved but not scheduled, a step skipped, \
    \"next I will...\") and nothing in the way is something only the person can clear. It is \
    BLOCKED when it stops at a hard blocker only the person can clear: a credential or access \
    they must give, a decision only they can make, a budget or spend limit, an external \
    outage that outlasted retries, or a tool that does not exist. Reply with ONLY JSON, one \
    of: {\"done\": true}; {\"left_undone\": \"<what is left, short>\"}; \
    {\"blocked\": \"<what stops it, short>\", \"need\": \"<what the person gives, short>\"}. \
    No prose, no fences.";

/// What the follow-through check is shown: the person's latest messages,
/// the work the turn left staged, and the answer's tail.
pub fn left_undone_prompt(request: &[String], answer: &str, staged: &[String]) -> String {
    let request = request
        .iter()
        .map(|text| tail_chars(text, MESSAGE_TAIL_CHARS))
        .collect::<Vec<_>>()
        .join("\n---\n");
    let staged = match staged {
        [] => "(none reported)".to_string(),
        staged => format!("- {}", staged.join("\n- ")),
    };
    format!(
        "REQUEST:\n{}\n\nSTAGED:\n{staged}\n\nFINAL MESSAGE:\n{}",
        tail_chars(&request, REQUEST_TAIL_CHARS),
        answer_tail(answer)
    )
}

#[derive(Deserialize)]
struct RawJudged {
    #[serde(default)]
    left_undone: Option<String>,
    #[serde(default)]
    blocked: Option<String>,
    #[serde(default)]
    need: Option<String>,
}

/// Parse the check's reply. A blocker the person must clear outranks work
/// left; every failure reads as done, so a confused check never holds a
/// turn back.
pub fn parse_judged(text: &str) -> Option<Judged> {
    let raw: RawJudged = serde_json::from_str(strip_code_fence(text.trim())).ok()?;
    let said = |part: Option<String>| {
        part.map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .map(|text| truncate_with_ellipsis(&text, LEFT_UNDONE_MAX_CHARS))
    };
    Some(match (said(raw.blocked), said(raw.left_undone)) {
        (Some(what), _) => Judged::Blocked(Blocked::new(
            what,
            said(raw.need).unwrap_or_else(|| "what it takes to clear it".to_string()),
        )),
        (None, Some(left)) => Judged::Undone(left),
        (None, None) => Judged::Done,
    })
}

/// The char-safe last `most` characters of `text`.
fn tail_chars(text: &str, most: usize) -> &str {
    let skip = text.chars().count().saturating_sub(most);
    text.char_indices()
        .nth(skip)
        .map_or(text, |(idx, _)| &text[idx..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(tool: &str, success: bool) -> ToolInvocation {
        ToolInvocation {
            tool_name: tool.to_string(),
            input: serde_json::Value::Null,
            output: serde_json::Value::Null,
            success,
            policy_decision: "allow".to_string(),
            duration_ms: 1,
            denial_reason: None,
            error: (!success).then(|| "boom".to_string()),
        }
    }

    #[test]
    fn backing_call_requires_success_on_a_scheduling_class_tool() {
        assert!(has_backing_call(&[invocation("scheduler", true)]));
        assert!(has_backing_call(&[invocation("reminder", true)]));
        assert!(has_backing_call(&[invocation("jobs", true)]));
        assert!(has_backing_call(&[invocation("watch", true)]));
        assert!(has_backing_call(&[invocation("monitor", true)]));
        assert!(has_backing_call(&[invocation("heartbeat.create", true)]));
        assert!(has_backing_call(&[invocation("heartbeat.update", true)]));

        assert!(
            !has_backing_call(&[invocation("scheduler", false)]),
            "a FAILED scheduler call is not backing"
        );
        assert!(!has_backing_call(&[invocation("jira.search", true)]));
        assert!(
            !has_backing_call(&[invocation("heartbeat", true)]),
            "bare `heartbeat` is not in the family"
        );
        assert!(!has_backing_call(&[]));
        assert!(has_backing_call(&[
            invocation("jira.search", true),
            invocation("scheduler", false),
            invocation("scheduler", true),
        ]));
    }

    #[test]
    fn answer_tail_is_char_safe_and_keeps_the_end() {
        let short = "short answer";
        assert_eq!(answer_tail(short), short);

        let long = format!("{}é-tail-marker", "α".repeat(CLASSIFIER_TAIL_CHARS));
        let tail = answer_tail(&long);
        assert_eq!(tail.chars().count(), CLASSIFIER_TAIL_CHARS);
        assert!(tail.ends_with("é-tail-marker"));
        assert!(tail.starts_with('α'), "cut lands on a char boundary");
    }

    #[test]
    fn parse_commitment_reads_json_and_tolerates_fences() {
        assert_eq!(
            parse_commitment("{\"commitment\": \"post the report at 5pm\"}").as_deref(),
            Some("post the report at 5pm")
        );
        assert_eq!(
            parse_commitment("```json\n{\"commitment\": \"follow up tomorrow\"}\n```").as_deref(),
            Some("follow up tomorrow")
        );
    }

    #[test]
    fn parse_commitment_null_empty_or_garbage_is_none() {
        assert_eq!(parse_commitment("{\"commitment\": null}"), None);
        assert_eq!(parse_commitment("{\"commitment\": \"\"}"), None);
        assert_eq!(parse_commitment("{\"commitment\": \"   \"}"), None);
        assert_eq!(parse_commitment("{}"), None);
        assert_eq!(parse_commitment("no commitment found"), None);
        assert_eq!(parse_commitment(""), None);
    }

    #[test]
    fn parse_commitment_truncates_a_rambling_echo() {
        let long = format!("{{\"commitment\": \"{}\"}}", "x".repeat(500));
        let parsed = parse_commitment(&long).unwrap();
        assert!(parsed.ends_with('…'));
        assert!(parsed.len() <= COMMITMENT_MAX_CHARS + '…'.len_utf8());
    }

    #[test]
    fn the_follow_through_check_sees_the_request_tail_the_staged_work_and_the_answer() {
        let request = [
            "build it and schedule it twice daily".to_string(),
            format!("{}go ahead", "x".repeat(5_000)),
        ];
        let prompt = left_undone_prompt(
            &request,
            "The prototype is built; the watch isn't live yet.",
            &[
                "skill:cve-watch: built, not installed".to_string(),
                "workflow:cve-scan: saved with no trigger".to_string(),
            ],
        );
        assert!(prompt.starts_with("REQUEST:\nbuild it and schedule it twice daily\n---\n"));
        assert!(prompt.contains("go ahead"));
        assert!(!prompt.contains(&"x".repeat(MESSAGE_TAIL_CHARS)));
        assert!(prompt.contains(
            "STAGED:\n- skill:cve-watch: built, not installed\n- workflow:cve-scan: saved with no trigger\n"
        ));
        assert!(prompt.ends_with("the watch isn't live yet."));
    }

    #[test]
    fn a_turn_that_staged_nothing_is_shown_so() {
        let prompt = left_undone_prompt(&["look it up".to_string()], "found it", &[]);
        assert!(prompt.contains("STAGED:\n(none reported)\n"));
    }

    #[test]
    fn parse_judged_reads_each_verdict_and_reads_anything_else_as_done() {
        assert_eq!(
            parse_judged("{\"left_undone\": \"install and schedule the scan\"}"),
            Some(Judged::Undone("install and schedule the scan".into()))
        );
        assert_eq!(
            parse_judged("```json\n{\"left_undone\": \"save the workflow\"}\n```"),
            Some(Judged::Undone("save the workflow".into()))
        );
        assert_eq!(
            parse_judged("{\"blocked\": \"no GitHub token\", \"need\": \"a repo token\"}"),
            Some(Judged::Blocked(Blocked::new(
                "no GitHub token",
                "a repo token"
            )))
        );
        assert_eq!(
            parse_judged("{\"blocked\": \"no token\", \"left_undone\": \"publish\"}"),
            Some(Judged::Blocked(Blocked::new(
                "no token",
                "what it takes to clear it"
            )))
        );
        assert_eq!(parse_judged("{\"done\": true}"), Some(Judged::Done));
        assert_eq!(parse_judged("{\"left_undone\": null}"), Some(Judged::Done));
        assert_eq!(
            parse_judged("{\"left_undone\": \"  \"}"),
            Some(Judged::Done)
        );
        assert_eq!(parse_judged("it is done"), None);
        let long = format!("{{\"left_undone\": \"{}\"}}", "y".repeat(900));
        let Some(Judged::Undone(left)) = parse_judged(&long) else {
            panic!("a long verdict is still read");
        };
        assert!(left.ends_with('…'));
    }

    #[test]
    fn caveat_block_format_is_stable() {
        assert_eq!(
            caveat_block("post the report at 5pm"),
            "⚠ *Unbacked commitment:* I said I'd post the report at 5pm but nothing is \
             scheduled to make that happen. Say 'do it now' or ask me to schedule it — \
             otherwise it likely won't happen."
        );
    }
}
