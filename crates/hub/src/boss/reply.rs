//! A turn's reply to the person (DW-1231): a turn that heard their own
//! words answers them with the words it ends on, delivered to them as its
//! message where they wrote, as `crew.tell_person` delivers one. Its words
//! between its calls, and the closing words of a turn that heard none of
//! theirs, reach no one. A turn that already answered them with a tell or a
//! reaction delivers no more, unless its closing words hold a block (a
//! diagram, a table, code, an image) of a kind none of its tells carried.

use std::collections::BTreeSet;

use serde_json::Value;
use workforce_agent::runner::{RunResult, ToolInvocation};

use super::closing::BossTurn;
use super::store::{BossStore, Conversation};
use super::work::{asks, handle};
use crate::desk_crew::conversing::Telling;
use crate::desk_crew::CrewHub;

const TELL: &str = "crew.tell_person";
const REACT: &str = "crew.react";
const FENCES: [char; 2] = ['`', '~'];

/// What the turn that left `result` replies to the person with: its closing
/// words whole, when it heard their words, ran to its end, handed none of
/// them to a helper, which answers them itself, and its tells and
/// reactions left them unanswered or without a block those words hold.
pub(crate) fn reply(turn: &BossTurn, result: &RunResult) -> Option<String> {
    let closing = result.agent_response().trim().to_string();
    let heard = !turn.heard(result).is_empty();
    let handed = result.tool_invocations.iter().any(hands_over);
    (heard && !handed && !result.hit_round_cap && !closing.is_empty())
        .then(|| {
            let said: Vec<Said> = result
                .tool_invocations
                .iter()
                .filter_map(Said::of)
                .collect();
            let told_kinds: BTreeSet<String> = said.iter().flat_map(|s| blocks(&s.text)).collect();
            let unsaid_block = blocks(&closing).iter().any(|k| !told_kinds.contains(k));
            let answered = said.iter().any(|s| s.answers(&closing));
            let repeats = said
                .iter()
                .any(|s| squeezed(&s.text).contains(&squeezed(&closing)));
            (!repeats && (!answered || unsaid_block)).then_some(closing)
        })
        .flatten()
}

/// Delivers the reply of `turn` of `c`, which left `result`, to the person
/// where their words it answers were said ([`reply`]), as its boss tells
/// them: kept as its reply on their asks, closing those it finished.
pub(crate) async fn deliver(
    crew: &CrewHub,
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) {
    let Some(text) = reply(turn, result) else {
        return;
    };
    let place = turn.thread();
    let told = async {
        let (_, o) = crew
            .overseer_named(&c.key.agent)
            .ok_or("its boss no longer oversees")?;
        let b = crew.conversing_bound(&c.key.agent, &o.scope)?;
        let c = store
            .conversation(c.id)
            .await
            .map_err(|e| format!("{e:#}"))?
            .ok_or("its conversation is gone")?;
        let finished = finished(store, &c, turn, result).await;
        let telling = Telling {
            text: &text,
            place: place.as_deref(),
            kind: None,
            done: !finished.is_empty(),
            asks: &finished,
        };
        crew.tell_person(&b, &c, telling).await
    };
    if let Err(why) = told.await {
        tracing::warn!(conversation = %c.id, turn = turn.id(), %why, "a boss turn's reply couldn't be delivered to the person");
    }
}

/// The handles of the asks of the person's words `turn` of `c`, which left
/// `result`, heard and finished with its reply ([`asks::closed_by_reply`]).
/// One that can't be read stays open, to come back as any open ask does.
async fn finished(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Vec<String> {
    let mut finished = Vec::new();
    for dedupe in turn.heard(result) {
        match store.item(asks::ask_id(c.id, &dedupe)).await {
            Ok(Some(ask)) if asks::closed_by_reply(c, &ask) => finished.push(handle(ask.id)),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether a boss's reply finished the person's ask couldn't be read");
            }
        }
    }
    finished
}

/// Whether `call` started a helper on the person's words.
fn hands_over(call: &ToolInvocation) -> bool {
    call.success
        && call.tool_name == super::helpers::NAME
        && call
            .input
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            == Some("start")
}

/// What a turn said to the person with one of its calls that reached them.
struct Said {
    text: String,
    /// Whether it may answer them: a reaction, or a tell that isn't a
    /// report of other work.
    answering: bool,
    /// Whether it says it finishes what they asked.
    finishes: bool,
}

impl Said {
    fn of(call: &ToolInvocation) -> Option<Self> {
        let field = |key: &str| call.input.get(key).and_then(Value::as_str);
        match call.tool_name.as_str() {
            _ if !call.success => None,
            REACT => Some(Self {
                text: String::new(),
                answering: true,
                finishes: true,
            }),
            TELL => {
                let kind = field("kind");
                Some(Self {
                    text: field("text").unwrap_or_default().to_string(),
                    answering: kind.is_none_or(|k| k == "finished"),
                    finishes: call.input.get("done").and_then(Value::as_bool) == Some(true)
                        || kind == Some("finished"),
                })
            }
            _ => None,
        }
    }

    /// Whether it already answered the person, so `closing`, the turn's
    /// closing words, adds nothing: it said it finished what they asked, or
    /// said at least as much as `closing` does.
    fn answers(&self, closing: &str) -> bool {
        self.answering
            && (self.finishes || self.text.trim().chars().count() >= closing.chars().count())
    }
}

/// `text` with every run of whitespace one space.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The kinds of block `text` holds: each fenced block by its language
/// (`fence:mermaid`, `fence:` for none), a table, an image.
fn blocks(text: &str) -> BTreeSet<String> {
    text.lines()
        .fold(
            (BTreeSet::new(), None::<char>),
            |(mut kinds, fence), line| {
                let line = line.trim();
                match fence {
                    Some(mark) => {
                        let closes = fence(line, mark) && line.trim_start_matches(mark).is_empty();
                        (kinds, (!closes).then_some(mark))
                    }
                    None => match FENCES.into_iter().find(|mark| fence(line, *mark)) {
                        Some(mark) => {
                            let lang = line.trim_start_matches(mark).split_whitespace().next();
                            kinds.insert(format!(
                                "fence:{}",
                                lang.unwrap_or_default().to_lowercase()
                            ));
                            (kinds, Some(mark))
                        }
                        None => {
                            kinds.extend(table_rule(line).then(|| "table".to_string()));
                            kinds.extend(image(line).then(|| "image".to_string()));
                            (kinds, None)
                        }
                    },
                }
            },
        )
        .0
}

/// Whether `line` starts with a fence of `mark`: three of it.
fn fence(line: &str, mark: char) -> bool {
    line.chars().take(3).filter(|c| *c == mark).count() == 3
}

/// Whether `line` is the rule under a table's header: cells of dashes,
/// each maybe aligned with colons, set apart by bars.
fn table_rule(line: &str) -> bool {
    line.contains('|')
        && line.contains('-')
        && line.trim_matches('|').split('|').all(|cell| {
            let cell = cell.trim().trim_matches(':');
            !cell.is_empty() && cell.chars().all(|c| c == '-')
        })
}

/// Whether `line` shows an image: `![what](where)`.
fn image(line: &str) -> bool {
    line.find("![").is_some_and(|at| line[at..].contains("]("))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::boss::closing::tests::{result, said_in};

    const DIAGRAM: &str =
        "Here is the release flow:\n\n```mermaid\nflowchart LR\n  A[Build] --> B[Ship]\n```";
    const TABLE: &str = "| Ticket | State |\n|:--|--:|\n| Billing | Done |\n| Auth | Open |";

    fn heard() -> std::sync::Arc<BossTurn> {
        BossTurn::new("t:1".into(), &[said_in("dm:m1")])
    }

    fn told(tool: &str, input: Value, success: bool) -> ToolInvocation {
        ToolInvocation {
            tool_name: tool.into(),
            input,
            output: Value::Null,
            success,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    fn closing(words: &str, calls: Vec<ToolInvocation>) -> RunResult {
        RunResult {
            tool_invocations: calls,
            ..result(words, &[])
        }
    }

    #[test]
    fn a_diagram_left_only_in_the_closing_words_is_the_reply() {
        assert_eq!(
            reply(&heard(), &closing(DIAGRAM, Vec::new())).as_deref(),
            Some(DIAGRAM)
        );
    }

    #[test]
    fn the_answer_after_saying_it_is_on_it_is_the_reply() {
        let answer = format!("Grouped by state:\n\n{TABLE}");
        let on_it = told(TELL, json!({ "text": "On it, checking the board." }), true);
        assert_eq!(
            reply(&heard(), &closing(&answer, vec![on_it])).as_deref(),
            Some(answer.as_str())
        );
        let short = "Yes: PR 12 merged at noon and its ticket is closed.";
        let on_it = told(TELL, json!({ "text": "On it." }), true);
        assert_eq!(
            reply(&heard(), &closing(short, vec![on_it])).as_deref(),
            Some(short)
        );
    }

    #[test]
    fn a_turn_that_heard_none_of_the_persons_words_replies_nothing() {
        let notices = BossTurn::new("t:1".into(), &[]);
        assert_eq!(reply(&notices, &closing(DIAGRAM, Vec::new())), None);
        assert_eq!(
            reply(
                &notices,
                &closing("Checked the session; it is idle.", Vec::new())
            ),
            None
        );
    }

    #[test]
    fn an_answer_already_told_is_never_delivered_twice_nor_a_leftover_after_it() {
        let full = told(TELL, json!({ "text": DIAGRAM }), true);
        assert_eq!(reply(&heard(), &closing(DIAGRAM, vec![full.clone()])), None);
        assert_eq!(reply(&heard(), &closing("Done.", vec![full])), None);
        let finished = told(TELL, json!({ "text": "It's merged.", "done": true }), true);
        assert_eq!(
            reply(
                &heard(),
                &closing(
                    "Recap: I merged PR 12 after its checks went green.",
                    vec![finished]
                )
            ),
            None
        );
        let reacted = told(REACT, json!({ "emoji": "👍" }), true);
        assert_eq!(reply(&heard(), &closing("Noted.", vec![reacted])), None);
    }

    #[test]
    fn a_block_no_tell_carried_is_delivered_though_a_tell_answered() {
        let pointer = told(
            TELL,
            json!({ "text": "Here's the diagram you asked for, with every step of the release.", "done": true }),
            true,
        );
        assert_eq!(
            reply(&heard(), &closing(DIAGRAM, vec![pointer])).as_deref(),
            Some(DIAGRAM)
        );
    }

    #[test]
    fn a_tell_that_failed_or_reports_other_work_answers_nothing() {
        let failed = told(TELL, json!({ "text": DIAGRAM, "done": true }), false);
        assert_eq!(
            reply(&heard(), &closing("All three are green.", vec![failed])).as_deref(),
            Some("All three are green.")
        );
        let report = told(
            TELL,
            json!({ "text": "A session you started finished its migration.", "kind": "progress" }),
            true,
        );
        assert_eq!(
            reply(&heard(), &closing("All three are green.", vec![report])).as_deref(),
            Some("All three are green.")
        );
    }

    #[test]
    fn only_the_words_the_turn_ends_on_are_its_reply_never_those_between_its_calls() {
        let turn = heard();
        turn.hear(&workforce_agent::runner::ProgressEvent::StreamDelta {
            text: "Reading the config loader first.".into(),
        });
        turn.hear(&workforce_agent::runner::ProgressEvent::ToolStart {
            name: "crew.sessions".into(),
            round: 1,
            detail: String::new(),
        });
        assert_eq!(
            reply(
                &turn,
                &closing("The loader reads the hub's file.", Vec::new())
            )
            .as_deref(),
            Some("The loader reads the hub's file.")
        );
        assert_eq!(reply(&turn, &closing("  \n", Vec::new())), None);
    }

    #[test]
    fn a_turn_that_handed_their_words_to_a_helper_leaves_the_reply_to_it() {
        let on_it = told(TELL, json!({ "text": "On it." }), true);
        let started = told(
            super::super::helpers::NAME,
            json!({ "action": "start", "brief": "Check CI on the three repos." }),
            true,
        );
        assert_eq!(
            reply(
                &heard(),
                &closing(
                    "Handed it to a helper with a brief to check CI on the three repos.",
                    vec![on_it.clone(), started]
                )
            ),
            None
        );
        let refused = told(
            super::super::helpers::NAME,
            json!({ "action": "start" }),
            false,
        );
        assert_eq!(
            reply(
                &heard(),
                &closing("All three repos are green.", vec![on_it, refused])
            )
            .as_deref(),
            Some("All three repos are green.")
        );
    }

    #[test]
    fn a_turn_cut_at_its_rounds_replies_nothing_its_next_one_answers() {
        let capped = RunResult {
            hit_round_cap: true,
            ..closing("_Still working on this: carrying straight on._", Vec::new())
        };
        assert_eq!(reply(&heard(), &capped), None);
    }

    #[test]
    fn words_given_in_a_follow_up_it_never_took_are_not_heard() {
        let turn = BossTurn::new("t:1".into(), &[]);
        turn.followed_up("boss:t:1:1", &[said_in("dm:m2")]);
        assert_eq!(reply(&turn, &closing(DIAGRAM, Vec::new())), None);
        assert_eq!(
            reply(&turn, &result(DIAGRAM, &["boss:t:1:1"])).as_deref(),
            Some(DIAGRAM)
        );
    }

    #[test]
    fn blocks_are_known_by_their_kind_outside_fences_only() {
        assert_eq!(
            blocks(DIAGRAM).into_iter().collect::<Vec<_>>(),
            ["fence:mermaid"]
        );
        assert_eq!(blocks(TABLE).into_iter().collect::<Vec<_>>(), ["table"]);
        assert_eq!(
            blocks("See ![the chart](https://example.com/c.png).")
                .into_iter()
                .collect::<Vec<_>>(),
            ["image"]
        );
        assert_eq!(
            blocks("```\n| a | b |\n|---|---|\n```")
                .into_iter()
                .collect::<Vec<_>>(),
            ["fence:"]
        );
        assert!(blocks("Plain words.\n\n---\n\nMore words | and a bar.").is_empty());
    }
}
