//! A turn's reply to the person (DW-1231): a turn that heard their own
//! words answers them with the words it ends on, delivered to them as its
//! message where they wrote, as its tell is. Its words between its calls,
//! and the closing words of a turn that heard none of theirs, reach no one.
//! Nothing more is delivered once each of their words it still holds was
//! answered, by a reaction or a tell that closed its ask or by a tell its
//! closing words add nothing to, unless those words hold a block (a
//! diagram, a table, code, an image) of a kind none of its tells carried.

use std::collections::BTreeSet;
use std::sync::Weak;

use serde_json::Value;
use uuid::Uuid;
use workforce_agent::runner::{RunResult, ToolInvocation};

use super::closing::BossTurn;
use super::person;
use super::store::{BossStore, Conversation, WorkItem};
use super::work::{asks, handle};
use crate::desk_crew::conversing::Telling;
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;

const TELL: &str = "crew.tell_person";
const FENCES: [char; 2] = ['`', '~'];
/// How often a reply is tried before its asks are left unreplied, and how
/// long the first retry waits, each doubling it.
const TRIES: u32 = 3;
const RETRY: std::time::Duration = std::time::Duration::from_millis(250);
/// Words a closing adds nothing with: acknowledgements and pointers back
/// to what was told.
const FILLER: [&str; 24] = [
    "done", "sent", "above", "here", "there", "see", "all", "set", "that", "this", "the", "and",
    "for", "you", "your", "its", "now", "noted", "told", "just", "with", "have", "has", "was",
];
/// What says the closing words put the person off to work still to come,
/// so they finish nothing.
const DEFERS: [&str; 16] = [
    "i'll ",
    "i will ",
    "get back to you",
    "come back to you",
    "let you know",
    "report back",
    "follow up",
    "keep you posted",
    "once it",
    "once the",
    "when it finishes",
    "when it's done",
    "shortly",
    "in a moment",
    "checking now",
    "looking into",
];

/// Where a boss conversation's turns tell the person.
#[derive(Clone)]
pub(crate) enum Teller {
    /// Their Desk on this hub, through its crew.
    Crew(Weak<CrewHub>),
    /// Their Desk elsewhere, through this hub's link to it.
    Remote(Weak<GatewayState>),
}

/// What a turn replies to the person with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    /// Its closing words, whole.
    pub text: String,
    /// Where it goes: the thread of their DM the last words it answers were
    /// said in, else their DM, or for a helper its own thread.
    pub place: Option<String>,
    /// The handles of the asks it finishes: those it answers that wait on
    /// nothing, unless the turn ran out of rounds.
    pub finished: Vec<String>,
}

/// One of the person's words a turn heard and still holds, keyed `key`,
/// with its ask when it could be read, and whether the turn was given it
/// before any of its calls.
struct Owed {
    key: String,
    ask: Option<WorkItem>,
    opened_on: bool,
}

impl Owed {
    /// Whether its ask was closed: by a reaction to its words, or a tell
    /// that finished it.
    fn closed(&self) -> bool {
        self.ask.as_ref().is_some_and(|ask| !ask.state.is_open())
    }
}

/// What the turn of `c` that left `result` replies to the person with: its
/// closing words, when it was not cut at its budget and of the words it
/// heard, still `c`'s, one is unanswered ([`Owed::closed`],
/// [`Said::answers`]), or any is and those words hold a block no tell
/// carried. They finish the asks they answer unless the turn ran out of
/// rounds or they put the person off ([`defers`]).
pub(crate) async fn reply(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Option<Reply> {
    let text = result.agent_response().trim().to_string();
    if text.is_empty() || result.budget_capped {
        return None;
    }
    let owed = owed(store, c, turn, result).await;
    let said: Vec<Said> = result
        .tool_invocations
        .iter()
        .filter_map(Said::of)
        .collect();
    let told_kinds: BTreeSet<String> = said.iter().flat_map(|s| blocks(&s.text)).collect();
    let unsaid_block = blocks(&text).iter().any(|k| !told_kinds.contains(k));
    let repeats = said
        .iter()
        .any(|s| squeezed(&s.text).contains(&squeezed(&text)));
    let unanswered: Vec<&Owed> = owed
        .iter()
        .filter(|o| !o.closed() && !said.iter().any(|s| s.answers(o, &text)))
        .collect();
    let answering = match unanswered.is_empty() && unsaid_block {
        true => owed.iter().collect(),
        false => unanswered,
    };
    let last = answering.last().filter(|_| !repeats)?;
    let finishes = !result.hit_round_cap && !defers(&text);
    let finished = answering
        .iter()
        .filter_map(|o| o.ask.as_ref())
        .filter(|ask| finishes && asks::closed_by_reply(c, ask))
        .map(|ask| handle(ask.id))
        .collect();
    Some(Reply {
        place: person::thread_of(&last.key)
            .or_else(|| c.holds().is_none().then(|| person::DM.to_string())),
        text,
        finished,
    })
}

/// The person's words the turn of `c` that left `result` heard and `c`
/// still holds: none handed to a helper. Words whose ask can't be read are
/// held, so a reply is never lost to a store that failed.
async fn owed(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Vec<Owed> {
    let opened_on = turn.opened_on();
    let mut owed = Vec::new();
    for key in turn.heard(result) {
        let ask = match store.item(asks::ask_id(c.id, &key)).await {
            Ok(ask) => ask,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether a boss still holds the person's ask couldn't be read");
                None
            }
        };
        if ask.as_ref().is_none_or(|a| a.held_by == c.holds()) {
            owed.push(Owed {
                opened_on: opened_on.contains(&key),
                key,
                ask,
            });
        }
    }
    owed
}

/// Delivers the reply of `turn` of `c`, which left `result`, to the person
/// ([`reply`]) as `teller` tells them: kept as its reply on their asks,
/// closing those it finished. Tried [`TRIES`] times; past them the asks of
/// the words it heard are left unreplied, so the turn closes unanswered and
/// the person is told, as the runner sees to for any turn that does.
pub(crate) async fn deliver(
    teller: &Teller,
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) {
    let Some(reply) = reply(store, c, turn, result).await else {
        return;
    };
    let mut wait = RETRY;
    for tried in 1..=TRIES {
        match told(teller, store, c, &reply).await {
            Ok(_) => return,
            Err(why) if tried < TRIES => {
                tracing::info!(conversation = %c.id, turn = turn.id(), %why, tried, "a boss turn's reply wasn't delivered yet: trying again");
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            Err(why) => {
                tracing::warn!(conversation = %c.id, turn = turn.id(), %why, "a boss turn's reply couldn't be delivered to the person: its asks are left unreplied");
            }
        }
    }
    let asks: Vec<Uuid> = turn
        .heard(result)
        .iter()
        .map(|key| asks::ask_id(c.id, key))
        .collect();
    if let Err(e) = store.unreplied(&asks).await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the asks of an undelivered reply weren't left unreplied");
    }
}

/// Tells `c`'s person `reply` as `teller` does.
async fn told(
    teller: &Teller,
    store: &dyn BossStore,
    c: &Conversation,
    reply: &Reply,
) -> Result<Value, String> {
    let c = store
        .conversation(c.id)
        .await
        .map_err(|e| format!("{e:#}"))?
        .ok_or("its conversation is gone")?;
    let done = !reply.finished.is_empty();
    match teller {
        Teller::Crew(crew) => {
            let crew = crew.upgrade().ok_or("Desk is not running")?;
            let (_, o) = crew
                .overseer_named(&c.key.agent)
                .ok_or("its boss no longer oversees")?;
            let b = crew.conversing_bound(&c.key.agent, &o.scope)?;
            let telling = Telling {
                text: &reply.text,
                place: reply.place.as_deref(),
                kind: None,
                done,
                asks: &reply.finished,
            };
            crew.tell_person(&b, &c, telling).await
        }
        Teller::Remote(state) => {
            let state = state.upgrade().ok_or("this hub is stopping")?;
            super::remote::tools::tell(&state, store, &c, reply.text.clone(), None, done).await
        }
    }
}

/// What a turn told the person with a call that reached them.
struct Said {
    text: String,
    /// Whether it may answer them: no report of other work unless it says
    /// it finishes what they asked.
    answering: bool,
    /// Whether it says it finishes what they asked.
    finishes: bool,
    /// The handles of the asks it names: none for all it was given.
    names: Vec<String>,
}

impl Said {
    fn of(call: &ToolInvocation) -> Option<Self> {
        let field = |key: &str| call.input.get(key).and_then(Value::as_str);
        match call.tool_name.as_str() {
            _ if !call.success => None,
            TELL => {
                let finishes = call.input.get("done").and_then(Value::as_bool) == Some(true);
                Some(Self {
                    text: field("text").unwrap_or_default().to_string(),
                    answering: field("kind").is_none() || finishes,
                    finishes,
                    names: named(call.input.get("ask").unwrap_or(&Value::Null)),
                })
            }
            _ => None,
        }
    }

    /// Whether it answered `owed`, so `closing`, the turn's closing words,
    /// is no reply to it: it names that ask, or names none and the turn was
    /// given those words before its calls; and it says it finishes what they
    /// asked, carries a block, which no word of work under way does, or
    /// `closing` adds nothing to it ([`adds_nothing`]).
    fn answers(&self, owed: &Owed, closing: &str) -> bool {
        let of_it = match self.names.as_slice() {
            [] => owed.opened_on,
            names => owed
                .ask
                .as_ref()
                .is_some_and(|ask| names.iter().any(|n| names_ask(n, ask.id))),
        };
        self.answering
            && of_it
            && (self.finishes
                || !blocks(&self.text).is_empty()
                || adds_nothing(closing, &self.text))
    }
}

/// The handles `ask`, a tell's, names: one, or a list of them.
fn named(ask: &Value) -> Vec<String> {
    let handle = |v: &Value| {
        v.as_str()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
    };
    match ask {
        Value::Array(all) => all.iter().filter_map(handle).collect(),
        one => handle(one).into_iter().collect(),
    }
}

/// Whether `named`, a handle a tell gave, names the ask `id`.
fn names_ask(named: &str, id: Uuid) -> bool {
    id.to_string().starts_with(named)
}

/// Whether `closing` adds nothing to `told`: each of its words that says
/// anything, beside [`FILLER`], is one `told` said.
fn adds_nothing(closing: &str, told: &str) -> bool {
    let told = words(told);
    words(closing)
        .iter()
        .all(|w| FILLER.contains(&w.as_str()) || told.contains(w))
}

/// The words of `text` that may say anything: three letters or more, in
/// lower case.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

/// Whether `closing` puts the person off to work still to come ([`DEFERS`]).
fn defers(closing: &str) -> bool {
    let said = closing.to_lowercase().replace('\u{2019}', "'");
    DEFERS.iter().any(|d| said.contains(d))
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
            |(mut kinds, open), line| {
                let line = line.trim();
                match open {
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
    use std::sync::Arc;

    use serde_json::json;
    use workforce_agent::runner::ProgressEvent;

    use super::*;
    use crate::boss::closing::tests::{asked, result, said_in};

    const DIAGRAM: &str =
        "Here is the release flow:\n\n```mermaid\nflowchart LR\n  A[Build] --> B[Ship]\n```";
    const TABLE: &str = "| Ticket | State |\n|:--|--:|\n| Billing | Done |\n| Auth | Open |";

    /// A turn given the person's words keyed `keys`, in a store keeping
    /// their asks.
    async fn heard(keys: &[&str]) -> (Arc<dyn BossStore>, Conversation, Arc<BossTurn>) {
        let given: Vec<_> = keys.iter().map(|k| said_in(k)).collect();
        let (store, c) = asked(&given).await;
        (store, c, BossTurn::new("t:1".into(), &given))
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

    /// The words a turn given the person's words in their DM replies with.
    async fn replied(left: RunResult) -> Option<String> {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        reply(store.as_ref(), &c, &turn, &left)
            .await
            .map(|r| r.text)
    }

    fn ask_of(c: &Conversation, key: &str) -> String {
        handle(asks::ask_id(c.id, key))
    }

    #[tokio::test]
    async fn a_diagram_left_only_in_the_closing_words_is_the_reply_and_finishes_its_ask() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        assert_eq!(
            reply(store.as_ref(), &c, &turn, &closing(DIAGRAM, Vec::new())).await,
            Some(Reply {
                text: DIAGRAM.into(),
                place: Some(person::DM.into()),
                finished: vec![ask_of(&c, "dm:m1")],
            })
        );
    }

    #[tokio::test]
    async fn the_answer_after_saying_it_is_on_it_is_the_reply() {
        let answer = format!("Grouped by state:\n\n{TABLE}");
        let on_it = told(TELL, json!({ "text": "On it, checking the board." }), true);
        assert_eq!(replied(closing(&answer, vec![on_it])).await, Some(answer));
        let short = "Yes: PR 12 merged at noon and its ticket is closed.";
        let on_it = told(TELL, json!({ "text": "On it." }), true);
        assert_eq!(
            replied(closing(short, vec![on_it])).await.as_deref(),
            Some(short)
        );
    }

    #[tokio::test]
    async fn a_turn_that_heard_none_of_the_persons_words_replies_nothing() {
        let (store, c, turn) = heard(&[]).await;
        for words in [DIAGRAM, "Checked the session; it is idle."] {
            let left = closing(words, Vec::new());
            assert_eq!(reply(store.as_ref(), &c, &turn, &left).await, None);
        }
    }

    #[tokio::test]
    async fn an_answer_already_told_is_never_delivered_twice_nor_a_leftover_after_it() {
        let full = told(TELL, json!({ "text": DIAGRAM }), true);
        assert_eq!(replied(closing(DIAGRAM, vec![full.clone()])).await, None);
        assert_eq!(replied(closing("Done.", vec![full])).await, None);
        let finished = told(TELL, json!({ "text": "It's merged.", "done": true }), true);
        let recap = "Recap: I merged PR 12 after its checks went green.";
        assert_eq!(replied(closing(recap, vec![finished])).await, None);
    }

    #[tokio::test]
    async fn a_reaction_answers_only_the_words_it_reacted_to() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        asks::answered(
            store.as_ref(),
            &c,
            "dm:m2",
            "Reacted 👍: it needed no answer.",
        )
        .await
        .unwrap();
        let left = closing("The first: both PRs are green.", Vec::new());
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.finished, [ask_of(&c, "dm:m1")]);
        asks::answered(
            store.as_ref(),
            &c,
            "dm:m1",
            "Reacted 👍: it needed no answer.",
        )
        .await
        .unwrap();
        let noted = closing("Noted.", Vec::new());
        assert_eq!(reply(store.as_ref(), &c, &turn, &noted).await, None);
    }

    #[tokio::test]
    async fn a_long_word_of_work_under_way_leaves_a_short_answer_to_the_reply() {
        let checking = told(
            TELL,
            json!({ "text": "I'm checking the CI of every repo you named now and will go through each run's logs." }),
            true,
        );
        assert_eq!(
            replied(closing("All green.", vec![checking.clone()]))
                .await
                .as_deref(),
            Some("All green.")
        );
        assert_eq!(
            replied(closing("Sent above: the CI of every repo.", vec![checking])).await,
            None,
            "it adds nothing to what was told"
        );
    }

    #[tokio::test]
    async fn a_reply_that_puts_the_person_off_finishes_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        for later in [
            "I’ll check the release and come back to you.",
            "Looking into it: the deploy log is long.",
        ] {
            let replied = reply(store.as_ref(), &c, &turn, &closing(later, Vec::new()))
                .await
                .unwrap();
            assert_eq!(replied.text, later);
            assert!(replied.finished.is_empty(), "{later}");
        }
    }

    #[tokio::test]
    async fn a_reply_that_couldn_t_be_delivered_leaves_its_asks_unreplied() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let on_it = told(TELL, json!({ "text": "On it." }), true);
        let left = closing("Both PRs are green.", vec![on_it]);
        deliver(&Teller::Crew(Weak::new()), store.as_ref(), &c, &turn, &left).await;
        let ask = store
            .item(asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert!(asks::unreplied(&ask), "the turn closes unanswered: {ask:?}");
    }

    #[tokio::test]
    async fn a_block_no_tell_carried_is_delivered_though_a_tell_answered() {
        let pointer = told(
            TELL,
            json!({ "text": "Here's the diagram you asked for, with every step of the release.", "done": true }),
            true,
        );
        assert_eq!(
            replied(closing(DIAGRAM, vec![pointer])).await.as_deref(),
            Some(DIAGRAM)
        );
    }

    #[tokio::test]
    async fn a_tell_that_failed_or_reports_other_work_answers_nothing() {
        let green = "All three are green.";
        let failed = told(TELL, json!({ "text": DIAGRAM, "done": true }), false);
        assert_eq!(
            replied(closing(green, vec![failed])).await.as_deref(),
            Some(green)
        );
        for kind in ["progress", "finished"] {
            let report = told(
                TELL,
                json!({ "text": "A session you started finished its migration.", "kind": kind }),
                true,
            );
            assert_eq!(
                replied(closing(green, vec![report])).await.as_deref(),
                Some(green),
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_words_the_turn_ends_on_are_its_reply_never_those_between_its_calls() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        turn.hear(&ProgressEvent::StreamDelta {
            text: "Reading the config loader first.".into(),
        });
        turn.hear(&ProgressEvent::ToolStart {
            name: "crew.sessions".into(),
            round: 1,
            detail: String::new(),
        });
        let left = closing("The loader reads the hub's file.", Vec::new());
        assert_eq!(
            reply(store.as_ref(), &c, &turn, &left)
                .await
                .map(|r| r.text),
            Some("The loader reads the hub's file.".into())
        );
        let blank = closing("  \n", Vec::new());
        assert_eq!(reply(store.as_ref(), &c, &turn, &blank).await, None);
    }

    #[tokio::test]
    async fn a_turn_cut_at_its_budget_replies_nothing_and_one_out_of_rounds_finishes_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let capped = RunResult {
            budget_capped: true,
            hit_round_cap: true,
            ..closing("_Still working on this: carrying straight on._", Vec::new())
        };
        assert_eq!(reply(store.as_ref(), &c, &turn, &capped).await, None);
        let half = "The export is half done: 4 of 8 tables moved.";
        let wrapped = RunResult {
            hit_round_cap: true,
            ..closing(half, Vec::new())
        };
        let replied = reply(store.as_ref(), &c, &turn, &wrapped).await.unwrap();
        assert_eq!(replied.text, half);
        assert!(replied.finished.is_empty(), "it goes on: {replied:?}");
    }

    #[tokio::test]
    async fn words_given_in_a_follow_up_it_never_took_are_not_heard() {
        let (store, c) = asked(&[said_in("dm:m2")]).await;
        let turn = BossTurn::new("t:1".into(), &[]);
        turn.followed_up("boss:t:1:1", &[said_in("dm:m2")]);
        let untaken = closing(DIAGRAM, Vec::new());
        assert_eq!(reply(store.as_ref(), &c, &turn, &untaken).await, None);
        let taken = result(DIAGRAM, &["boss:t:1:1"]);
        assert_eq!(
            reply(store.as_ref(), &c, &turn, &taken)
                .await
                .map(|r| r.text),
            Some(DIAGRAM.into())
        );
    }

    #[tokio::test]
    async fn a_tell_naming_no_ask_answers_none_of_the_words_a_follow_up_brought() {
        let (store, c) = asked(&[said_in("dm:m1"), said_in("dm:m2")]).await;
        let turn = BossTurn::new("t:1".into(), &[said_in("dm:m1")]);
        turn.followed_up("boss:t:1:1", &[said_in("dm:m2")]);
        let first = told(
            TELL,
            json!({ "text": "Billing is done and auth is still open, both checked just now.", "done": true }),
            true,
        );
        let left = RunResult {
            tool_invocations: vec![first],
            ..result("And the epics: two open.", &["boss:t:1:1"])
        };
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "And the epics: two open.");
        assert_eq!(replied.finished, [ask_of(&c, "dm:m2")]);
    }

    #[tokio::test]
    async fn words_handed_to_a_helper_are_its_to_answer_and_the_rest_are_replied_to() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        let helper = |anchor: &'static str| {
            let (store, c) = (Arc::clone(&store), c.clone());
            async move {
                store
                    .ensure_child(Uuid::new_v4(), &c, None, anchor)
                    .await
                    .unwrap()
                    .id
            }
        };
        let helped = asks::ask_id(c.id, "dm:m1");
        assert!(store.hand(helped, helper("row-1").await).await.unwrap());
        let on_it = told(
            TELL,
            json!({ "text": "On it.", "ask": handle(helped) }),
            true,
        );
        let left = closing("The other one: both PRs are green.", vec![on_it.clone()]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some("p-1"));
        assert_eq!(replied.finished, [ask_of(&c, "thread:p-1:m2")]);
        let other = asks::ask_id(c.id, "thread:p-1:m2");
        assert!(store.hand(other, helper("row-2").await).await.unwrap());
        let handed = closing("Handed both to helpers.", vec![on_it]);
        assert_eq!(reply(store.as_ref(), &c, &turn, &handed).await, None);
    }

    #[tokio::test]
    async fn a_tell_that_finishes_one_ask_leaves_the_other_to_the_reply() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let first = told(
            TELL,
            json!({ "text": "Yes, it's merged.", "done": true, "ask": [ask_of(&c, "dm:m1")] }),
            true,
        );
        let left = closing("And the release goes out at five.", vec![first]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "And the release goes out at five.");
        assert_eq!(replied.finished, [ask_of(&c, "dm:m2")]);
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
