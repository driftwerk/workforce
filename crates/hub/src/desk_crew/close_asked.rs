//! A close the person asked their boss for happens (DW-868). What holds
//! the boss's own closes back ([`CrewHub::close_held`]: a turn just ended,
//! a question to the person still open, a hold on their directive, a
//! ticket or pull request still open) and whose the session is (one it
//! took on, or never ran) are the closer's judgement standing in for the
//! person's; once they ask, neither applies:
//!
//! - **At rest**, it closes now: its review is settled, its hold ended,
//!   and what it waits on the person for closed with it, and any card to
//!   close it withdrawn ([`CrewHub::clear_for_close`]). It is removed from
//!   the sidebar as their Remove does, its conversation and folder kept;
//!   what its folder still holds is said, never a reason to keep it.
//! - **A cleanup with no names** they asked for in their own words closes
//!   and removes every session at rest the boss's scope sees, whoever
//!   started it, the closed ones not yet removed among them ([`Reach`]),
//!   and on their machines too; one the boss's word alone asked for reaches
//!   only what it runs. One mid-turn closes once that whole turn ends, kept
//!   as below. Each one left open is named, with why.
//! - **Mid-turn**, it closes at once, its turn ended with it, unless a
//!   tool call is under way: then as soon as that call ends, or once
//!   [`TOOL_WAIT`] has passed whatever it runs. Kept in Postgres
//!   (`session_close_asked`), taken once by whichever hub sees the call
//!   end, so the boss never asks again. The person typing into it after
//!   asking takes it back. One that still can't close is told to the
//!   person, never dropped in silence.
//! - **Only real limits stay** ([`kept_open`]): a session still running in
//!   the person's own Desk terminal, or in another terminal, where closing
//!   it would cut off what they are typing into; and, for a cleanup, one
//!   asking them something.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use serde_json::{json, Value};

use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_desk::close_asked_store::CloseAsked;
use workforce_desk::crew::{By, MachineSession};
use workforce_desk::model::{DeskEvent, Origin, SessionState, SessionView};
use workforce_desk::open_item::{ClosedBy, OpenKind};
use workforce_desk::scope::Seen;

use super::actions::Action;
use super::assignments::Order;
use super::items::persons_own;
use super::CrewHub;

/// Why what a session waited on the person for closes with it.
const CLOSED_WITH_IT: &str = "Its session was closed, as the person asked.";

/// In the middle of a turn.
pub(super) fn mid_turn(state: SessionState) -> bool {
    matches!(state, SessionState::Starting | SessionState::Working)
}

/// Still in the turn a cleanup's close waits on: mid-turn, or waiting
/// through a permission prompt.
fn turn_goes_on(state: SessionState) -> bool {
    mid_turn(state) || state == SessionState::Blocked
}

/// Still in the turn a cleanup's close waits for, before a permission
/// prompt: mid-turn, or its reply still read for whether it asks the
/// person, as the turn isn't over until that is said.
pub(super) fn in_whole_turn(v: &SessionView) -> bool {
    mid_turn(v.state) || v.reading
}

/// Whether the home looks again at a session a machine's close left open
/// in `state`: one a cleanup waits on while its turn goes on, until the
/// `last` look, when every one still open is said.
fn followed_on(cleanup: bool, last: bool, state: &str) -> bool {
    cleanup && !last && SessionState::parse(state).is_ok_and(turn_goes_on)
}

/// In the middle of a tool call, its own or a sub-agent's: what a close the
/// person asked for waits on, for [`TOOL_WAIT`] at most.
pub(super) fn in_tool_call(v: &SessionView) -> bool {
    mid_turn(v.state) && (v.current_tool.is_some() || v.background.is_some())
}

/// Whether `v` may still run in the person's own Desk terminal: its CLI
/// there now, or, as its state says, not yet taken back since the hub
/// started. One whose CLI ended there is stopped.
pub(super) fn in_desk_terminal(v: &SessionView) -> bool {
    v.terminal_id.is_some() && (v.live || v.state.is_running())
}

/// Whether `v` may still run in another terminal, outside Desk: one whose
/// process ended there is stopped.
pub(super) fn in_other_terminal(v: &SessionView) -> bool {
    v.origin == Origin::External && v.state.is_running()
}

/// Why `v` stays open even though the person asked it closed: closing it
/// would cut off the terminal they may be typing into.
pub(super) fn kept_open(v: &SessionView) -> Option<&'static str> {
    if in_desk_terminal(v) {
        return Some("Not closed: it runs in the person's own Desk terminal, and closing it would close the shell they may be typing into. Tell them it stays open there.");
    }
    in_other_terminal(v).then_some(
        "Not closed: it is running in another terminal, outside Desk, and closing it would cut off what the person may be typing there. Tell them it stays open there.",
    )
}

/// How long a close the person asked for waits on a tool call under way:
/// past it, it closes all the same, as the person's own End would.
pub(super) const TOOL_WAIT: chrono::Duration = chrono::Duration::minutes(5);

/// How long a close kept for a session this hub doesn't know is kept: it
/// was removed meanwhile.
const KEPT_FOR: chrono::Duration = chrono::Duration::days(1);

/// How long after a close the person asked for on a machine its home looks
/// whether it happened: [`TOOL_WAIT`], and a while for the close itself.
const LOOKED_AFTER: std::time::Duration = std::time::Duration::from_secs(7 * 60);

/// Why a session a cleanup waited on a whole day stays open: it is never
/// cut off.
const STILL_IN_ITS_TURN: &str =
    "It was still in its turn a day after the cleanup, so it wasn't cut off; it stays open.";

/// Why a cleanup with no names leaves `v` open, if it does: it could cut
/// off the person, or it asks something only they can answer, which one
/// closed already no longer does. One mid-turn closes once its turn ends.
pub(super) fn left_by_cleanup(v: &SessionView) -> Option<&'static str> {
    kept_open(v).or_else(|| {
        (v.state != SessionState::Closed
            && (v.asked.is_some()
                || v.pending.is_some()
                || matches!(v.state, SessionState::Asking | SessionState::Blocked)))
        .then_some("It asks something only the person can answer; it stays open for them.")
    })
}

/// Which sessions a cleanup with no names reaches.
pub(crate) enum Reach {
    /// Those its boss still has: a cleanup its boss's word alone asked for.
    Own,
    /// Every one its boss's scope sees, whoever started it: the person
    /// asked a group's boss.
    Seen(Seen),
    /// Every one here, whoever started it: the person asked the main
    /// overseer, or the home's boss under a grant (its own filter).
    All,
}

/// What a cleanup the person asked for with no names does: the sessions
/// it closes (removing those already closed), and those it leaves open,
/// each with why.
#[derive(Debug, Default)]
pub(crate) struct Cleanup {
    pub(crate) close: Vec<Uuid>,
    pub(crate) left: Vec<(Uuid, &'static str)>,
}

/// Closes what waits on a tool call, as each call ends, and looks again
/// every crew minute for what another hub kept, an event missed or
/// [`TOOL_WAIT`] let go: once Desk knows whose sessions are whose.
pub(super) async fn close_asked_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    while !crew.desk.charges_loaded() {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
        }
    }
    let mut events = crew.desk.events();
    let mut every = tokio::time::interval(crew.timing.minute);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let only = tokio::select! {
            () = cancel.cancelled() => return,
            received = events.recv() => match received {
                Ok(DeskEvent::Session { session })
                    if !in_tool_call(&session) && crew.close_waits(session.id) =>
                {
                    Some(session.id)
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => return,
            },
            _ = every.tick() => None,
        };
        let waiting = crew.closes_waiting().await;
        for asked in waiting
            .into_iter()
            .filter(|a| only.is_none_or(|id| a.session == id))
        {
            crew.close_when_tool_ended(asked).await;
        }
    }
}

impl CrewHub {
    /// Clears what would hold `v` open, for a close the person asked for:
    /// its review settled, its hold ended, what it waits on the person for
    /// closed with it, and any card to close it withdrawn.
    pub(super) async fn clear_for_close(&self, v: &SessionView) {
        let unsettled = matches!(
            self.started_for(v.id).await,
            Ok(Some(ref of)) if of.review().is_some_and(|l| !l.settled)
        );
        if unsettled {
            self.settle_review(v.id).await;
        }
        let store = self.desk.store();
        if let Err(e) = store.hold_end(v.id).await {
            tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a closed session's hold wasn't ended");
        }
        if let Err(e) = store
            .suggestions_of_session_dismiss(super::closing::TOOL, v.id)
            .await
        {
            tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a card to close a closed session wasn't withdrawn");
        }
        match store.items_not_closed(None).await {
            Ok(items) => {
                let waiting = items.iter().filter(|i| {
                    i.session == Some(v.id)
                        && matches!(i.kind, OpenKind::Ask | OpenKind::Confirm | OpenKind::Todo)
                        && !persons_own(&i.dedupe_key)
                });
                for i in waiting {
                    if let Err(e) = store.item_close(i.id, ClosedBy::Boss, CLOSED_WITH_IT).await {
                        tracing::warn!(session = %v.id, item = %i.id, error = %format!("{e:#}"), "what a closed session waited on the person for wasn't closed");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "what a closed session waited on the person for couldn't be read");
            }
        }
        self.show_asks().await;
    }

    /// Keeps the close the person asked `by` for of `v`, in the middle of
    /// a tool call, for when that call ends, or, for `order`'s whole turn,
    /// for when that turn does: what the boss is told.
    pub(super) async fn close_after_tool(
        &self,
        v: &SessionView,
        by: &By,
        order: &Order,
    ) -> Result<String, String> {
        let whole_turn = order.whole_turn;
        let asked = CloseAsked {
            session: v.id,
            boss: by.party.id.clone(),
            why: by.reason.as_deref().unwrap_or("The person asked.").into(),
            asked_at: order.asked_at.unwrap_or_else(Utc::now),
            whole_turn,
        };
        // The person's since they asked: theirs, never closed for them.
        if self
            .desk
            .person_input_at(v.id)
            .is_some_and(|at| at > asked.asked_at)
        {
            let what = match whole_turn {
                true => "the cleanup",
                false => "it closed",
            };
            return Err(format!(
                "{} stays open: the person typed into it after asking for {what}, so it's theirs now.",
                v.label()
            ));
        }
        self.desk
            .store()
            .close_asked_put(&asked)
            .await
            .map_err(|e| {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a close for after a tool call wasn't kept");
                "Not done: the close couldn't be kept for when its tool call ends; try again in a moment."
                    .to_string()
            })?;
        self.closing.lock().asked.insert(v.id);
        Ok(match whole_turn {
            true => format!(
                "{} is in the middle of a turn: it closes and leaves the sidebar by itself as soon as that turn ends. Nothing more to do; don't close it again.",
                v.label()
            ),
            false => format!(
                "{} is in the middle of a tool call: it closes by itself as soon as that call ends, and within {} minutes whatever it runs. Nothing more to do; don't close it again.",
                v.label(),
                TOOL_WAIT.num_minutes()
            ),
        })
    }

    /// Whether a close the person asked for waits on `session`, as this
    /// hub last read them.
    fn close_waits(&self, session: Uuid) -> bool {
        self.closing.lock().asked.contains(&session)
    }

    /// The closes the person asked for that wait on a tool call, read again.
    async fn closes_waiting(&self) -> Vec<CloseAsked> {
        match self.desk.store().close_asked_all().await {
            Ok(all) => {
                self.closing.lock().asked = all.iter().map(|a| a.session).collect::<HashSet<_>>();
                all
            }
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the closes waiting on a tool call couldn't be read");
                Vec::new()
            }
        }
    }

    /// Closes `asked`'s session as the person asked, once its tool call has
    /// ended or [`TOOL_WAIT`] has passed, or, for its whole turn, once that
    /// turn has ended or [`KEPT_FOR`] has passed: left for later while this hub
    /// doesn't know the session, then taken once, whichever hub gets it;
    /// dropped when it is closed or removed already, or the person typed
    /// into it since asking. A close refused then, a whole turn that ended
    /// asking the person something ([`left_by_cleanup`]), or one still going
    /// on a day later, never cut off, is told to its boss, to tell the
    /// person.
    pub(super) async fn close_when_tool_ended(&self, asked: CloseAsked) {
        let session = asked.session;
        let view = self.desk.view(session).ok();
        let waited = Utc::now() - asked.asked_at;
        let due = match &view {
            Some(v) if asked.whole_turn => {
                let ended = !turn_goes_on(v.state) && v.pending.is_none() && !v.reading;
                ended || waited > KEPT_FOR
            }
            Some(v) => !in_tool_call(v) || waited > TOOL_WAIT,
            None => waited > KEPT_FOR,
        };
        if !due {
            return;
        }
        match self.desk.store().close_asked_take(session).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                tracing::info!(%session, error = %format!("{e:#}"), "a close waiting on a tool call couldn't be taken");
                return;
            }
        }
        self.closing.lock().asked.remove(&session);
        let Some(v) = view.filter(|v| v.state != SessionState::Closed) else {
            return;
        };
        if self
            .desk
            .person_input_at(session)
            .is_some_and(|at| at > asked.asked_at)
        {
            tracing::info!(%session, boss = %asked.boss, "the person typed into a session after asking it closed; it stays open");
            return;
        }
        let left = match asked.whole_turn {
            true if in_whole_turn(&v) => Some(STILL_IN_ITS_TURN),
            true => left_by_cleanup(&v),
            false => None,
        };
        if let Some(why) = left {
            tracing::info!(%session, boss = %asked.boss, %why, "a session a cleanup waited on stays open");
            self.wake_on(
                &asked.boss,
                session,
                format!(
                    "{} didn't close with the cleanup the person asked for: {why} Tell the person in plain words.",
                    v.label()
                ),
                format!("close-asked:{session}"),
                "a close the person asked for",
            );
            return;
        }
        let by = By::manager(&asked.boss, &self.boss_name_of(&asked.boss), &asked.why);
        let close = Action::Close {
            session,
            asked: true,
        };
        // A cleanup's close waits again on a turn begun since it was read,
        // kept as asked then.
        let now = Order {
            urgent: !asked.whole_turn,
            whole_turn: asked.whole_turn,
            asked_at: Some(asked.asked_at),
            ..Order::default()
        };
        match self.perform_with(&close, by, &now).await {
            Ok(done) => {
                tracing::info!(%session, boss = %asked.boss, %done, "a close the person asked for went on once what it waited on ended");
            }
            Err(refused) => {
                tracing::info!(%session, boss = %asked.boss, %refused, "a session the person asked closed couldn't be closed once its tool call ended");
                self.wake_on(
                    &asked.boss,
                    session,
                    format!(
                        "{} didn't close as the person asked: {refused} Tell the person in plain words.",
                        v.label()
                    ),
                    format!("close-asked:{session}"),
                    "a close the person asked for",
                );
            }
        }
    }

    /// What closing several sessions at once came to, as their boss is
    /// told: each of `closes`, by its session id, done (what was said) or
    /// not (why), and what it `left` open, with why.
    pub(crate) fn cleared(
        &self,
        closes: Vec<(String, Result<Value, Value>)>,
        left: &[(Uuid, &'static str)],
    ) -> Value {
        let (done, not_done) = closes.into_iter().fold(
            (Vec::new(), Vec::new()),
            |(mut done, mut not_done), (id, closed)| {
                match closed {
                    Ok(said) => done.push(said),
                    Err(why) => not_done.push(json!({ "session_id": id, "why": why })),
                }
                (done, not_done)
            },
        );
        let left_open: Vec<Value> = left
            .iter()
            .map(|(id, why)| json!({ "session_id": id.to_string(), "name": self.session_name(*id), "why": why }))
            .collect();
        json!({ "done": done, "not_done": not_done, "left_open": left_open })
    }

    /// Looks, once a close the person asked `agent` for of `machine`'s
    /// sessions has had [`TOOL_WAIT`] to happen there, whether each did:
    /// the one `input` names, or those its cleanup there closed (`answer`'s
    /// `closing`). One still open is told to the boss, to tell the person,
    /// as one here is ([`Self::close_when_tool_ended`]): no boss on the
    /// machine hears it there. One a cleanup left to close once its turn
    /// ends is looked at again while that turn goes on, for as long as the
    /// machine keeps its close ([`KEPT_FOR`]).
    pub(super) fn follow_machine_close(
        self: &Arc<Self>,
        machine: &str,
        agent: &str,
        input: &Value,
        answer: &Value,
    ) {
        if !input["person_asked"].as_bool().unwrap_or(false) {
            return;
        }
        let cleanup = input["session_id"].as_str().is_none();
        let ids: Vec<String> = match input["session_id"].as_str() {
            Some(id) => vec![id.to_string()],
            None => answer["closing"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        };
        if ids.is_empty() {
            return;
        }
        let crew = Arc::clone(self);
        let (machine, agent) = (machine.to_string(), agent.to_string());
        tokio::spawn(async move {
            let asked = std::time::Instant::now();
            let mut ids = ids;
            while !ids.is_empty() {
                tokio::time::sleep(LOOKED_AFTER).await;
                let listed = crew
                    .machine_sessions_within(&machine, None, &agent, json!({ "ids": &ids }))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|v| {
                        serde_json::from_value::<Vec<MachineSession>>(v).map_err(|e| e.to_string())
                    });
                let minutes = asked.elapsed().as_secs() / 60;
                let last = asked.elapsed() >= KEPT_FOR.to_std().unwrap_or_default();
                let (said, in_turn): (Vec<(String, String)>, Vec<String>) = match listed {
                    Ok(listed) => {
                        let (in_turn, open): (Vec<MachineSession>, Vec<MachineSession>) = listed
                            .into_iter()
                            .filter(|s| ids.contains(&s.id.to_string()) && s.state != "closed")
                            .partition(|s| followed_on(cleanup, last, &s.state));
                        let said = open
                            .into_iter()
                            .map(|s| {
                                let name = s.display_name.unwrap_or(s.name);
                                (
                                    format!("close-asked:{machine}/{}", s.id),
                                    format!(
                                        "{machine}/{} ({name}) didn't close as the person asked: it is still open there {minutes} minutes on. Tell the person in plain words.",
                                        s.id
                                    ),
                                )
                            })
                            .collect();
                        (said, in_turn.iter().map(|s| s.id.to_string()).collect())
                    }
                    Err(e) => (
                        vec![(
                            format!("close-asked:{machine}"),
                            format!(
                                "Whether {} closed on {machine} as the person asked couldn't be read ({e}). Tell the person in plain words, so they can look.",
                                ids.iter()
                                    .map(|id| format!("{machine}/{id}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        )],
                        Vec::new(),
                    ),
                };
                for (about, line) in said {
                    tracing::info!(%machine, boss = %agent, %line, "a close the person asked for on a machine is told to its boss");
                    crew.wake_on(
                        &agent,
                        Uuid::nil(),
                        line,
                        about,
                        "a close the person asked for",
                    );
                }
                ids = in_turn;
            }
        });
    }

    /// What a cleanup `boss` was asked for with no names does over the
    /// sessions `reach` gives it: every one at rest closed and removed,
    /// the closed ones not yet removed among them, but for what
    /// [`left_by_cleanup`] leaves open.
    pub(crate) async fn cleanup_of(&self, boss: &str, reach: &Reach) -> Cleanup {
        let own = |v: &SessionView| {
            self.desk
                .charge_of(v.id)
                .is_some_and(|c| c.boss == boss && c.kept_by_boss())
        };
        let closed = match reach {
            Reach::Own => Vec::new(),
            Reach::Seen(_) | Reach::All => self.closed_not_removed().await,
        };
        self.desk
            .list()
            .into_iter()
            .chain(closed)
            .filter(|v| match reach {
                Reach::Own => own(v),
                Reach::Seen(seen) => seen.sees(v.group.as_ref().map(|g| g.id.as_str())),
                Reach::All => true,
            })
            .fold(Cleanup::default(), |mut c, v| {
                match left_by_cleanup(&v) {
                    Some(why) => c.left.push((v.id, why)),
                    None => c.close.push(v.id),
                }
                c
            })
    }

    /// The closed sessions still among Desk's closed ones, each held by
    /// this hub again so it can be removed.
    async fn closed_not_removed(&self) -> Vec<SessionView> {
        use futures::StreamExt;
        let closed = match self.desk.closed_sessions().await {
            Ok(closed) => closed,
            Err(e) => {
                tracing::warn!(error = %e, "the closed sessions couldn't be read for a cleanup");
                return Vec::new();
            }
        };
        futures::stream::iter(closed)
            .map(|v| self.desk.view_loaded(v.id))
            .buffer_unordered(super::conversing::CLOSING_AT_ONCE)
            .filter_map(|v| std::future::ready(v.ok()))
            .collect()
            .await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use workforce_desk::model::{Approvals, Engine, SessionRecord, View};

    /// A session in `state`, as Desk shows it, running (`live`) or not.
    pub(in crate::desk_crew) fn view(state: SessionState, live: bool) -> SessionView {
        let now = Utc::now() - chrono::Duration::days(2);
        let r = SessionRecord {
            id: Uuid::new_v4(),
            engine: Engine::Claude,
            view: View::Terminal,
            engine_version: None,
            approve_for_me: false,
            fast: false,
            model: None,
            account: None,
            name: "acme-web".into(),
            goal: String::new(),
            cwd: "/tmp/repo".into(),
            branch: None,
            origin: Origin::Desk,
            state,
            approvals: Approvals::Desk,
            cli_session_id: Some("cli".into()),
            transcript: None,
            last_prompt: None,
            last_reply: None,
            external_pid: None,
            restore_offer: false,
            terminal_id: None,
            display_name: None,
            folder_chosen: false,
            asked: None,
            created_at: now,
            updated_at: now,
        };
        SessionView::new(&r, live, None, None)
    }

    #[test]
    fn a_machine_cleanups_session_in_its_turn_is_followed_until_the_last_look() {
        for state in ["working", "starting", "blocked"] {
            assert!(followed_on(true, false, state), "{state}");
            assert!(
                !followed_on(true, true, state),
                "{state}: said at the last look"
            );
            assert!(!followed_on(false, false, state), "{state}: a named close");
        }
        for state in ["asking", "done", "stopped", "unknown"] {
            assert!(!followed_on(true, false, state), "{state}");
        }
    }

    #[test]
    fn a_cleanups_close_waits_while_its_reply_is_read_but_not_on_a_prompt() {
        let mut v = view(SessionState::Done, true);
        assert!(!in_whole_turn(&v), "its turn is over");
        v.reading = true;
        assert!(in_whole_turn(&v), "its reply may yet ask the person");
        assert!(in_whole_turn(&view(SessionState::Working, true)));
        assert!(
            !in_whole_turn(&view(SessionState::Blocked, true)),
            "a permission prompt is left open for the person"
        );
    }

    #[test]
    fn only_a_terminal_still_running_is_kept_open_for_the_person() {
        let mut v = view(SessionState::Done, true);
        assert_eq!(kept_open(&v), None, "in no terminal");
        v.terminal_id = Some(Uuid::new_v4());
        assert!(kept_open(&v).is_some(), "its CLI runs in their terminal");
        v.live = false;
        assert!(
            kept_open(&v).is_some(),
            "not yet taken back since the hub started"
        );
        for state in [SessionState::Stopped, SessionState::Closed] {
            v.state = state;
            assert_eq!(kept_open(&v), None, "{state:?}: its CLI ended there");
        }
        let mut other = view(SessionState::Done, false);
        other.origin = Origin::External;
        assert!(kept_open(&other).is_some(), "running in another terminal");
        other.state = SessionState::Stopped;
        assert_eq!(kept_open(&other), None, "its process is gone");
    }

    #[test]
    fn a_cleanup_leaves_only_a_running_terminal_and_a_question() {
        for state in [
            SessionState::Done,
            SessionState::Idle,
            SessionState::Interrupted,
            SessionState::Stopped,
            SessionState::Closed,
            SessionState::Working,
        ] {
            assert_eq!(left_by_cleanup(&view(state, false)), None, "{state:?}");
        }
        assert!(left_by_cleanup(&view(SessionState::Asking, true)).is_some());
        assert!(left_by_cleanup(&view(SessionState::Blocked, true)).is_some());
        let mut terminal = view(SessionState::Done, true);
        terminal.terminal_id = Some(Uuid::new_v4());
        assert!(left_by_cleanup(&terminal).is_some());
        terminal.state = SessionState::Stopped;
        terminal.live = false;
        assert_eq!(left_by_cleanup(&terminal), None);
        let mut closed_asking = view(SessionState::Asking, false);
        closed_asking.asked = Some(workforce_desk::asking::Asked::read_by_model(
            "Which branch should I merge?",
        ));
        assert!(left_by_cleanup(&closed_asking).is_some());
        closed_asking.state = SessionState::Closed;
        assert_eq!(
            left_by_cleanup(&closed_asking),
            None,
            "closed while it asked: it asks nothing now"
        );
    }

    #[test]
    fn only_a_turn_under_way_holds_a_close_the_person_asked_for() {
        assert!(mid_turn(SessionState::Starting));
        assert!(mid_turn(SessionState::Working));
        for at_rest in [
            SessionState::Blocked,
            SessionState::Asking,
            SessionState::Done,
            SessionState::Idle,
            SessionState::Interrupted,
            SessionState::Stopped,
        ] {
            assert!(!mid_turn(at_rest), "{at_rest:?}");
        }
    }
}
