//! The person's requests whose work goes on (DW-1302 §7.2): each session a
//! turn sets to work for the requests it serves holds them open as it
//! does, so none comes back to the boss to be answered again meanwhile.
//! Once a turn of the family hears all of a request's work end, it closes
//! as replied when the person was told what it came to, and else comes
//! back to the boss still owed its answer; as it does when due, should its
//! end never be heard.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_desk::update_write::EventKind;

use super::asks::{self, carry_wait, owed_at, stalled, CARRIES_MAX};
use crate::boss::store::{BossStore, Conversation, Notice, NoticeKind, WorkItem};

/// What a request waits on while the sessions at work for it run.
pub(crate) const WORK_WAIT: &str =
    "the sessions at work for it: it comes back to you once their work ends";

/// The notices that say a session's work ended: its turn ended or failed.
/// A question it asked holds its work, which goes on once it is answered.
const ENDS_WORK: [NoticeKind; 2] = [NoticeKind::TurnEnd, NoticeKind::Failed];

/// Session `id` as the hub names it: its uuid as one is written, under the
/// machine or engine it was named on (`devbox/<id>`); none when it names no
/// session's uuid.
pub(crate) fn session_key(id: &str) -> Option<String> {
    let id = id.trim();
    let (on, bare) = id
        .rsplit_once('/')
        .map_or((None, id), |(on, bare)| (Some(on.trim()), bare.trim()));
    let uuid = Uuid::parse_str(bare).ok()?;
    Some(match on {
        Some(on) if !on.is_empty() => format!("{on}/{uuid}"),
        _ => uuid.to_string(),
    })
}

/// Whether `ask` waits on the sessions at work for it.
pub(crate) fn work_waited(ask: &WorkItem) -> bool {
    ask.waits_on.as_deref() == Some(WORK_WAIT)
}

/// The crew tools whose call sets a session it names to work: a message
/// or a question sent to it, a resume, a restart, taking it on.
const SETS_GOING: [&str; 5] = [
    "crew.nudge",
    "crew.ask_session",
    "crew.resume",
    "crew.restart",
    "crew.take_on",
];
/// The crew tools whose call starts a session, which its answer names.
const STARTS: [&str; 3] = ["crew.start_session", "crew.handoff", "crew.assign_ticket"];

/// A session a boss's call set to work.
pub(crate) struct Going {
    /// The session, as [`session_key`] names it.
    session: String,
    /// Whether the call started it.
    started: bool,
}

impl Going {
    /// Session `id`, named on `on` (a machine or an engine) when it was,
    /// set to work, or `started`; none when `id` names no session.
    pub(crate) fn of(id: &str, on: Option<&str>, started: bool) -> Option<Self> {
        let named = on.map_or_else(|| id.to_string(), |on| format!("{on}/{id}"));
        session_key(&named).map(|session| Self { session, started })
    }

    /// The session a done call of crew tool `tool` with `input` set to
    /// work, by what it answered with, `output`, when it started one.
    pub(crate) fn by_call(
        tool: &str,
        input: &serde_json::Value,
        output: &serde_json::Value,
        on: Option<&str>,
    ) -> Option<Self> {
        fn named(of: &serde_json::Value) -> Option<&str> {
            of["session_id"].as_str()
        }
        match tool {
            tool if STARTS.contains(&tool) => {
                Self::of(named(output).or_else(|| output["id"].as_str())?, on, true)
            }
            tool if SETS_GOING.contains(&tool) => Self::of(named(input)?, on, false),
            _ => None,
        }
    }
}

/// Leaves the person's requests `going`'s session is set to work for
/// ([`served`]) waiting on it, due after the longest wait between times
/// back should its end never be heard.
pub(crate) async fn set_going(store: &dyn BossStore, c: &Conversation, going: Option<Going>) {
    let Some(going) = going else {
        return;
    };
    let waited = async {
        let asks = served(store, c, &going).await?;
        if asks.is_empty() {
            return Ok(());
        }
        let due_at = store.now().await? + carry_wait(CARRIES_MAX);
        let turn = crate::boss::hands::boss_turn();
        for (ask, tied) in asks {
            if store
                .work_for(ask, &going.session, WORK_WAIT, due_at)
                .await?
            {
                if let Some(turn) = &turn {
                    turn.set_to_work(Working {
                        ask,
                        session: going.session.clone(),
                        tied,
                    });
                }
            }
        }
        eyre::Ok(())
    };
    if let Err(e) = waited.await {
        tracing::warn!(conversation = %c.id, session = %going.session, error = %format!("{e:#}"), "the requests a session was set to work for weren't left waiting on it: they come back to the boss as any");
    }
}

/// The person's requests the work `going` sets going in `c`'s running turn
/// is for, each with whether it is tied to it: the one a session it
/// started is for, when it is for one alone ([`asks::started_for`]), or a
/// helper helps with; those come back to carry on, and those whose work in
/// that same session the turn heard end ([`work_ended`]); else, untied,
/// those `c` holds open that the turn was given in their words.
async fn served(
    store: &dyn BossStore,
    c: &Conversation,
    going: &Going,
) -> Result<Vec<(Uuid, bool)>> {
    if let Some(one) = match going.started {
        true => asks::started_for(store, c).await?,
        false => None,
    } {
        return Ok(vec![(one.id, true)]);
    }
    if let Some(own) = c.child.as_ref().and_then(|k| k.helps()) {
        return Ok(vec![(own, true)]);
    }
    let turn = crate::boss::hands::boss_turn();
    let again = turn
        .iter()
        .flat_map(|turn| turn.released_asks())
        .filter(|r| r.session == going.session);
    let carried: BTreeSet<Uuid> = turn
        .iter()
        .flat_map(|turn| turn.carried_on())
        .chain(again.map(|r| r.ask))
        .collect();
    let given: BTreeSet<Uuid> = asks::given_open(store, c, None)
        .await?
        .into_iter()
        .map(|ask| ask.id)
        .filter(|id| !carried.contains(id))
        .collect();
    Ok(carried
        .into_iter()
        .map(|id| (id, true))
        .chain(given.into_iter().map(|id| (id, false)))
        .collect())
}

/// A request a running turn left waiting on a session it set to work
/// ([`set_going`]).
#[derive(Debug, Clone)]
pub(crate) struct Working {
    ask: Uuid,
    session: String,
    /// Whether that work is for it alone ([`served`]).
    tied: bool,
}

/// Lets go of the work a turn that began at `begun` set going for the
/// requests in `working` it was not tied to and it never replied to: it
/// was never theirs, so each comes back to be answered.
pub(crate) async fn unserved(
    store: &dyn BossStore,
    begun: DateTime<Utc>,
    working: &[Working],
) -> Result<()> {
    let untied = working.iter().filter(|w| !w.tied);
    for (id, sessions) in by_ask(untied.map(|w| (w.ask, &w.session))) {
        let unreplied = store
            .item(id)
            .await?
            .is_some_and(|ask| ask.replied_at.is_none_or(|at| at < begun));
        if unreplied {
            store.unwork(id, &sessions, WORK_WAIT).await?;
        }
    }
    Ok(())
}

/// A request a turn heard the work of one of its sessions end for
/// ([`work_ended`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Released {
    pub(crate) ask: Uuid,
    /// The session whose work ended.
    session: String,
    /// The give of the turn it was heard in.
    pub(crate) give: String,
    /// When the request was due, should its work never be heard to end.
    due_at: DateTime<Utc>,
    /// Whether that was the last of its work, so it waits on nothing.
    all: bool,
    /// Whether the turn told the person what answers the request itself.
    pub(crate) answered: bool,
}

/// Ends, for the turn given `given` as `give`, the work of each session
/// whose end it tells, for each open request of `c`'s family waiting on it.
pub(crate) async fn work_ended(
    store: &dyn BossStore,
    c: &Conversation,
    given: &[Notice],
    give: &str,
) -> Result<Vec<Released>> {
    let ended: BTreeSet<String> = given
        .iter()
        .filter(|n| ENDS_WORK.contains(&n.notice.kind))
        .filter_map(|n| n.notice.about.as_deref()?.strip_prefix("session:"))
        .filter_map(session_key)
        .collect();
    if ended.is_empty() {
        return Ok(Vec::new());
    }
    let mut released = Vec::new();
    for ask in store.items(c.root(), true).await? {
        let Some(due_at) = ask.due_at.filter(|_| work_waited(&ask)) else {
            continue;
        };
        for w in ask
            .work
            .iter()
            .filter(|w| !w.ended && ended.contains(&w.session))
        {
            if let Some(now) = store.end_work(ask.id, &w.session, WORK_WAIT).await? {
                released.push(Released {
                    ask: ask.id,
                    session: w.session.clone(),
                    give: give.to_string(),
                    due_at,
                    all: !work_waited(&now),
                    answered: false,
                });
            }
        }
    }
    Ok(released)
}

/// A tell of the boss's to the person, as it made it.
pub(crate) struct Tell<'a> {
    pub(crate) text: &'a str,
    /// The requests it names, by their handles.
    pub(crate) names: &'a [String],
    /// What it is about: a request or a session.
    pub(crate) about: Option<&'a str>,
    pub(crate) kind: Option<EventKind>,
    pub(crate) done: bool,
    /// The thread of their DM it named, if any.
    pub(crate) place: Option<&'a str>,
}

impl Tell<'_> {
    /// Whether it may say what work came to: it finishes what they asked,
    /// reports no event, or one of work finished or a problem, and holds
    /// them off in no way.
    fn says_outcome(&self) -> bool {
        (self.done
            || matches!(
                self.kind,
                None | Some(EventKind::Finished | EventKind::Problem)
            ))
            && !crate::quick_reply::holds_off(self.text)
    }
}

/// Notes what `tell`, told the person by `c`'s running turn, answers of
/// the requests released for it ([`work_ended`]): one it names or is
/// about, or, naming nothing, one the turn was given in their words or a
/// helper helps with; and the ended work of the session it is about.
pub(crate) async fn told(store: &dyn BossStore, c: &Conversation, tell: &Tell<'_>) {
    let Some(turn) = crate::boss::hands::boss_turn() else {
        return;
    };
    let released = turn.released_asks();
    if released.is_empty() || !tell.says_outcome() {
        return;
    }
    let noted = async {
        let items = store.items(c.root(), true).await?;
        let of = |said: &str| super::resolved(&items, said).ok();
        let mut answered: Vec<Uuid> = tell
            .names
            .iter()
            .filter_map(|n| of(n))
            .chain(tell.about.and_then(of))
            .collect();
        if tell.names.is_empty() && tell.about.is_none() {
            answered.extend(c.child.as_ref().and_then(|k| k.helps()));
            answered.extend(asks::given_asks(store, c, tell.place).await?);
        }
        turn.answers_released(&answered);
        let session = tell.about.and_then(session_key);
        let told = released
            .iter()
            .filter(|r| Some(&r.session) == session.as_ref());
        for (ask, sessions) in by_ask(told.map(|r| (r.ask, &r.session))) {
            store.tell_work(ask, &sessions).await?;
        }
        eyre::Ok(())
    };
    if let Err(e) = noted.await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what a tell answers of the requests whose work ended wasn't noted: they come back to the boss");
    }
}

/// The sessions of `work`, by the request each is at work for.
fn by_ask<'a>(work: impl Iterator<Item = (Uuid, &'a String)>) -> BTreeMap<Uuid, Vec<String>> {
    work.fold(BTreeMap::new(), |mut of, (ask, session)| {
        of.entry(ask).or_default().push(session.clone());
        of
    })
}

/// Settles each request whose work all ended in `released`: those the
/// turn it was released for answered, or whose every session's outcome
/// the person was told, to be closed as replied, which it gives; the rest
/// back to the boss in their time, still owed their answer.
pub(crate) async fn settle(store: &dyn BossStore, released: &[Released]) -> Result<Vec<WorkItem>> {
    let answered = released.iter().filter(|r| r.answered);
    for (ask, sessions) in by_ask(answered.map(|r| (r.ask, &r.session))) {
        store.tell_work(ask, &sessions).await?;
    }
    let now = store.now().await?;
    let ended: BTreeSet<Uuid> = released.iter().filter(|r| r.all).map(|r| r.ask).collect();
    let mut answered = Vec::new();
    for id in ended {
        let Some(ask) = store.item(id).await?.filter(stalled) else {
            continue;
        };
        let told =
            released.iter().any(|r| r.ask == id && r.answered) || ask.work.iter().all(|w| w.told);
        match told {
            true => answered.push(ask),
            false => {
                store
                    .carry(ask.id, ask.carry_at, owed_at(&ask, now))
                    .await?;
            }
        }
    }
    Ok(answered)
}

/// Puts the work `released` heard end back to going on, when the turn that
/// heard it was never kept, or never took the give that told it: the end
/// given again ends it again. A request closed or set waiting on other
/// work meanwhile is let be.
pub(crate) async fn unrelease(store: &dyn BossStore, released: &[Released]) -> Result<()> {
    let due: BTreeMap<Uuid, DateTime<Utc>> = released.iter().map(|r| (r.ask, r.due_at)).collect();
    for (ask, sessions) in by_ask(released.iter().map(|r| (r.ask, &r.session))) {
        store
            .unend_work(ask, &sessions, WORK_WAIT, due[&ask])
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_session_is_named_by_its_uuid_on_the_engine_or_machine_it_is_on() {
        let id = Uuid::new_v4();
        assert_eq!(
            session_key(&format!(" {} ", id.simple())),
            Some(id.to_string())
        );
        assert_eq!(
            session_key(&format!("claude/{}", id.to_string().to_uppercase())),
            Some(format!("claude/{id}"))
        );
        assert_eq!(session_key("the build"), None, "a name is no session's id");
        assert_eq!(session_key("devbox/the build"), None);
    }

    #[test]
    fn the_sessions_calls_set_to_work_are_named_as_their_ends_name_them() {
        let id = Uuid::new_v4();
        let to = json!({ "session_id": id.to_string() });
        let session = |going: Option<Going>| going.map(|g| (g.session, g.started));
        for tool in SETS_GOING {
            assert_eq!(
                session(Going::by_call(tool, &to, &json!({}), Some("devbox"))),
                Some((format!("devbox/{id}"), false)),
                "{tool}"
            );
        }
        assert_eq!(
            session(Going::by_call(
                "crew.start_session",
                &json!({}),
                &json!({ "id": id.to_string() }),
                None
            )),
            Some((id.to_string(), true))
        );
        assert_eq!(
            session(Going::by_call("crew.stop", &to, &json!({}), None)),
            None
        );
        assert_eq!(
            session(Going::by_call(
                "crew.nudge",
                &json!({ "session_id": "the build" }),
                &json!({}),
                None
            )),
            None,
            "only a session's id is waited on"
        );
    }
}
