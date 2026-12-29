//! A turn's reply to the person (DW-1231): a turn that heard their own
//! words, or a helper's turn briefed with them, answers them with the words
//! it ends on, delivered to them as its message where they wrote, as its
//! tell is. Its words between its calls, and the closing words of a turn
//! that heard none of theirs, reach no one. Nothing more is delivered once
//! each of their words it still holds was answered: by a reaction or a
//! tell that closed its ask, or a tell to the place they wrote it that the
//! closing words only point back to; unless those words hold a block (a
//! diagram, a table, code, an image) no tell carried. The reply is text
//! alone: files go with a tell, as they always have.

use std::collections::BTreeSet;
use std::sync::Weak;

use serde_json::Value;
use uuid::Uuid;
use workforce_agent::runner::{RunResult, ToolInvocation};
use workforce_desk::update_write::EventKind;

use super::closing::BossTurn;
use super::person;
use super::store::{BossStore, Conversation, WorkItem};
use super::work::{self, asks};
use crate::desk_crew::conversing::Telling;
use crate::desk_crew::CrewHub;
use crate::gateway::GatewayState;

const TELL: &str = "crew.tell_person";
/// The tool that passes work to a session the boss runs, as a message.
const SEND: &str = "crew.send";
const PLAN: &str = "crew.plan";
const CONTROL: &str = "crew.control";
const FENCES: [char; 2] = ['`', '~'];
/// How often a reply is tried before its asks are left unreplied, and how
/// long the first retry waits, each doubling it.
const TRIES: u32 = 3;
const RETRY: std::time::Duration = std::time::Duration::from_millis(250);
/// The words of closing words that only point back to what a tell said.
const POINTERS: [&str; 5] = ["above", "noted", "see", "sent", "told"];
/// The words of closing words that only acknowledge: a pointer back when
/// nothing ran after the tell, an answer when work did.
const ACKS: [&str; 3] = ["all", "done", "set"];
/// The words a pointer back says where or to whom it pointed with: none
/// says anything alone.
const WHERE: [&str; 9] = [
    "in", "it", "person", "the", "their", "them", "thread", "to", "you",
];
/// What a call's output carries when a routed approval stopped the run:
/// the work waits on the approver.
const ROUTED: &str = "approval_request_id";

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
    /// The ask it finishes: the one ask it answers where it goes, when that
    /// waits on nothing, the turn left no work going on and it doesn't only
    /// hold them off ([`crate::quick_reply::holds_off`]); none when it
    /// answers several there, which the turn's end closes once each had a
    /// reply ([`close_replied`]).
    pub finished: Option<Uuid>,
    /// The asks it answers, wherever they were said.
    pub answers: Vec<Uuid>,
    /// The key of what the turn heard: its conversation, that one's start
    /// and the asks of all the person's words it was given ([`heard_of`]).
    pub heard: String,
    /// The id it is posted as: of the person's words the turn heard and its
    /// own, so the same answer to words given again after a lost turn is
    /// posted once ([`reply_id`]).
    pub id: String,
    /// Whether an earlier turn was given the person's words or the brief on
    /// them too, one lost before it ended ([`BossTurn::given_again`]): a
    /// reply it posted having heard the same, which finished what they
    /// asked, is then this one, however worded
    /// ([`crate::desk_surface::Once`]).
    pub regiven: bool,
}

/// One of the person's words a turn heard and still holds, keyed `key`,
/// with its ask when it could be read, and whether the turn was given it
/// before any of its calls.
struct Owed {
    key: String,
    id: Uuid,
    ask: Option<WorkItem>,
    opened_on: bool,
}

impl Owed {
    /// Whether its ask was closed by what answered the person: a reaction
    /// to its words, or a tell that finished it ([`asks::answered_whole`]).
    fn closed(&self) -> bool {
        self.ask.as_ref().is_some_and(asks::answered_whole)
    }

    /// The thread of the DM its words were said in, if any.
    fn thread(&self) -> Option<String> {
        person::thread_of(&self.key)
    }
}

/// What the turn of `c` that left `result` replies to the person with, when
/// it was not cut at its budget and of the words it heard, still `c`'s, any
/// is owed one: only the hub's notice, finishing nothing, when the hub
/// refused the turn ([`RunResult::refused`]); else
/// its closing words, when one is unanswered ([`Owed::closed`],
/// [`Said::answers`]), or any is and those words hold a block no tell
/// carried, told with what the compile gate added to them; else that
/// alone, when it added any once none is owed more (told already, by a
/// tell that finished it, said the closing words, or said where it stands
/// while its ask waits: [`untold`]), left to the turn given those still
/// owed otherwise. Closing words
/// of a round given other notices beside the person's words
/// ([`BossTurn::mixed`]) reach no one: such a round answers them with a
/// tell, or the turn given them alone after it ([`untold`]) does. They
/// finish the one ask they answer where they go, unless the turn ran out
/// of rounds, waits on an approver, left work going on ([`goes_on`]) or
/// answers for a turn that left them unanswered, whose reply says what is
/// still to do.
pub(crate) async fn reply(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Option<Reply> {
    if result.budget_capped {
        return None;
    }
    let text = result.agent_response().trim().to_string();
    let gated = result
        .gate_notice
        .as_deref()
        .map(str::trim)
        .filter(|notice| !notice.is_empty());
    let owed = owed(store, c, turn, result).await;
    let main = c.holds().is_none();
    let heard: Vec<Uuid> = owed.iter().map(|o| o.id).collect();
    let posted = |last: &Owed, text: &str, answering: &[&Owed], finished| Reply {
        place: match main {
            true => Some(last.thread().unwrap_or_else(|| person::DM.to_string())),
            false => None,
        },
        id: reply_id(c, &heard, text),
        answers: answering.iter().map(|o| o.id).collect(),
        heard: Uuid::new_v5(&c.id, heard_of(c, &heard).as_bytes()).to_string(),
        regiven: turn.given_again(),
        text: text.to_string(),
        finished,
    };
    if result.refused {
        return Some(posted(owed.last()?, gated?, &[], None));
    }
    let said = said_of(result);
    let told_blocks: BTreeSet<String> = said.iter().flat_map(|s| blocks(&s.text)).collect();
    let unsaid_block = blocks(&text).iter().any(|b| !told_blocks.contains(b));
    let repeats = said
        .iter()
        .filter(|s| s.answering)
        .any(|s| s.repeats(&text));
    let unanswered = unanswered(&owed, &said, &text, main);
    let all_answered = unanswered.is_empty();
    let retold = all_answered && unsaid_block;
    let answering: Vec<&Owed> = match retold {
        true => owed.iter().filter(|o| !o.closed()).collect(),
        false => unanswered,
    };
    let last = answering
        .last()
        .copied()
        .or_else(|| owed.last().filter(|_| retold))
        .filter(|_| !repeats && !text.is_empty() && !turn.mixed(result));
    let items: Vec<WorkItem> = owed.iter().filter_map(|o| o.ask.clone()).collect();
    let told_as_reply = |o: &Owed| {
        !text.is_empty()
            && !turn.mixed(result)
            && said
                .iter()
                .any(|s| s.repeats(&text) && s.reached(o, &items, main))
    };
    let nothing_owed = || {
        still_owed(c, &owed, &said, &text, main)
            .into_iter()
            .all(told_as_reply)
    };
    let (last, text, answering) = match (last, gated.filter(|_| nothing_owed())) {
        (Some(last), _) => (last, result.response.trim(), answering),
        (None, Some(notice)) => return Some(posted(owed.last()?, notice, &[], None)),
        (None, None) => return None,
    };
    let thread = last.thread();
    let finishes = finishes(turn, result);
    let here: Vec<&&Owed> = answering
        .iter()
        .filter(|o| !main || o.thread() == thread)
        .collect();
    let finished = match here.as_slice() {
        [one] => one
            .ask
            .as_ref()
            .filter(|ask| {
                finishes && asks::closed_by_reply(c, ask) && !crate::quick_reply::holds_off(text)
            })
            .map(|ask| ask.id),
        _ => None,
    };
    Some(posted(last, text, &answering, finished))
}

/// The keys of the person's words the turn of `c` that left `result` heard,
/// still `c`'s, that no tell answered ([`Said::answers`]) in a round given
/// other notices beside them ([`BossTurn::mixed`]), whose closing words
/// reach no one: those the turn given them alone after it answers. A tell
/// that reached them is answer enough while their ask itself says it goes
/// on (held elsewhere, waiting, watched or due: [`asks::closed_by_reply`]
/// not), there being no further to say yet; a call of the turn may be for
/// another of its notices, so it says nothing of theirs. Once closed some
/// other way, they are still owed what it found. None when the
/// hub refused the turn, its notice told them already.
pub(crate) async fn untold(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Vec<String> {
    if result.refused || !turn.mixed(result) {
        return Vec::new();
    }
    let owed = owed(store, c, turn, result).await;
    let main = c.holds().is_none();
    still_owed(
        c,
        &owed,
        &said_of(result),
        result.agent_response().trim(),
        main,
    )
    .into_iter()
    .map(|o| o.key.clone())
    .collect()
}

/// Those of `owed` of `c` still [`unanswered`] by `said` and a turn ending
/// on `closing`, but for those a tell reached while their ask itself says
/// it goes on (held elsewhere, waiting, watched or due:
/// [`asks::closed_by_reply`] not), there being no further to say yet.
fn still_owed<'o>(
    c: &Conversation,
    owed: &'o [Owed],
    said: &[Said],
    closing: &str,
    main: bool,
) -> Vec<&'o Owed> {
    let items: Vec<WorkItem> = owed.iter().filter_map(|o| o.ask.clone()).collect();
    let going_on = |o: &Owed| {
        o.ask
            .as_ref()
            .is_some_and(|ask| ask.state.is_open() && !asks::closed_by_reply(c, ask))
    };
    unanswered(owed, said, closing, main)
        .into_iter()
        .filter(|o| !(going_on(o) && said.iter().any(|s| s.reached(o, &items, main))))
        .collect()
}

/// What the run of `turn` of `c` that left `result` last told the person
/// of every one of their words keyed `still`, which it left unanswered,
/// without saying it finished them: where it stood, as far as it said.
pub(crate) async fn stood(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
    still: &[String],
) -> Option<String> {
    let owed = owed(store, c, turn, result).await;
    let main = c.holds().is_none();
    let items: Vec<WorkItem> = owed.iter().filter_map(|o| o.ask.clone()).collect();
    let open: Vec<&Owed> = owed.iter().filter(|o| still.contains(&o.key)).collect();
    said_of(result)
        .into_iter()
        .filter(|_| !open.is_empty())
        .rfind(|s| !s.finishes && open.iter().all(|o| s.reached(o, &items, main)))
        .map(|s| s.text)
}

/// What the calls of the run that left `result` told the person.
fn said_of(result: &RunResult) -> Vec<Said> {
    let calls = &result.tool_invocations;
    calls
        .iter()
        .enumerate()
        .filter_map(|(at, call)| Said::of(call, at + 1 == calls.len()))
        .collect()
}

/// Those of `owed` neither closed by what answered the person nor answered
/// by any of `said`, a turn ending on `closing` in `main` or not.
fn unanswered<'o>(owed: &'o [Owed], said: &[Said], closing: &str, main: bool) -> Vec<&'o Owed> {
    let items: Vec<WorkItem> = owed.iter().filter_map(|o| o.ask.clone()).collect();
    owed.iter()
        .filter(|o| !o.closed() && !said.iter().any(|s| s.answers(o, closing, &items, main)))
        .collect()
}

/// Whether `turn`, which left `result`, left nothing of what it answers
/// going on: it ran whole and within its rounds, answers for no turn that
/// left the person's words unanswered, and no call of it waits on an
/// approver or left work going on ([`goes_on`]).
fn finishes(turn: &BossTurn, result: &RunResult) -> bool {
    !result.budget_capped
        && !result.refused
        && !result.hit_round_cap
        && !turn.answers_for_another()
        && !result
            .tool_invocations
            .iter()
            .any(|t| t.output.get(ROUTED).is_some() || goes_on(t))
}

/// Closes as replied ([`asks::REPLIED`]) the asks of the person's words
/// the turn of `c` that left `result` heard, but those of `still` it left
/// unanswered, when it left nothing going on ([`finishes`]): each `c`
/// holds open with nothing it waits on that the turn answered, its closing
/// words `told` as their reply ([`Reply::answers`]) or a tell of it
/// reaching them that was no word of progress ([`Said::reached`]), on
/// since they asked it, so it never comes back to be answered again, one
/// reply to several of their words closing each. A word that only holds
/// them off ([`crate::quick_reply::holds_off`]) answers none. Main is told
/// of each a helper closed, as of one it said it finished.
pub(crate) async fn close_replied(
    bosses: &super::Bosses,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
    told: Option<&Reply>,
    still: &[String],
) {
    if !finishes(turn, result) {
        return;
    }
    let store = bosses.store.as_ref();
    let closed = async {
        let now = store.now().await?;
        let owed = owed(store, c, turn, result).await;
        let main = c.holds().is_none();
        let items: Vec<WorkItem> = owed.iter().filter_map(|o| o.ask.clone()).collect();
        let said = said_of(result);
        let answers = |text: &str| !crate::quick_reply::holds_off(text);
        let replied = told
            .filter(|reply| answers(&reply.text))
            .map_or(&[][..], |reply| reply.answers.as_slice());
        let answered = |o: &Owed| {
            replied.contains(&o.id)
                || said
                    .iter()
                    .any(|s| answers(&s.text) && s.reached(o, &items, main))
        };
        let closing: Vec<WorkItem> = owed
            .iter()
            .filter(|o| !still.contains(&o.key) && answered(o))
            .filter_map(|o| o.ask.clone())
            .filter(|ask| asks::closed_by_reply(c, ask) && asks::replied_since(ask))
            .collect();
        for ask in closing {
            closed_as_replied(bosses, c, ask, now).await?;
        }
        eyre::Ok(())
    };
    if let Err(e) = closed.await {
        tracing::warn!(conversation = %c.id, turn = turn.id(), error = %format!("{e:#}"), "the asks a boss turn replied to weren't closed: they come back to it");
    }
}

/// Closes `ask`, one `c`'s turn answered, as replied ([`asks::REPLIED`]) at
/// `now`: main is told of each a helper closed, as of one it said it
/// finished.
pub(crate) async fn closed_as_replied(
    bosses: &super::Bosses,
    c: &Conversation,
    ask: WorkItem,
    now: chrono::DateTime<chrono::Utc>,
) -> eyre::Result<()> {
    let (id, name) = (ask.id, work::name_of(&ask));
    if asks::close(bosses.store.as_ref(), ask, asks::REPLIED, now).await?
        && super::helpers::is_helper(c)
    {
        super::channels::tell_main(
            bosses,
            c,
            super::channels::Event::Answered,
            &id.to_string(),
            &name,
        )
        .await?;
    }
    Ok(())
}

/// Leaves waiting on the sessions `turn` of `c`, which left `result`, left
/// at work ([`left_at_work`]), so none comes back to be answered again
/// while that work goes on ([`asks::wait_on_work`]): the person's asks it
/// heard that it replied to, `c` holding them open with nothing they wait
/// on, and those released for it ([`asks::work_ended`]) whose work it set
/// going again in one of their own sessions, which still owe what that
/// work comes to.
pub(crate) async fn left_waiting(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) {
    let sessions = left_at_work(result);
    if sessions.is_empty() {
        return;
    }
    let begun = turn.begun();
    let replied = owed(store, c, turn, result)
        .await
        .into_iter()
        .filter_map(|o| o.ask)
        .filter(|ask| {
            asks::closed_by_reply(c, ask)
                && asks::replied_since(ask)
                && ask.replied_at.is_some_and(|at| at >= begun)
        })
        .map(|ask| ask.id);
    let going_again = turn
        .released_asks()
        .into_iter()
        .filter(|r| r.sessions().any(|s| sessions.iter().any(|left| left == s)))
        .map(|r| r.ask);
    let waiting: Vec<Uuid> = replied.chain(going_again).collect();
    if let Err(e) = asks::wait_on_work(store, &waiting, &sessions).await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the asks a turn replied to weren't left waiting on its work");
    }
}

/// Notes on `turn` of `c`, which left `result` and replied `told`, the asks
/// released for it ([`asks::work_ended`]) that it told the person what
/// answers: its reply to them, or a tell that says how work came out
/// ([`Said::outcome`]) naming that ask, or about it or one of the sessions
/// whose work it waited on, or, of a helper, naming nothing of the ask it
/// helps with. Any other word, however it reached them, leaves it owed its
/// answer.
pub(crate) async fn answered_released(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
    told: Option<&Reply>,
) {
    let released = turn.released_asks();
    if released.is_empty() {
        return;
    }
    let items = match store.items(c.root(), true).await {
        Ok(items) => items,
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what answers the asks a turn heard the work of end couldn't be read: they come back to it");
            return;
        }
    };
    let said = said_of(result);
    let helps = c.child.as_ref().and_then(|k| k.helps());
    let replied = told
        .filter(|reply| !crate::quick_reply::holds_off(&reply.text))
        .map_or(&[][..], |reply| reply.answers.as_slice());
    let answered: Vec<Uuid> = released
        .iter()
        .filter(|r| replied.contains(&r.ask) || said.iter().any(|s| s.tells_of(r, &items, helps)))
        .map(|r| r.ask)
        .collect();
    turn.told_released(&answered);
}

/// The sessions `result`'s calls left at work past its turn, by the id
/// each call's output names where it names one ([`asks::session_key`]):
/// work sent or a question put to one, one resumed or restarted, one
/// started.
fn left_at_work(result: &RunResult) -> Vec<String> {
    let sessions: BTreeSet<String> = result
        .tool_invocations
        .iter()
        .filter(|call| goes_on(call))
        .filter_map(|call| {
            fn named<'a>(of: &'a Value, key: &str) -> Option<&'a str> {
                of.get(key).and_then(Value::as_str)
            }
            let output = named(&call.output, "session_id");
            match call.tool_name.as_str() {
                SEND | CONTROL => output.or_else(|| named(&call.input, "session_id")),
                super::tools::START => output.or_else(|| named(&call.output, "id")),
                _ => None,
            }
        })
        .map(asks::session_key)
        .filter(|id| !id.is_empty())
        .collect();
    sessions.into_iter().collect()
}

/// Whether `call` left work going on past its turn: a card put to the
/// person, a session started, resumed or restarted, a plan started, work
/// passed to a session it runs or a question it answers once its turn
/// ends, a wait started.
fn goes_on(call: &ToolInvocation) -> bool {
    let said = |key: &str, words: &[&str]| {
        call.input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(|said| said.is_empty() || words.contains(&said))
    };
    call.success
        && match call.tool_name.as_str() {
            crate::desk_crew::ASK => said("action", &["ask"]),
            SEND => true,
            super::watch::WATCH => said("action", &["start"]),
            PLAN => call.input.get("start_now").is_some_and(|v| !v.is_null()),
            CONTROL => call
                .input
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| ["resume", "restart"].contains(&action.trim())),
            name => name == super::tools::START,
        }
}

/// The id `c` posts `text` as, the reply of a turn that heard the asks
/// `heard`: the same for any turn of the same start of `c` given them that
/// replies with the same words, so they are posted once however often they
/// are given, and a different answer is posted as a reply of its own.
fn reply_id(c: &Conversation, heard: &[Uuid], text: &str) -> String {
    Uuid::new_v5(
        &c.id,
        format!("{}:{}", heard_of(c, heard), squeezed(text)).as_bytes(),
    )
    .to_string()
}

/// What a turn of `c` heard, given the asks `heard`: the start of `c` it is
/// of, and those asks in order.
fn heard_of(c: &Conversation, heard: &[Uuid]) -> String {
    let starts = c.child.as_ref().map_or(0, |k| k.starts);
    let ids: BTreeSet<String> = heard.iter().map(Uuid::to_string).collect();
    let ids: Vec<String> = ids.into_iter().collect();
    format!("reply:{starts}:{}", ids.join(","))
}

/// The person's words the turn of `c` that left `result` heard, and the
/// ask a helper's turn was briefed on ([`BossTurn::asks`]), that `c` still
/// holds: none handed on. Words whose ask can't be read are held, so a
/// reply is never lost to a store that failed.
async fn owed(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Vec<Owed> {
    let opened_on = turn.opened_on();
    let helps = c.child.as_ref().and_then(|k| k.helps());
    turn.asks(store, c, result)
        .await
        .into_iter()
        .map(|a| (a.key, a.id, a.ask.ok().flatten()))
        .filter(|(_, _, ask)| ask.as_ref().is_none_or(|a| a.held_by == c.holds()))
        .map(|(key, id, ask)| Owed {
            opened_on: opened_on.contains(&key) || helps == Some(id),
            key,
            id,
            ask,
        })
        .collect()
}

/// The id [`delivered`]'s reply was told as, when it was.
#[cfg(test)]
pub(crate) async fn deliver(
    teller: &Teller,
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Option<String> {
    delivered(teller, store, c, turn, result)
        .await
        .map(|reply| reply.id)
}

/// Delivers the reply of `turn` of `c`, which left `result`, to the person
/// ([`reply`]) as `teller` tells them: kept as its reply on their asks,
/// closing the one it finished. The reply, when it was told. One that
/// only holds them off once they were acknowledged is not told
/// ([`super::deliver::ACKNOWLEDGED`]), so it answers none of their asks.
/// Tried [`TRIES`] times; past them the asks it answers are left
/// unreplied, so the turn closes unanswered and the person is told, as the
/// runner sees to for any turn that does.
pub(crate) async fn delivered(
    teller: &Teller,
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
) -> Option<Reply> {
    let reply = reply(store, c, turn, result).await?;
    let mut wait = RETRY;
    for tried in 1..=TRIES {
        match told(teller, store, c, &reply).await {
            Ok(()) => return Some(reply),
            Err(why) if why == super::deliver::ACKNOWLEDGED => {
                tracing::info!(conversation = %c.id, turn = turn.id(), "a boss turn's reply only held the person off again: not posted");
                return None;
            }
            Err(why) if tried < TRIES => {
                tracing::info!(conversation = %c.id, turn = turn.id(), %why, tried, "a boss turn's reply wasn't delivered yet: trying again");
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            Err(why) => {
                tracing::warn!(conversation = %c.id, turn = turn.id(), %why, "a boss turn's reply couldn't be delivered to the person: its asks are left unanswered");
            }
        }
    }
    if let Err(e) = left_owed(store, c, &reply.answers).await {
        tracing::error!(conversation = %c.id, turn = turn.id(), error = %format!("{e:#}"), "a boss turn's reply was never delivered and its asks couldn't be left unanswered: the person may never hear it");
    }
    None
}

/// Leaves the asks `ids` owed a reply where `c` still holds them and
/// nothing answered them whole meanwhile ([`asks::answered_whole`]):
/// unreplied, and open again where the turn closed them, so they are still
/// the person's to be answered however its end goes.
async fn left_owed(store: &dyn BossStore, c: &Conversation, ids: &[Uuid]) -> eyre::Result<()> {
    let mut owed = Vec::new();
    for id in ids {
        let Some(ask) = store
            .item(*id)
            .await?
            .filter(|ask| ask.held_by == c.holds() && !asks::answered_whole(ask))
        else {
            continue;
        };
        owed.push(ask.id);
        if ask.state == super::store::ItemState::Done {
            store
                .save_item(&WorkItem {
                    state: super::store::ItemState::Open,
                    evidence: None,
                    done_at: None,
                    ..ask
                })
                .await?;
        }
    }
    store.unreplied(&owed).await
}

impl Reply {
    /// The asks it names as it is told: the one it finishes, else all it
    /// answers, so each is kept as replied to.
    fn named(&self) -> &[Uuid] {
        match &self.finished {
            Some(one) => std::slice::from_ref(one),
            None => &self.answers,
        }
    }

    /// How it is posted once however often it is told.
    fn once(&self) -> crate::desk_surface::Once<'_> {
        crate::desk_surface::Once {
            id: &self.id,
            asks: self.named(),
            heard: Some(&self.heard),
            regiven: self.regiven,
            finishes: self.finished.is_some(),
        }
    }
}

/// Tells `c`'s person `reply` as `teller` does, as their answer: never held
/// by their settings.
async fn told(
    teller: &Teller,
    store: &dyn BossStore,
    c: &Conversation,
    reply: &Reply,
) -> Result<(), String> {
    let c = store
        .conversation(c.id)
        .await
        .map_err(|e| format!("{e:#}"))?
        .ok_or("its conversation is gone")?;
    let done = reply.finished.is_some();
    let answered = match teller {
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
                asks: &[],
                answer: Some(reply.once()),
                about: None,
            };
            crew.tell_person(&b, &c, telling).await?
        }
        Teller::Remote(state) => {
            let state = state.upgrade().ok_or("this hub is stopping")?;
            let telling = super::remote::tools::Telling {
                text: reply.text.clone(),
                kind: None,
                done,
                named: reply.named(),
                answer: Some(reply.once()),
                about: None,
            };
            super::remote::tools::tell(&state, store, &c, telling).await?
        }
    };
    match answered.get("unsent") {
        Some(_) => Err("their settings held it".into()),
        None => Ok(()),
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
    /// Whether it may say how work came out: it says it finishes what they
    /// asked, reports no event, or one of work finished or a problem.
    outcome: bool,
    /// The handles of the asks it names: none for those it was given.
    names: Vec<String>,
    /// What it is about, as it named it: an ask or a session.
    about: Option<String>,
    /// The thread of their DM it reached them in, if any, as its result
    /// says ([`person::LANDED`]); else the one it named.
    thread: Option<String>,
    /// Whether it was the turn's last call.
    last: bool,
}

impl Said {
    /// What `call`, the turn's last when `last`, told the person: none when
    /// it failed, or their settings held it.
    fn of(call: &ToolInvocation, last: bool) -> Option<Self> {
        let field = |key: &str| call.input.get(key).and_then(Value::as_str);
        match call.tool_name.as_str() {
            _ if !call.success || call.output.get("unsent").is_some() => None,
            TELL => {
                let finishes = call.input.get("done").and_then(Value::as_bool) == Some(true);
                let kind = field("kind")
                    .map(|k| serde_json::from_value::<EventKind>(Value::from(k.trim())));
                Some(Self {
                    text: field("text").unwrap_or_default().to_string(),
                    answering: kind.is_none() || finishes,
                    outcome: finishes
                        || matches!(
                            kind,
                            None | Some(Ok(EventKind::Finished | EventKind::Problem))
                        ),
                    finishes,
                    names: named(call.input.get("ask").unwrap_or(&Value::Null)),
                    about: field("about")
                        .map(str::trim)
                        .filter(|a| !a.is_empty())
                        .map(str::to_string),
                    thread: call
                        .output
                        .get(person::LANDED)
                        .and_then(Value::as_str)
                        .or_else(|| field("thread"))
                        .map(str::trim)
                        .filter(|t| !t.is_empty() && *t != person::DM)
                        .map(str::to_string),
                    last,
                })
            }
            _ => None,
        }
    }

    /// Whether `closing`, the turn's closing words, only says again what it
    /// said: the same words, or a block it carried whole.
    fn repeats(&self, closing: &str) -> bool {
        let (said, words) = (squeezed(&self.text), squeezed(closing));
        said == words || (!blocks(closing).is_empty() && said.contains(&words))
    }

    /// Whether it told the person of `owed`, one of `asks`: it may answer
    /// them, and it names that ask, or names none, the turn was given those
    /// words before its calls and, in `main`, it reached them where they
    /// were said.
    fn reached(&self, owed: &Owed, asks: &[WorkItem], main: bool) -> bool {
        let of_it = match self.names.as_slice() {
            [] => owed.opened_on && (!main || owed.thread() == self.thread),
            names => owed.ask.as_ref().is_some_and(|ask| {
                names
                    .iter()
                    .any(|n| work::resolved(asks, n).is_ok_and(|id| id == ask.id))
            }),
        };
        self.answering && of_it
    }

    /// Whether it told the person how the work `released` waited on came
    /// out: it may say so, holds them off in no way
    /// ([`crate::quick_reply::holds_off`]), and names that ask, or is about
    /// it or one of the sessions it waited on ([`asks::session_key`]), one
    /// of `items`; or, naming nothing, it is the ask a helper `helps` with.
    fn tells_of(&self, released: &asks::Released, items: &[WorkItem], helps: Option<Uuid>) -> bool {
        let of_ask = |said: &str| work::resolved(items, said).is_ok_and(|id| id == released.ask);
        let of_session = |said: &str| {
            let key = asks::session_key(said);
            released.sessions().any(|s| s == key)
        };
        let of_it = match (self.names.as_slice(), self.about.as_deref()) {
            ([], None) => helps == Some(released.ask),
            (names, about) => {
                names.iter().any(|n| of_ask(n)) || about.is_some_and(|a| of_ask(a) || of_session(a))
            }
        };
        self.outcome && !crate::quick_reply::holds_off(&self.text) && of_it
    }

    /// Whether it answered `owed`, one of `asks`, so `closing`, the turn's
    /// closing words, is no reply to it: it [`reached`](Self::reached) them,
    /// and it says it finishes what they asked, or `closing` only points
    /// back to it ([`points_back`]).
    fn answers(&self, owed: &Owed, closing: &str, asks: &[WorkItem], main: bool) -> bool {
        self.reached(owed, asks, main) && (self.finishes || points_back(closing, self.last))
    }
}

/// The handles `ask`, a tell's, names: one, or a list of them.
fn named(ask: &Value) -> Vec<String> {
    let handle = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_string)
    };
    match ask {
        Value::Array(all) => all.iter().filter_map(handle).collect(),
        one => handle(one).into_iter().collect(),
    }
}

/// Whether `closing` only points back to what was told ("Sent above.",
/// "Told them."): each of its words one of [`POINTERS`], [`WHERE`] or
/// [`ACKS`], with a pointer among them, or an acknowledgement ("Done.") when
/// nothing ran after the tell (`last`).
fn points_back(closing: &str, last: bool) -> bool {
    let words: Vec<String> = closing
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let pointer = |w: &String| POINTERS.contains(&w.as_str());
    let ack = |w: &String| ACKS.contains(&w.as_str());
    let place = |w: &String| WHERE.contains(&w.as_str());
    words.iter().all(|w| pointer(w) || ack(w) || place(w))
        && (words.iter().any(pointer) || (last && words.iter().any(ack)))
}

/// `text` with every run of whitespace one space.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where [`blocks`] is in its text: in a fence opened by a run of `mark`
/// `long`, of language `lang`, with the lines so far; in a run of lines
/// that may be a table; or neither.
enum Within {
    Prose,
    Table(Vec<String>),
    Fence {
        mark: char,
        long: usize,
        lang: String,
        body: Vec<String>,
    },
}

/// The blocks `text` holds, each by what it holds: a fenced block by its
/// language and lines (`fence:mermaid:…`), a table by its rows, an image by
/// where it is.
fn blocks(text: &str) -> BTreeSet<String> {
    let (mut found, within) = text.lines().map(str::trim).fold(
        (BTreeSet::new(), Within::Prose),
        |(mut found, within), line| match within {
            Within::Fence {
                mark,
                long,
                lang,
                mut body,
            } => match fence(line, mark).filter(|(run, rest)| *run >= long && rest.is_empty()) {
                Some(_) => {
                    found.insert(fenced(&lang, &body));
                    (found, Within::Prose)
                }
                None => {
                    body.push(line.to_string());
                    let within = Within::Fence {
                        mark,
                        long,
                        lang,
                        body,
                    };
                    (found, within)
                }
            },
            Within::Table(rows) if line.contains('|') => (
                found,
                Within::Table([rows, vec![line.to_string()]].concat()),
            ),
            Within::Table(rows) => {
                found.extend(table(&rows));
                prose(found, line)
            }
            Within::Prose => prose(found, line),
        },
    );
    match within {
        Within::Table(rows) => found.extend(table(&rows)),
        Within::Fence { lang, body, .. } => {
            found.insert(fenced(&lang, &body));
        }
        Within::Prose => {}
    }
    found
}

/// [`blocks`] past `line`, a line of prose after those that left `found`:
/// one that opens a fence, or a fence whole on the one line, starts a table,
/// or shows an image.
fn prose(mut found: BTreeSet<String>, line: &str) -> (BTreeSet<String>, Within) {
    found.extend(image(line));
    let opened = FENCES
        .into_iter()
        .find_map(|mark| fence(line, mark).map(|(long, rest)| (mark, long, rest)));
    let within = match opened {
        Some((mark, _, rest)) if rest.contains(&mark.to_string().repeat(3)) => {
            let body = rest
                .split(&mark.to_string().repeat(3))
                .next()
                .unwrap_or_default();
            found.insert(fenced("", &[body.to_string()]));
            Within::Prose
        }
        Some((mark, long, rest)) => Within::Fence {
            mark,
            long,
            lang: rest
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_lowercase(),
            body: Vec::new(),
        },
        None if line.contains('|') => Within::Table(vec![line.to_string()]),
        None => Within::Prose,
    };
    (found, within)
}

/// The key of a fenced block of `lang` holding `body`.
fn fenced(lang: &str, body: &[String]) -> String {
    format!("fence:{lang}:{}", squeezed(&body.join("\n")))
}

/// The key of the table `rows` are, when a rule sets its header apart.
fn table(rows: &[String]) -> Option<String> {
    rows.iter()
        .any(|r| table_rule(r))
        .then(|| format!("table:{}", squeezed(&rows.join("\n"))))
}

/// The run of `mark` `line` starts with, three or more long, and what
/// follows it.
fn fence(line: &str, mark: char) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(mark);
    let long = line.len() - rest.len();
    (long >= 3).then_some((long, rest.trim()))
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

/// The key of the image `line` shows, `![what](where)`, by where it is.
fn image(line: &str) -> Option<String> {
    let at = line.find("![")?;
    let from = at + line[at..].find("](")? + 2;
    let to = from + line[from..].find(')')?;
    Some(format!("image:{}", &line[from..to]))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use workforce_agent::runner::ProgressEvent;

    use super::*;
    use crate::boss::closing::tests::{asked, result, said_in};
    use crate::boss::store::{NewNotice, Notice, NoticeKind};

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

    fn tool_call(tool: &str, input: Value, success: bool) -> ToolInvocation {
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

    fn tell(input: Value) -> ToolInvocation {
        tool_call(TELL, input, true)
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

    fn ask_of(c: &Conversation, key: &str) -> Uuid {
        asks::ask_id(c.id, key)
    }

    /// The notice that a session of the crew finished its turn.
    fn turn_ended() -> Notice {
        Notice {
            notice: NewNotice {
                kind: NoticeKind::TurnEnd,
                dedupe: "turn_end:s-9:1".into(),
                ..said_in("unused").notice
            },
            ..said_in("unused")
        }
    }

    /// A turn given the person's words in their DM beside a session's turn
    /// end, its store keeping their ask, replied to as a tell does.
    async fn mixed() -> (Arc<dyn BossStore>, Conversation, Arc<BossTurn>) {
        let given = [said_in("dm:m1"), turn_ended()];
        let (store, c) = asked(&given).await;
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        (store, c, BossTurn::new("t:1".into(), &given))
    }

    #[tokio::test]
    async fn a_diagram_left_only_in_the_closing_words_is_the_reply_and_finishes_its_ask() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let replied = reply(store.as_ref(), &c, &turn, &closing(DIAGRAM, Vec::new()))
            .await
            .unwrap();
        assert_eq!(replied.text, DIAGRAM);
        assert_eq!(replied.place.as_deref(), Some(person::DM));
        assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")));
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
    }

    #[tokio::test]
    async fn a_build_failure_the_compile_gate_stated_is_told_with_the_reply() {
        let notice = "The build still fails: cargo check found 2 errors.";
        let gated = RunResult {
            response: format!("Fixed the parser.\n\n{notice}"),
            gate_notice: Some(notice.into()),
            ..closing("Fixed the parser.", Vec::new())
        };
        assert_eq!(
            replied(gated).await,
            Some(format!("Fixed the parser.\n\n{notice}"))
        );
    }

    #[tokio::test]
    async fn a_build_failure_the_compile_gate_stated_is_told_after_words_told_already() {
        let notice = "The build still fails: cargo check found 2 errors.";
        let said = "Fixed the parser.";
        for (told, why) in [
            (json!({ "text": said, "done": true }), "answered"),
            (json!({ "text": said }), "the same words"),
        ] {
            let gated = RunResult {
                response: format!("{said}\n\n{notice}"),
                gate_notice: Some(notice.into()),
                ..closing(said, vec![tell(told)])
            };
            assert_eq!(replied(gated).await.as_deref(), Some(notice), "{why}");
        }
    }

    #[tokio::test]
    async fn a_build_failure_after_words_told_waits_for_the_words_still_unanswered() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        let notice = "The build still fails: cargo check found 2 errors.";
        let said = "Fixed the parser.";
        let gated = RunResult {
            response: format!("{said}\n\n{notice}"),
            gate_notice: Some(notice.into()),
            ..closing(said, vec![tell(json!({ "text": said, "done": true }))])
        };
        assert_eq!(
            reply(store.as_ref(), &c, &turn, &gated).await,
            None,
            "the turn given their thread's words tells it"
        );
    }

    #[tokio::test]
    async fn the_answer_after_saying_it_is_on_it_is_the_reply_however_short() {
        let on_it = || tell(json!({ "text": "On it." }));
        for answer in ["No.", "42", "Up.", "It has."] {
            assert_eq!(
                replied(closing(answer, vec![on_it()])).await.as_deref(),
                Some(answer)
            );
        }
        let checking = tell(json!({ "text": "On it, checking whether PR 12 is merged." }));
        assert_eq!(
            replied(closing("PR 12 is merged.", vec![checking]))
                .await
                .as_deref(),
            Some("PR 12 is merged."),
            "its words in the tell are no answer"
        );
        let grouped = format!("Grouped by state:\n\n{TABLE}");
        let on_it = tell(json!({ "text": "On it, checking the board." }));
        assert_eq!(replied(closing(&grouped, vec![on_it])).await, Some(grouped));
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
    async fn an_answer_already_told_is_never_delivered_twice_nor_a_pointer_after_it() {
        let full = tell(json!({ "text": DIAGRAM, "done": true }));
        assert_eq!(replied(closing(DIAGRAM, vec![full.clone()])).await, None);
        assert_eq!(replied(closing("Sent above.", vec![full])).await, None);
        let finished = tell(json!({ "text": "It's merged.", "done": true }));
        let recap = "Recap: I merged PR 12 after its checks went green.";
        assert_eq!(replied(closing(recap, vec![finished])).await, None);
        let unfinished = tell(json!({ "text": format!("Drawn for you.\n\n{DIAGRAM}") }));
        assert_eq!(
            replied(closing(DIAGRAM, vec![unfinished.clone()])).await,
            None,
            "the block it carried"
        );
        let short = tell(json!({ "text": "All three are green." }));
        assert_eq!(
            replied(closing("All three  are\ngreen. ", vec![short])).await,
            None,
            "the same words"
        );
        let unfinished = tell(json!({ "text": "Checking the logs now." }));
        assert_eq!(
            replied(closing("See above.", vec![unfinished.clone()])).await,
            None,
            "words only pointing back to what was told"
        );
        let footer = "\n\n_Grounded in: the deploy log, PR 12._";
        let footed = RunResult {
            response: format!("See above.{footer}"),
            footer: footer.into(),
            ..closing("See above.", vec![unfinished])
        };
        assert_eq!(
            replied(footed).await,
            None,
            "judged on the agent's words, not the hub's footer after them"
        );
    }

    #[tokio::test]
    async fn closing_words_in_a_report_of_other_work_are_still_the_reply() {
        let report = tell(json!({
            "text": "A session you started finished: Merged.",
            "kind": "finished",
        }));
        assert_eq!(
            replied(closing("Merged.", vec![report])).await.as_deref(),
            Some("Merged.")
        );
    }

    #[tokio::test]
    async fn a_reaction_answers_only_the_words_it_reacted_to() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let reacted = "Reacted 👍: it needed no answer.";
        asks::answered(store.as_ref(), &c, "dm:m2", reacted)
            .await
            .unwrap();
        let left = closing("The first: both PRs are green.", Vec::new());
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")));
        asks::answered(store.as_ref(), &c, "dm:m1", reacted)
            .await
            .unwrap();
        let noted = closing("Noted.", Vec::new());
        assert_eq!(reply(store.as_ref(), &c, &turn, &noted).await, None);
    }

    #[tokio::test]
    async fn a_reply_finishes_only_the_asks_said_where_it_goes() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        let left = closing(
            "Both PRs are green, and the release is at five.",
            Vec::new(),
        );
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some("p-1"));
        assert_eq!(
            replied.finished,
            Some(ask_of(&c, "thread:p-1:m2")),
            "their DM's words stay open, so the turn closes unanswered"
        );
        assert_eq!(
            replied.answers,
            [ask_of(&c, "dm:m1"), ask_of(&c, "thread:p-1:m2")]
        );
    }

    #[tokio::test]
    async fn one_reply_to_several_of_their_messages_finishes_none_of_them() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let left = closing(
            "Both are done: renamed, and its timeout bumped.",
            Vec::new(),
        );
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1"), ask_of(&c, "dm:m2")]);
        assert!(
            replied.finished.is_none(),
            "one answer never closes another: {replied:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_to_several_of_their_messages_finishes_none_though_the_others_wait() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let waiting = store.item(ask_of(&c, "dm:m2")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                waits_on: Some("the deploy".into()),
                ..waiting
            })
            .await
            .unwrap();
        let left = closing(
            "Renamed; its timeout goes up once the deploy is out.",
            Vec::new(),
        );
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1"), ask_of(&c, "dm:m2")]);
        assert!(
            replied.finished.is_none(),
            "it can't tell which it answered: {replied:?}"
        );
    }

    #[tokio::test]
    async fn a_turn_that_left_work_going_on_finishes_nothing() {
        for (tool, input) in [
            (crate::desk_crew::ASK, json!({ "question": "Which env?" })),
            (
                super::super::tools::START,
                json!({ "goal": "Fix the flaky login test" }),
            ),
            (super::super::watch::WATCH, json!({ "minutes": 30 })),
            (
                super::super::watch::WATCH,
                json!({ "action": "start", "minutes": 30 }),
            ),
            (
                SEND,
                json!({ "session_id": "s-1", "message": "Rerun the suite." }),
            ),
            (
                SEND,
                json!({ "session_id": "s-1", "kind": "tell", "message": "Rerun it." }),
            ),
            (
                SEND,
                json!({ "session_id": "s-1", "kind": "ask", "message": "Is it green?" }),
            ),
        ] {
            let (store, c, turn) = heard(&["dm:m1"]).await;
            let answer = "The login test is fixed and the suite is green.";
            let left = closing(answer, vec![tool_call(tool, input.clone(), true)]);
            let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
            assert_eq!(replied.text, answer);
            assert!(replied.finished.is_none(), "{tool}: {replied:?}");
            let refused = closing(answer, vec![tool_call(tool, input, false)]);
            let replied = reply(store.as_ref(), &c, &turn, &refused).await.unwrap();
            assert_eq!(
                replied.finished,
                Some(ask_of(&c, "dm:m1")),
                "{tool} that failed leaves nothing going on"
            );
        }
    }

    #[tokio::test]
    async fn a_card_settled_or_listed_leaves_nothing_going_on() {
        for action in ["settle", "open"] {
            let (store, c, turn) = heard(&["dm:m1"]).await;
            let card = json!({ "action": action, "id": "i-1" });
            let left = closing(
                "Settled.",
                vec![tool_call(crate::desk_crew::ASK, card, true)],
            );
            let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
            assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")), "{action}");
        }
    }

    #[tokio::test]
    async fn a_watch_listed_or_ended_leaves_nothing_going_on() {
        for (tool, input) in [
            (super::super::watch::WATCH, json!({ "action": "list" })),
            (
                super::super::watch::WATCH,
                json!({ "action": "end", "watch_id": "w-1" }),
            ),
        ] {
            let (store, c, turn) = heard(&["dm:m1"]).await;
            let left = closing(
                "PR 12 is green.",
                vec![tool_call(tool, input.clone(), true)],
            );
            let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
            assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")), "{input}");
        }
    }

    /// The turn given to answer for one that left the person's words
    /// unanswered says what is still to do, so its reply finishes nothing.
    #[tokio::test]
    async fn a_reply_answering_for_a_turn_that_left_it_unanswered_finishes_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let again = BossTurn::answering_for("t:2".into(), &turn, vec!["dm:m1".into()]);
        let left = closing(
            "The export is fixed; the import is still to do.",
            Vec::new(),
        );
        let replied = reply(store.as_ref(), &c, &again, &left).await.unwrap();
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
        assert_eq!(replied.finished, None, "{replied:?}");
    }

    /// "On it.", the ask marked done with crew.work, then the answer: the
    /// work list closing it told the person nothing, so the answer is the
    /// reply.
    #[tokio::test]
    async fn the_answer_after_on_it_and_crew_work_done_reaches_the_person() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let on_it = tell(json!({ "text": "On it." }));
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: crate::boss::store::ItemState::Done,
                evidence: Some("PR 12 merged".into()),
                done_at: Some(chrono::Utc::now()),
                ..ask
            })
            .await
            .unwrap();
        let work_done = tool_call(
            work::NAME,
            json!({ "action": "done", "id": "x", "evidence": "PR 12 merged" }),
            true,
        );
        let left = closing("PR 12 is merged.", vec![on_it, work_done]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "PR 12 is merged.");
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
        assert_eq!(replied.finished, None, "closed already");
    }

    /// The hub's refusal of a turn (its budget, no route) is told the
    /// person as a notice, answering and finishing nothing.
    #[tokio::test]
    async fn a_turn_the_hub_refused_tells_its_notice_and_finishes_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let refused = "Your daily budget is spent; this agent answers again tomorrow.";
        let left = crate::serve::notice_only(refused.into());
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, refused);
        assert!(replied.answers.is_empty(), "{replied:?}");
        assert_eq!(replied.finished, None);
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        assert!(ask.state.is_open(), "the ask is still to do");
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let mixed = BossTurn::new("t:2".into(), &[said_in("dm:m1"), turn_ended()]);
        assert_eq!(
            mixed.closing(store.as_ref(), &c, &left).await,
            crate::boss::closing::Closing::Answered,
            "its notice told them: no turn after it is refused again"
        );
        let (store, c, _) = heard(&[]).await;
        let none = BossTurn::new("t:1".into(), &[]);
        assert_eq!(
            reply(store.as_ref(), &c, &none, &left).await,
            None,
            "a turn that heard no one tells no one"
        );
    }

    /// A compile gate's notice alone, the agent's words empty, answers no one:
    /// their words are left to the turn after it, unless tells answered them.
    #[tokio::test]
    async fn a_build_failure_alone_is_no_reply_to_words_no_tell_answered() {
        let notice = "The build still fails: cargo check found 2 errors.";
        let gated = |calls| RunResult {
            response: notice.into(),
            gate_notice: Some(notice.into()),
            ..closing("", calls)
        };
        let (store, c, turn) = heard(&["dm:m1"]).await;
        assert_eq!(
            reply(store.as_ref(), &c, &turn, &gated(Vec::new())).await,
            None
        );
        assert_eq!(
            turn.closing(store.as_ref(), &c, &gated(Vec::new())).await,
            crate::boss::closing::Closing::Unanswered(vec!["dm:m1".into()])
        );
        let answered = gated(vec![tell(
            json!({ "text": "Fixed the parser.", "done": true }),
        )]);
        let told = reply(store.as_ref(), &c, &turn, &answered).await.unwrap();
        assert_eq!(told.text, notice, "told after the words that answered them");
        assert!(
            told.answers.is_empty() && told.finished.is_none(),
            "{told:?}"
        );
    }

    /// In a round beside other notices, a tell that reached the person is
    /// answer enough while their ask says it goes on: it waits on something.
    #[tokio::test]
    async fn a_mixed_round_s_progress_tell_answers_the_person_while_their_ask_goes_on() {
        let on_it = || tell(json!({ "text": "On it." }));
        let (store, c, turn) = mixed().await;
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                waits_on: Some("the deploy".into()),
                ..ask
            })
            .await
            .unwrap();
        let waiting = closing("Session s-9 is idle.", vec![on_it()]);
        assert_eq!(
            turn.closing(store.as_ref(), &c, &waiting).await,
            crate::boss::closing::Closing::Answered
        );
        let (store, c, turn) = mixed().await;
        assert_eq!(
            turn.closing(store.as_ref(), &c, &waiting).await,
            crate::boss::closing::Closing::Unanswered(vec!["dm:m1".into()]),
            "nothing goes on, so it is still owed what it found"
        );
    }

    /// Of two of the person's words beside another notice, the turn after
    /// one that left the first unanswered is told only what reached the
    /// first without finishing it: never the answer that finished the
    /// second.
    #[tokio::test]
    async fn what_a_turn_told_the_person_is_quoted_only_for_the_words_it_left_open() {
        let given = [said_in("dm:m1"), said_in("dm:m2"), turn_ended()];
        let (store, c) = asked(&given).await;
        let turn = BossTurn::new("t:1".into(), &given);
        let still = ["dm:m1".to_string()];
        let finished = tell(json!({
            "text": "PR 12 is merged.",
            "done": true,
            "ask": work::handle(ask_of(&c, "dm:m2")),
        }));
        let left = closing("Session s-9 is idle.", vec![finished.clone()]);
        assert_eq!(stood(store.as_ref(), &c, &turn, &left, &still).await, None);
        let second = tell(json!({
            "text": "Still checking PR 12.",
            "ask": work::handle(ask_of(&c, "dm:m2")),
        }));
        let left = closing("Session s-9 is idle.", vec![second.clone()]);
        assert_eq!(
            stood(store.as_ref(), &c, &turn, &left, &still).await,
            None,
            "a word of the second words alone"
        );
        let first = tell(json!({
            "text": "Looking into the export.",
            "ask": work::handle(ask_of(&c, "dm:m1")),
        }));
        let left = closing("Session s-9 is idle.", vec![first, finished]);
        assert_eq!(
            stood(store.as_ref(), &c, &turn, &left, &still)
                .await
                .as_deref(),
            Some("Looking into the export.")
        );
        let both = ["dm:m1".to_string(), "dm:m2".to_string()];
        let left = closing("Session s-9 is idle.", vec![second.clone()]);
        assert_eq!(
            stood(store.as_ref(), &c, &turn, &left, &both).await,
            None,
            "a word of one of the words still owed is no word of both"
        );
        for ask in [
            json!([
                work::handle(ask_of(&c, "dm:m1")),
                work::handle(ask_of(&c, "dm:m2"))
            ]),
            Value::Null,
        ] {
            let of_both = tell(json!({ "text": "Checking both now.", "ask": ask.clone() }));
            let left = closing("Session s-9 is idle.", vec![second.clone(), of_both]);
            assert_eq!(
                stood(store.as_ref(), &c, &turn, &left, &both)
                    .await
                    .as_deref(),
                Some("Checking both now."),
                "{ask}"
            );
        }
    }

    /// A build failure the compile gate stated reaches the person once
    /// nothing is left owed: here a tell said where it stands on their words,
    /// their request waiting on something.
    #[tokio::test]
    async fn a_build_failure_reaches_the_person_once_their_waiting_words_were_told_where_they_stand(
    ) {
        let (store, c, turn) = mixed().await;
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                waits_on: Some("the deploy".into()),
                ..ask
            })
            .await
            .unwrap();
        let notice = "The build still fails: cargo check found 2 errors.";
        let left = RunResult {
            response: format!("Session s-9 is idle.\n\n{notice}"),
            gate_notice: Some(notice.into()),
            ..closing(
                "Session s-9 is idle.",
                vec![tell(json!({ "text": "Waiting on the deploy." }))],
            )
        };
        let told = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(told.text, notice);
        assert!(
            told.answers.is_empty() && told.finished.is_none(),
            "{told:?}"
        );
    }

    /// A plan started, or a session resumed or restarted, leaves work going
    /// on; one stopped does not.
    #[tokio::test]
    async fn a_plan_started_or_a_session_resumed_leaves_work_going_on() {
        for (tool, input, going) in [
            (
                PLAN,
                json!({ "action": "propose", "start_now": { "person_said": "run it" } }),
                true,
            ),
            (PLAN, json!({ "action": "propose" }), false),
            (
                CONTROL,
                json!({ "action": "resume", "session_id": "s-1" }),
                true,
            ),
            (
                CONTROL,
                json!({ "action": "restart", "session_id": "s-1" }),
                true,
            ),
            (
                CONTROL,
                json!({ "action": "stop", "session_id": "s-1" }),
                false,
            ),
        ] {
            assert_eq!(
                goes_on(&tool_call(tool, input.clone(), true)),
                going,
                "{input}"
            );
        }
    }

    /// "On it.", then work sent to the session of the other notice, the
    /// answer left in the closing words: that work says nothing of their
    /// ask, which is still owed the answer.
    #[tokio::test]
    async fn a_mixed_round_s_work_for_another_notice_leaves_the_person_owed() {
        let (store, c, turn) = mixed().await;
        let left = closing(
            "PR 12 is merged. Told s-9 to rerun its suite.",
            vec![
                tell(json!({ "text": "On it." })),
                tool_call(
                    SEND,
                    json!({ "session_id": "s-9", "message": "Rerun the suite." }),
                    true,
                ),
            ],
        );
        assert_eq!(
            turn.closing(store.as_ref(), &c, &left).await,
            crate::boss::closing::Closing::Unanswered(vec!["dm:m1".into()])
        );
    }

    /// "On it.", then the ask marked done with crew.work in a round beside
    /// other notices: nothing goes on, so the person is still owed what it
    /// found, which the turn after it says.
    #[tokio::test]
    async fn a_mixed_round_s_on_it_then_crew_work_done_still_owes_the_answer() {
        let (store, c, turn) = mixed().await;
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: crate::boss::store::ItemState::Done,
                evidence: Some("PR 12 merged".into()),
                done_at: Some(chrono::Utc::now()),
                ..ask
            })
            .await
            .unwrap();
        let left = closing(
            "Session s-9 is idle.",
            vec![
                tell(json!({ "text": "On it." })),
                tool_call(
                    work::NAME,
                    json!({ "action": "done", "id": "x", "evidence": "PR 12 merged" }),
                    true,
                ),
            ],
        );
        assert_eq!(
            turn.closing(store.as_ref(), &c, &left).await,
            crate::boss::closing::Closing::Unanswered(vec!["dm:m1".into()])
        );
    }

    /// A reply is posted under an id of the words it heard and its own: the
    /// same answer once however often it is given, a different one apart.
    #[tokio::test]
    async fn a_reply_s_id_is_of_the_words_it_heard_and_its_own() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let id = |words: &'static str| {
            let (store, c, turn) = (store.clone(), c.clone(), turn.clone());
            async move {
                reply(store.as_ref(), &c, &turn, &closing(words, Vec::new()))
                    .await
                    .unwrap()
                    .id
            }
        };
        let first = id("Billing is done.").await;
        assert_eq!(id("Billing  is\ndone.").await, first, "the same words");
        assert_ne!(id("Billing and auth are done.").await, first);
    }

    #[tokio::test]
    async fn a_block_told_again_answers_only_the_words_still_open() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        let reacted = "Reacted 👍: it needed no answer.";
        asks::answered(store.as_ref(), &c, "thread:p-1:m2", reacted)
            .await
            .unwrap();
        let shown = tell(json!({ "text": "Drawn.", "done": true, "thread": "dm" }));
        let left = closing(DIAGRAM, vec![shown.clone()]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some(person::DM));
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
        asks::answered(store.as_ref(), &c, "dm:m1", reacted)
            .await
            .unwrap();
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, DIAGRAM, "the block no tell carried");
        assert_eq!(
            replied.place.as_deref(),
            Some("p-1"),
            "where they wrote last"
        );
        assert!(
            replied.answers.is_empty(),
            "a reply never lost leaves what was answered alone: {replied:?}"
        );
        assert!(replied.finished.is_none());
    }

    #[tokio::test]
    async fn a_tell_to_one_thread_answers_none_of_the_words_said_elsewhere() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        let there = tell(json!({ "text": "Yes, merged.", "thread": "p-1", "done": true }));
        let left = closing("And the release is at five.", vec![there]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some(person::DM));
        assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
        assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")));
    }

    /// A tell that reached the person in `thread` of their DM, or the DM,
    /// naming neither.
    fn told_in(text: &str, done: bool, thread: Option<&str>) -> ToolInvocation {
        ToolInvocation {
            output: json!({
                "told": "Told the person.",
                (person::LANDED): thread.unwrap_or(person::DM),
            }),
            ..tell(json!({ "text": text, "done": done }))
        }
    }

    #[tokio::test]
    async fn a_tell_naming_no_thread_answers_only_the_words_said_where_it_reached_them() {
        let on_it = told_in("On it.", false, Some("p-1"));
        let answer = told_in("Yes, merged.", true, Some("p-1"));
        for calls in [vec![answer.clone()], vec![on_it, answer]] {
            let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
            let left = closing("And the release is at five.", calls);
            let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
            assert_eq!(replied.place.as_deref(), Some(person::DM));
            assert_eq!(replied.answers, [ask_of(&c, "dm:m1")]);
            assert_eq!(replied.finished, Some(ask_of(&c, "dm:m1")));
        }
        let (store, c, turn) = heard(&["thread:p-1:m1", "dm:m2"]).await;
        let in_dm = told_in("Yes, merged.", true, None);
        let left = closing("And the release is at five.", vec![in_dm]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some("p-1"));
        assert_eq!(replied.answers, [ask_of(&c, "thread:p-1:m1")]);
    }

    #[tokio::test]
    async fn work_held_as_waiting_on_something_is_not_finished_by_the_reply() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let ask = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                waits_on: Some("the deploy".into()),
                ..ask
            })
            .await
            .unwrap();
        for later in [
            "I'll check the release once the deploy is out.",
            "If you want, I'll also draw the auth flow.",
        ] {
            let replied = reply(store.as_ref(), &c, &turn, &closing(later, Vec::new()))
                .await
                .unwrap();
            assert_eq!(replied.text, later);
            assert!(replied.finished.is_none(), "{later}");
        }
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let offer = "Done. If you want, I'll also draw the auth flow.";
        let replied = reply(store.as_ref(), &c, &turn, &closing(offer, Vec::new()))
            .await
            .unwrap();
        assert_eq!(
            replied.finished,
            Some(ask_of(&c, "dm:m1")),
            "nothing held: the reply closes it"
        );
    }

    #[tokio::test]
    async fn a_turn_stopped_for_an_approval_finishes_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let routed = ToolInvocation {
            output: json!({ "approval_request_id": "req-1", "status": "pending" }),
            ..tool_call("github.merge", json!({ "pr": 12 }), true)
        };
        let left = closing("Asked Sam to approve the merge.", vec![routed]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "Asked Sam to approve the merge.");
        assert!(replied.finished.is_none(), "it waits on the approver");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_that_couldn_t_be_delivered_leaves_only_its_asks_unreplied() {
        let (store, c, turn) = heard(&["dm:m1", "thread:p-1:m2"]).await;
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let worked = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: crate::boss::store::ItemState::Done,
                evidence: Some("PR 12 merged".into()),
                done_at: Some(chrono::Utc::now()),
                ..worked
            })
            .await
            .unwrap();
        let there = tell(json!({ "text": "Yes, merged.", "thread": "p-1", "done": true }));
        let left = closing("Both PRs are green.", vec![there]);
        assert!(
            deliver(&Teller::Crew(Weak::new()), store.as_ref(), &c, &turn, &left)
                .await
                .is_none()
        );
        let ask = |key: &'static str| {
            let (store, id) = (Arc::clone(&store), ask_of(&c, key));
            async move { store.item(id).await.unwrap().unwrap() }
        };
        let dm = ask("dm:m1").await;
        assert!(
            asks::unreplied(&dm),
            "never told, it is open and owed though crew.work closed it: {dm:?}"
        );
        let thread = ask("thread:p-1:m2").await;
        assert!(
            !asks::unreplied(&thread),
            "what a tell answered isn't answered again: {thread:?}"
        );
        assert_eq!(
            turn.closing(store.as_ref(), &c, &left).await,
            crate::boss::closing::Closing::Unanswered(vec!["dm:m1".into()])
        );
    }

    /// An undelivered reply leaves owed what crew.work closed, never what a
    /// reaction answered whole meanwhile.
    #[tokio::test]
    async fn an_undelivered_reply_reopens_only_what_nothing_answered_whole() {
        let (store, c, _) = heard(&["dm:m1", "dm:m2"]).await;
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let worked = store.item(ask_of(&c, "dm:m1")).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: crate::boss::store::ItemState::Done,
                evidence: Some("PR 12 merged".into()),
                done_at: Some(chrono::Utc::now()),
                ..worked
            })
            .await
            .unwrap();
        asks::answered(store.as_ref(), &c, "dm:m2", &asks::reacted("👍"))
            .await
            .unwrap();
        let both = [ask_of(&c, "dm:m1"), ask_of(&c, "dm:m2")];
        left_owed(store.as_ref(), &c, &both).await.unwrap();
        let worked = store.item(both[0]).await.unwrap().unwrap();
        assert!(asks::unreplied(&worked), "{worked:?}");
        let reacted = store.item(both[1]).await.unwrap().unwrap();
        assert_eq!(reacted.state, crate::boss::store::ItemState::Done);
        assert!(reacted.replied_at.is_some(), "{reacted:?}");
    }

    #[tokio::test]
    async fn a_tell_their_settings_held_said_nothing() {
        let held = ToolInvocation {
            output: json!({ "unsent": "Held for the roundup at five." }),
            ..tell(json!({ "text": DIAGRAM, "done": true }))
        };
        assert_eq!(
            replied(closing("All three are green.", vec![held]))
                .await
                .as_deref(),
            Some("All three are green.")
        );
    }

    #[tokio::test]
    async fn a_block_no_tell_carried_is_delivered_though_a_tell_answered() {
        let pointer = tell(json!({
            "text": "Here's the diagram you asked for, with every step of the release.",
            "done": true,
        }));
        assert_eq!(
            replied(closing(DIAGRAM, vec![pointer])).await.as_deref(),
            Some(DIAGRAM)
        );
        let first = tell(json!({ "text": DIAGRAM, "done": true }));
        let corrected = DIAGRAM.replace("B[Ship]", "B[Release]");
        assert_eq!(
            replied(closing(&corrected, vec![first])).await,
            Some(corrected),
            "a diagram of the same kind but other content"
        );
    }

    #[tokio::test]
    async fn a_block_in_a_report_answers_no_prose_reply() {
        let report = tell(json!({ "text": TABLE, "kind": "progress" }));
        assert_eq!(
            replied(closing("All three are green.", vec![report]))
                .await
                .as_deref(),
            Some("All three are green.")
        );
    }

    #[tokio::test]
    async fn a_tell_that_failed_or_reports_other_work_answers_nothing() {
        let green = "All three are green.";
        let failed = tool_call(TELL, json!({ "text": DIAGRAM, "done": true }), false);
        assert_eq!(
            replied(closing(green, vec![failed])).await.as_deref(),
            Some(green)
        );
        for kind in ["progress", "finished"] {
            let report = tell(json!({
                "text": "A session you started finished its migration.",
                "kind": kind,
            }));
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
        assert!(replied.finished.is_none(), "it goes on: {replied:?}");
    }

    #[tokio::test]
    async fn closing_words_that_only_hold_the_person_off_finish_nothing() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        let holding = closing("Checking now, then I'll let you know.", Vec::new());
        let held = reply(store.as_ref(), &c, &turn, &holding).await.unwrap();
        assert_eq!(held.finished, None);
        let answered = reply(store.as_ref(), &c, &turn, &closing(DIAGRAM, Vec::new()))
            .await
            .unwrap();
        assert_eq!(answered.finished, Some(ask_of(&c, "dm:m1")));
    }

    /// A turn that replied to the person and left a session at work leaves
    /// their ask waiting on it, so it isn't given back while it runs; one
    /// that left none at work leaves it as it was, and an ask the turn
    /// never heard is let be.
    #[tokio::test]
    async fn a_reply_that_left_a_session_at_work_leaves_its_ask_waiting_on_it() {
        let (store, c, turn) = heard(&["dm:m1"]).await;
        asks::track(store.as_ref(), &c, &[said_in("dm:m9")])
            .await
            .unwrap();
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let (kept, id) = (&store, ask_of(&c, "dm:m1"));
        let ask = move || async move { kept.item(id).await.unwrap().unwrap() };
        left_waiting(store.as_ref(), &c, &turn, &closing("On it.", Vec::new())).await;
        assert_eq!(ask().await.waits_on, None, "nothing left at work");

        let sent = tool_call(
            SEND,
            json!({ "session_id": "s-1", "message": "Rerun the nightly build." }),
            true,
        );
        left_waiting(
            store.as_ref(),
            &c,
            &turn,
            &closing("Rerunning it now.", vec![sent]),
        )
        .await;
        let waiting = ask().await;
        assert!(
            waiting
                .waits_on
                .as_deref()
                .is_some_and(|w| w.ends_with("s-1")),
            "{waiting:?}"
        );
        assert!(waiting.due_at.is_some() && waiting.carry_at.is_none());
        let unheard = store.item(ask_of(&c, "dm:m9")).await.unwrap().unwrap();
        assert_eq!(unheard.waits_on, None, "never heard by the turn: let be");
    }

    /// A store whose person's ask, replied to by a turn that left a session
    /// at work, was released as a turn heard that session's turn end: the
    /// ask, the session and what was released.
    async fn work_ended_for_a_reply() -> (
        Arc<dyn BossStore>,
        Conversation,
        Uuid,
        Uuid,
        Vec<asks::Released>,
    ) {
        let (store, c, _) = heard(&["dm:m1"]).await;
        let id = ask_of(&c, "dm:m1");
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        let session = Uuid::new_v4();
        asks::wait_on_work(store.as_ref(), &[id], &[session.to_string()])
            .await
            .unwrap();
        let end = Notice {
            notice: NewNotice {
                kind: NoticeKind::TurnEnd,
                about: Some(format!("session:{session}")),
                dedupe: format!("turn_end:{session}:{}", Uuid::new_v4()),
                ..said_in("unused").notice
            },
            ..said_in("unused")
        };
        let released = asks::work_ended(store.as_ref(), &c, &[end]).await.unwrap();
        assert_eq!(released.len(), 1);
        (store, c, id, session, released)
    }

    /// DW-1302 §7.2: a turn that heard a request's work end and set that
    /// session going again leaves the request waiting on it, though it told
    /// the person of a problem with it: what that work comes to is still
    /// owed. Work set going in another session leaves it to be settled.
    #[tokio::test]
    async fn a_request_whose_work_is_set_going_again_waits_on_it_again() {
        let (store, c, id, session, released) = work_ended_for_a_reply().await;
        let left = |to: Uuid| {
            closing(
                "Rerunning it.",
                vec![
                    tell(json!({
                        "text": "The nightly build failed on a flaky test.",
                        "about": session.to_string(),
                        "kind": "problem",
                    })),
                    tool_call(
                        SEND,
                        json!({ "session_id": to.to_string(), "message": "Rerun it." }),
                        true,
                    ),
                ],
            )
        };
        let elsewhere = BossTurn::new("t:2".into(), &[]);
        elsewhere.released(released.clone());
        let other = left(Uuid::new_v4());
        answered_released(store.as_ref(), &c, &elsewhere, &other, None).await;
        left_waiting(store.as_ref(), &c, &elsewhere, &other).await;
        let ask = store.item(id).await.unwrap().unwrap();
        assert_eq!(ask.waits_on, None, "another session's work: settled");

        let again = BossTurn::new("t:3".into(), &[]);
        again.released(released);
        let rerun = left(session);
        answered_released(store.as_ref(), &c, &again, &rerun, None).await;
        left_waiting(store.as_ref(), &c, &again, &rerun).await;
        let ask = store.item(id).await.unwrap().unwrap();
        assert!(
            ask.state.is_open()
                && ask
                    .waits_on
                    .as_deref()
                    .is_some_and(|w| w.ends_with(&session.to_string()))
                && ask.carry_at.is_none(),
            "{ask:?}"
        );
        assert!(asks::settle(store.as_ref(), &c, &again.released_asks())
            .await
            .unwrap()
            .is_empty());
    }

    /// DW-1302 §7.2: of the words a turn that heard a request's work end
    /// told the person, only those that answer that request settle it: its
    /// reply to it, or a tell naming it, or about it or the session it
    /// waited on, however named, that says how the work came out. Any other
    /// word, a word of progress, one that only holds them off, or one about
    /// another session leaves it owed its answer.
    #[tokio::test]
    async fn only_words_that_answer_a_request_whose_work_ended_settle_it() {
        let (store, c, id, session, released) = work_ended_for_a_reply().await;
        let answers = |calls: Vec<ToolInvocation>, told: Option<Reply>| {
            let (store, c, released) = (&store, &c, released.clone());
            async move {
                let turn = BossTurn::new("t:2".into(), &[]);
                turn.released(released);
                let left = closing("", calls);
                answered_released(store.as_ref(), c, &turn, &left, told.as_ref()).await;
                turn.released_asks().iter().all(|r| r.answered)
            }
        };
        let green = "The nightly build finished green.";
        let about_it = format!("machine/{}", session.to_string().to_uppercase());
        assert!(
            !answers(vec![tell(json!({ "text": green }))], None).await,
            "any word"
        );
        assert!(
            answers(
                vec![tell(json!({ "text": green, "about": about_it }))],
                None
            )
            .await,
            "about its session, however named"
        );
        assert!(
            answers(
                vec![tell(
                    json!({ "text": green, "about": about_it, "kind": "finished" })
                )],
                None
            )
            .await,
            "a report of its work finished"
        );
        assert!(
            answers(
                vec![tell(json!({ "text": green, "ask": work::handle(id) }))],
                None
            )
            .await,
            "naming it"
        );
        assert!(
            answers(
                vec![tell(json!({ "text": green, "about": work::handle(id) }))],
                None
            )
            .await,
            "about it"
        );
        assert!(
            !answers(
                vec![tell(
                    json!({ "text": green, "about": about_it, "kind": "progress" })
                )],
                None
            )
            .await,
            "progress"
        );
        assert!(
            !answers(
                vec![tell(json!({ "text": "On it.", "about": about_it }))],
                None
            )
            .await,
            "a word that only holds them off"
        );
        assert!(
            !answers(
                vec![tell(
                    json!({ "text": green, "about": Uuid::new_v4().to_string() })
                )],
                None
            )
            .await,
            "about another session"
        );
        let reply = |answers: Vec<Uuid>| Reply {
            text: green.into(),
            place: None,
            finished: None,
            answers,
            heard: String::new(),
            id: String::new(),
            regiven: false,
        };
        assert!(
            answers(Vec::new(), Some(reply(vec![id]))).await,
            "its reply"
        );
        assert!(
            !answers(Vec::new(), Some(reply(vec![Uuid::new_v4()]))).await,
            "a reply to other words"
        );
    }

    #[test]
    fn the_sessions_left_at_work_are_named_as_their_ends_name_them() {
        let [sent, asked_of, resumed, started, unnamed] = [(); 5].map(|_| Uuid::new_v4());
        let call = |tool: &str, input: Value, output: Value| ToolInvocation {
            output,
            ..tool_call(tool, input, true)
        };
        let calls = vec![
            call(
                SEND,
                json!({ "session_id": format!("claude/{}", sent.to_string().to_uppercase()), "message": "Rerun it." }),
                Value::Null,
            ),
            call(
                SEND,
                json!({ "session_id": "the build", "kind": "ask", "message": "Which branch?" }),
                json!({ "session_id": format!("machine/{asked_of}"), "id": "q-1" }),
            ),
            call(
                SEND,
                json!({ "session_id": unnamed.to_string(), "message": "Go on." }),
                json!({ "session_id": null }),
            ),
            call(
                CONTROL,
                json!({ "session_id": resumed.simple().to_string(), "action": "resume" }),
                Value::Null,
            ),
            call(
                CONTROL,
                json!({ "session_id": Uuid::new_v4().to_string(), "action": "stop" }),
                Value::Null,
            ),
            call(
                crate::boss::tools::START,
                json!({}),
                json!({ "id": format!(" {started} ") }),
            ),
        ];
        let mut named: Vec<String> = [sent, asked_of, resumed, started, unnamed]
            .iter()
            .map(Uuid::to_string)
            .collect();
        named.sort();
        assert_eq!(left_at_work(&closing("On it.", calls)), named);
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
        let first = tell(json!({
            "text": "Billing is done and auth is still open, both checked just now.",
            "done": true,
        }));
        let left = RunResult {
            tool_invocations: vec![first],
            ..result("And the epics: two open.", &["boss:t:1:1"])
        };
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "And the epics: two open.");
        assert_eq!(replied.finished, Some(ask_of(&c, "dm:m2")));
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
        let helped = ask_of(&c, "dm:m1");
        assert!(store.hand(helped, helper("row-1").await).await.unwrap());
        let on_it = tell(json!({ "text": "On it.", "ask": work::handle(helped) }));
        let left = closing("The other one: both PRs are green.", vec![on_it.clone()]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.place.as_deref(), Some("p-1"));
        assert_eq!(replied.finished, Some(ask_of(&c, "thread:p-1:m2")));
        let other = ask_of(&c, "thread:p-1:m2");
        assert!(store.hand(other, helper("row-2").await).await.unwrap());
        let handed = closing("Handed both to helpers.", vec![on_it]);
        assert_eq!(reply(store.as_ref(), &c, &turn, &handed).await, None);
    }

    #[tokio::test]
    async fn a_tell_that_finishes_one_named_ask_leaves_the_other_to_the_reply() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let first = tell(json!({
            "text": "Yes, it's merged.",
            "done": true,
            "ask": [work::handle(ask_of(&c, "dm:m1"))],
        }));
        let left = closing("And the release goes out at five.", vec![first]);
        let replied = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        assert_eq!(replied.text, "And the release goes out at five.");
        assert_eq!(replied.finished, Some(ask_of(&c, "dm:m2")));
    }

    #[tokio::test]
    async fn a_reply_is_posted_under_the_id_of_the_words_heard_whichever_turn_gives_them() {
        let (store, c, turn) = heard(&["dm:m1", "dm:m2"]).await;
        let left = closing(DIAGRAM, Vec::new());
        let once = reply(store.as_ref(), &c, &turn, &left).await.unwrap();
        let other = BossTurn::new("t:3".into(), &[said_in("dm:m1")]);
        let next = reply(store.as_ref(), &c, &other, &left).await.unwrap();
        assert_ne!(once.id, next.id, "a reply to other words posts its own");
        let lost = BossTurn::new("t:2".into(), &[said_in("dm:m2"), said_in("dm:m1")]);
        let again = reply(store.as_ref(), &c, &lost, &left).await.unwrap();
        assert_eq!(
            once.id, again.id,
            "their words given again after a lost turn"
        );
        asks::answered(store.as_ref(), &c, "dm:m1", "Reacted 👍.")
            .await
            .unwrap();
        let later = reply(store.as_ref(), &c, &lost, &left).await.unwrap();
        assert_eq!(later.answers, [ask_of(&c, "dm:m2")]);
        assert_eq!(once.id, later.id, "however much of them was answered since");
    }

    #[tokio::test]
    async fn a_helper_briefed_on_its_ask_replies_with_its_closing_words() {
        let (store, main) = asked(&[said_in("dm:m1")]).await;
        let ask = ask_of(&main, "dm:m1");
        let helper = store
            .ensure_helper(Uuid::new_v4(), &main, ask, "row-1")
            .await
            .unwrap();
        assert!(store.hand(ask, helper.id).await.unwrap());
        let helper = store.conversation(helper.id).await.unwrap().unwrap();
        let brief = Notice {
            notice: NewNotice {
                kind: NoticeKind::Handed,
                dedupe: format!("{}1", crate::boss::inbox::BRIEF),
                ..said_in("unused").notice
            },
            ..said_in("unused")
        };
        let turn = BossTurn::new("t:1".into(), &[brief]);
        assert!(turn.briefed());
        let replied = reply(
            store.as_ref(),
            &helper,
            &turn,
            &closing(DIAGRAM, Vec::new()),
        )
        .await
        .unwrap();
        assert_eq!(replied.text, DIAGRAM);
        assert_eq!(
            replied.place, None,
            "under their message, as a helper tells"
        );
        assert_eq!(replied.answers, [ask]);
        let unbriefed = BossTurn::new("t:2".into(), &[]);
        assert_eq!(
            reply(
                store.as_ref(),
                &helper,
                &unbriefed,
                &closing(DIAGRAM, Vec::new())
            )
            .await,
            None,
            "a turn given no brief heard none of their words"
        );
        let item = store.item(ask).await.unwrap().unwrap();
        assert!(item.state.is_open(), "a reply alone closes nothing");
    }

    /// DW-1302: the ask a helper's turn was briefed on that can't be read
    /// is held as its own: the turn replied to it, never giving its words
    /// again, and its reply is owed it, so it is never lost.
    #[tokio::test]
    async fn a_helper_s_ask_that_cant_be_read_is_owed_its_reply() {
        let memory = Arc::new(crate::boss::store::MemoryBossStore::default());
        let store: Arc<dyn BossStore> = memory.clone();
        let main = store
            .ensure(Uuid::new_v4(), &crate::boss::BossKey::main("desk", "ann"))
            .await
            .unwrap();
        asks::track(store.as_ref(), &main, &[said_in("dm:m1")])
            .await
            .unwrap();
        let ask = ask_of(&main, "dm:m1");
        let helper = store
            .ensure_helper(Uuid::new_v4(), &main, ask, "row-1")
            .await
            .unwrap();
        assert!(store.hand(ask, helper.id).await.unwrap());
        let helper = store.conversation(helper.id).await.unwrap().unwrap();
        let brief = Notice {
            notice: NewNotice {
                kind: NoticeKind::Handed,
                dedupe: format!("{}1", crate::boss::inbox::BRIEF),
                ..said_in("unused").notice
            },
            ..said_in("unused")
        };
        let turn = BossTurn::new("t:1".into(), &[brief]);
        let left = closing(DIAGRAM, Vec::new());
        memory.fail_item_reads();
        assert!(turn.replied(store.as_ref(), &helper, &left).await);
        let replied = reply(store.as_ref(), &helper, &turn, &left)
            .await
            .expect("owed its reply");
        assert_eq!(replied.answers, [ask]);
    }

    #[test]
    fn blocks_are_known_by_what_they_hold_outside_fences_only() {
        let keys = |text: &str| blocks(text).into_iter().collect::<Vec<_>>();
        assert_eq!(
            keys(DIAGRAM),
            ["fence:mermaid:flowchart LR A[Build] --> B[Ship]"]
        );
        assert_eq!(keys(DIAGRAM.replace("Ship", "Release").as_str()).len(), 1);
        assert_ne!(keys(DIAGRAM), keys(&DIAGRAM.replace("Ship", "Release")));
        assert_eq!(
            keys(TABLE),
            ["table:| Ticket | State | |:--|--:| | Billing | Done | | Auth | Open |"]
        );
        assert_eq!(
            keys("See ![the chart](https://example.com/c.png)."),
            ["image:https://example.com/c.png"]
        );
        assert_eq!(
            keys("```\n| a | b |\n|---|---|\n```"),
            ["fence::| a | b | |---|---|"],
            "a table in a fence is the fence's"
        );
        assert!(keys("Plain words.\n\n---\n\nMore words | and a bar.").is_empty());
    }

    #[test]
    fn a_one_line_fence_and_a_longer_fence_close_where_they_should() {
        let keys = |text: &str| blocks(text).into_iter().collect::<Vec<_>>();
        assert_eq!(
            keys(&format!("```make test```\n\nThen:\n\n{TABLE}")),
            [
                "fence::make test".to_string(),
                format!("table:{}", squeezed(TABLE))
            ],
            "a fence whole on its line hides nothing after it"
        );
        assert_eq!(
            keys("````md\n```\ninner\n```\n````\n\nAfter."),
            ["fence:md:``` inner ```"],
            "three marks never close a fence of four"
        );
    }

    #[test]
    fn closing_words_point_back_only_with_words_of_pointing() {
        for back in [
            "Sent above.",
            "See above.",
            "Noted.",
            "Told.",
            "Done, see above.",
            "Told them.",
            "Told the person, in their thread.",
        ] {
            assert!(
                points_back(back, true) && points_back(back, false),
                "{back}"
            );
        }
        for ack in ["Done.", "All set."] {
            assert!(points_back(ack, true), "nothing ran after the tell: {ack}");
            assert!(!points_back(ack, false), "work ran after the tell: {ack}");
        }
        for answer in [
            "No.",
            "Done: merged.",
            "It has.",
            "",
            "Merged.",
            "Them.",
            "In the thread.",
        ] {
            assert!(!points_back(answer, true), "{answer}");
        }
    }

    #[tokio::test]
    async fn done_after_saying_it_is_on_it_and_working_is_the_answer() {
        let on_it = || tell(json!({ "text": "On it." }));
        let work = tool_call("data.query", json!({ "sql": "select 1" }), true);
        assert_eq!(
            replied(closing("Done.", vec![on_it(), work]))
                .await
                .as_deref(),
            Some("Done."),
            "the work it said it was on ran after the tell"
        );
        let told = tell(json!({ "text": DIAGRAM }));
        assert_eq!(
            replied(closing("Done.", vec![told])).await,
            None,
            "a leftover after the tell that ended its work"
        );
    }
}
