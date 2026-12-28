//! A close the person asked their boss for happens (DW-868). What holds
//! the boss's own closes back ([`CrewHub::close_held`]: a turn just ended,
//! a question to the person still open, a hold on their directive, a
//! ticket or pull request still open) and whose the session is (one it
//! took on, or never ran) are the closer's judgement standing in for the
//! person's; once they ask, neither applies:
//!
//! - **At rest**, it closes now: its review is settled, its hold ended,
//!   and what it waits on the person for closed with it, and any card to
//!   close it withdrawn ([`CrewHub::clear_for_close`]). Work in its folder
//!   keeps it among the closed sessions instead of removed; nothing is
//!   lost.
//! - **Mid-turn**, it closes at once, its turn ended with it, unless a
//!   tool call is under way: then as soon as that call ends, or once
//!   [`TOOL_WAIT`] has passed whatever it runs. Kept in Postgres
//!   (`session_close_asked`), taken once by whichever hub sees the call
//!   end, so the boss never asks again. The person typing into it after
//!   asking takes it back. One that still can't close is told to the
//!   person, never dropped in silence.
//! - **Only real limits stay** ([`kept_open`]): a session in the person's
//!   own Desk terminal, or running in another terminal, where closing it
//!   would cut off what they are typing into.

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

/// In the middle of a tool call, its own or a sub-agent's: what a close the
/// person asked for waits on, for [`TOOL_WAIT`] at most.
pub(super) fn in_tool_call(v: &SessionView) -> bool {
    mid_turn(v.state) && (v.current_tool.is_some() || v.background.is_some())
}

/// Why `v` stays open even though the person asked it closed: closing it
/// would cut off the terminal they may be typing into.
pub(super) fn kept_open(v: &SessionView) -> Option<&'static str> {
    if v.terminal_id.is_some() {
        return Some("Not closed: it runs in the person's own Desk terminal, and closing it would close the shell they may be typing into. Tell them it stays open there.");
    }
    (v.origin == Origin::External && v.state.is_running()).then_some(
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

/// What news about the closes of the sessions `ids` on `machine` is about:
/// those sessions, in whatever order they come, so news of others there
/// never takes its place.
fn closes_about(machine: &str, ids: &[String]) -> String {
    let mut ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    ids.sort_unstable();
    ids.dedup();
    format!("close-asked:{machine}/{}", ids.join(","))
}

/// Why a cleanup with no names leaves `v` open, if it does: it could cut
/// off the person, or it asks something only they can answer. One
/// mid-turn closes once its turn ends.
fn left_by_cleanup(v: &SessionView) -> Option<&'static str> {
    kept_open(v).or_else(|| {
        (v.asked.is_some()
            || v.pending.is_some()
            || matches!(v.state, SessionState::Asking | SessionState::Blocked))
        .then_some("It asks something only the person can answer; it stays open for them.")
    })
}

/// What a cleanup the person asked for with no names does: the sessions
/// it closes, and those it leaves open, each with why.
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
    /// a tool call, for when that call ends: what the boss is told.
    pub(super) async fn close_after_tool(
        &self,
        v: &SessionView,
        by: &By,
    ) -> Result<String, String> {
        let why = by.reason.as_deref().unwrap_or("The person asked.");
        self.desk
            .store()
            .close_asked_put(v.id, &by.party.id, why, Utc::now())
            .await
            .map_err(|e| {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a close for after a tool call wasn't kept");
                "Not done: the close couldn't be kept for when its tool call ends; try again in a moment."
                    .to_string()
            })?;
        self.closing.lock().asked.insert(v.id);
        Ok(format!(
            "{} is in the middle of a tool call: it closes by itself as soon as that call ends, and within {} minutes whatever it runs. Nothing more to do; don't close it again.",
            v.label(),
            TOOL_WAIT.num_minutes()
        ))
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
    /// ended or [`TOOL_WAIT`] has passed: left for later while this hub
    /// doesn't know the session, then taken once, whichever hub gets it;
    /// dropped when it is closed or removed already, or the person typed
    /// into it since asking. A close refused then is told to its boss, to
    /// tell the person.
    pub(super) async fn close_when_tool_ended(&self, asked: CloseAsked) {
        let session = asked.session;
        let view = self.desk.view(session).ok();
        let waited = Utc::now() - asked.asked_at;
        let due = match &view {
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
        let by = By::manager(&asked.boss, &self.boss_name_of(&asked.boss), &asked.why);
        let close = Action::Close {
            session,
            asked: true,
        };
        let now = Order {
            urgent: true,
            ..Order::default()
        };
        match self.perform_with(&close, by, &now).await {
            Ok(done) => {
                tracing::info!(%session, boss = %asked.boss, %done, "a session the person asked closed closed once its tool call ended");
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
    /// machine hears it there.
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
            tokio::time::sleep(LOOKED_AFTER).await;
            let listed = crew
                .machine_sessions_within(&machine, None, &agent, json!({ "ids": &ids }))
                .await
                .map_err(|e| e.to_string())
                .and_then(|v| {
                    serde_json::from_value::<Vec<MachineSession>>(v).map_err(|e| e.to_string())
                });
            let said: Vec<(String, String)> = match listed {
                Ok(listed) => listed
                    .into_iter()
                    .filter(|s| ids.contains(&s.id.to_string()) && s.state != "closed")
                    .map(|s| {
                        let name = s.display_name.unwrap_or(s.name);
                        (
                            format!("close-asked:{machine}/{}", s.id),
                            format!(
                                "{machine}/{} ({name}) didn't close as the person asked: it is still open there {} minutes on. Tell the person in plain words.",
                                s.id,
                                TOOL_WAIT.num_minutes()
                            ),
                        )
                    })
                    .collect(),
                Err(e) => vec![(
                    closes_about(&machine, &ids),
                    format!(
                        "Whether {} closed on {machine} as the person asked couldn't be read ({e}). Tell the person in plain words, so they can look.",
                        ids.iter()
                            .map(|id| format!("{machine}/{id}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )],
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
        });
    }

    /// What a cleanup the person asked `boss` for with no names does: every
    /// session it still has, however it came to run it, closed but for what
    /// [`left_by_cleanup`] leaves open.
    pub(crate) fn cleanup_of(&self, boss: &str) -> Cleanup {
        self.desk
            .list()
            .into_iter()
            .filter(|v| v.state != SessionState::Closed)
            .filter(|v| {
                self.desk
                    .charge_of(v.id)
                    .is_some_and(|c| c.boss == boss && c.kept_by_boss())
            })
            .fold(Cleanup::default(), |mut c, v| {
                match left_by_cleanup(&v) {
                    Some(why) => c.left.push((v.id, why)),
                    None => c.close.push(v.id),
                }
                c
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn news_of_closes_on_a_machine_is_about_its_sessions_in_any_order() {
        let ids = |of: &[&str]| of.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            closes_about("mac", &ids(&["b", "a", "b"])),
            closes_about("mac", &ids(&["a", "b"]))
        );
        assert_ne!(
            closes_about("mac", &ids(&["a"])),
            closes_about("mac", &ids(&["b"]))
        );
    }
}
