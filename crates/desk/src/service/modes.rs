//! A session's permission mode, as a boss sets it ([`crate::mode`]): kept
//! with Desk, started in, and read back from what Claude Code says.
//!
//! A mode that still asks before it runs a command (manual, accept edits,
//! plan) is kept until it is changed. One that doesn't is an unbound
//! boss's (auto, bypass), or auto on a Claude Code session for a boss that
//! acts on its own, on a session it runs, and lasts only as long as both
//! hold: at any later start it is dropped, and the session starts in its
//! own mode, unless the boss that set it still may and still runs it. The
//! person resuming it themselves drops it too. A dropped one is kept,
//! marked, until the session has started again out of it: an
//! engine that resumes a conversation in what it last ran in (Codex) is put
//! back in its default, never left in it, whatever ends in between.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Desk, DeskError};
use crate::crew::{By, Kind, Party, PartyKind};
use crate::mode::Mode;
use crate::model::{Engine, SessionView};

/// Where the modes Desk keeps for sessions are, by session id.
const MODES: &str = "hub.desk.modes";

/// How long Desk waits for Claude Code to say the mode it started in.
const READ_BACK: Duration = Duration::from_secs(15);

/// How often Desk looks again for a session to put back in its own mode
/// while one is mid-turn.
const RESTORE_EVERY: Duration = Duration::from_secs(1);

/// How a Codex session's failure to start again in its new permissions
/// begins, as its card says it.
const UNAPPLIED: &str = "Desk couldn't apply this session's permissions";

/// Whether `f` is a failure to start again in new permissions.
pub(super) fn unapplied(f: &crate::limit::TurnFailure) -> bool {
    matches!(f, crate::limit::TurnFailure::Failed(why) if why.starts_with(UNAPPLIED))
}

/// How long a session gets to stop before Desk starts it again.
const STOP_WITHIN: Duration = Duration::from_secs(10);

/// A mode Desk keeps for a session, and the boss that set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    mode: Mode,
    boss: String,
    /// Dropped: its session isn't to run in it again ([`StartIn::Reset`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    dropped: bool,
}

impl Kept {
    /// Whether its session runs in it now.
    fn holds(&self) -> bool {
        !self.dropped
    }

    /// Drops it, when it doesn't ask and holds: whether it did.
    fn drop_unasking(&mut self) -> bool {
        let drops = self.holds() && !self.mode.asks();
        self.dropped |= drops;
        drops
    }
}

/// What a session starts in, as far as Desk keeps its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartIn {
    /// Its own: Desk keeps none.
    Own,
    /// The mode Desk keeps for it.
    Kept(Mode),
    /// Its engine's default: it was left in a mode that doesn't ask, since
    /// dropped, and isn't to resume in it.
    Reset,
}

impl StartIn {
    pub(crate) fn mode(self) -> Option<Mode> {
        match self {
            Self::Kept(m) => Some(m),
            Self::Own | Self::Reset => None,
        }
    }
}

/// Why Desk starts a running session again in place.
#[derive(Debug, Clone, Copy)]
enum Restart {
    /// Out of the mode that doesn't ask it ran in.
    Mode(Mode),
    /// In the Codex permissions it now runs in.
    Permissions,
}

/// A mode set: the session as it is now, whether it was running, the mode
/// its engine says it runs in when it said so in time (Claude Code only),
/// and why it didn't start again, when it didn't.
#[derive(Debug, Clone)]
pub struct ModeSet {
    pub view: SessionView,
    pub running: bool,
    pub confirmed: Option<Mode>,
    pub not_started: Option<String>,
}

impl Desk {
    async fn kept_modes(&self) -> HashMap<Uuid, Kept> {
        match self.0.store.state(MODES).await {
            Ok(entry) => entry
                .and_then(|e| serde_json::from_value(e.value).ok())
                .unwrap_or_default(),
            Err(e) => {
                tracing::warn!(error = %e, "reading the sessions' modes failed");
                HashMap::new()
            }
        }
    }

    /// Reads the kept modes, changes them with `f`, and keeps what it made
    /// of them, as one step against every other change of them.
    async fn edit_modes<R>(
        &self,
        f: impl FnOnce(&mut HashMap<Uuid, Kept>) -> (R, bool),
    ) -> Result<R, DeskError> {
        let _one = self.0.modes_write.lock().await;
        let mut modes = self.kept_modes().await;
        let (out, changed) = f(&mut modes);
        if changed {
            self.keep_modes(&modes).await?;
        }
        Ok(out)
    }

    async fn keep_modes(&self, modes: &HashMap<Uuid, Kept>) -> Result<(), DeskError> {
        let value = serde_json::to_value(modes).map_err(|e| DeskError::Internal(e.into()))?;
        self.0
            .store
            .put_state(MODES, &value)
            .await
            .map(drop)
            .map_err(DeskError::Internal)
    }

    /// Whether `boss` may keep `id` in `mode`: one that asks, always; auto
    /// on a Claude Code session, while it runs it and acts on its own
    /// ([`Self::drives_alone`]); any, while it is unbound and runs it.
    fn may_keep(&self, id: Uuid, boss: &str, mode: Mode) -> bool {
        mode.asks()
            || self.unbound_runs(id, boss)
            || (mode == Mode::Auto
                && self.record(id).is_ok_and(|r| r.engine == Engine::Claude)
                && self.drives_alone(id, boss))
    }

    /// Whether `boss` runs `id`, deciding what it asks (at Act or Act
    /// fully), and acts on its own now.
    pub(crate) fn drives_alone(&self, id: Uuid, boss: &str) -> bool {
        self.live_charge_by(id, boss)
            && self.boss_decides_requests(boss)
            && self.acts_on_its_own(boss)
    }

    /// Whether `boss`'s charge of `id` is live.
    fn live_charge_by(&self, id: Uuid, boss: &str) -> bool {
        self.charge_of(id)
            .is_some_and(|c| c.live() && c.boss == boss)
    }

    /// `id`, which boss `boss` starts as an agent that acts on its own,
    /// starts in auto, kept while it runs it and still acts on its own.
    pub(crate) async fn start_in_auto(&self, id: Uuid, boss: &str) -> Result<(), DeskError> {
        let kept = Kept {
            mode: Mode::Auto,
            boss: boss.to_string(),
            dropped: false,
        };
        self.edit_modes(|modes| ((), modes.insert(id, kept.clone()) != Some(kept)))
            .await
    }

    /// Whether `boss` is unbound and runs `id`, as the hub said and as its
    /// settings say now ([`crate::charge::FullJudge::unbound_now`]).
    fn unbound_runs(&self, id: Uuid, boss: &str) -> bool {
        let judge = self.0.full_judge.lock().clone();
        // A boss served from a grant is never unbound.
        !crate::grant::is_served(boss)
            && self.full_of(boss).unbound
            && self.live_charge_by(id, boss)
            && judge.is_none_or(|j| j.unbound_now(boss))
    }

    /// What `id` starts in now, as Desk keeps its mode: one that doesn't
    /// ask is dropped (and the session reset) unless the boss that set it
    /// is still unbound and still runs it.
    pub(crate) async fn mode_to_start(&self, id: Uuid) -> StartIn {
        let decided = self
            .edit_modes(|modes| {
                let Some(kept) = modes.get_mut(&id) else {
                    return (StartIn::Own, false);
                };
                if !kept.holds() {
                    return (StartIn::Reset, false);
                }
                if self.may_keep(id, &kept.boss, kept.mode) {
                    return (StartIn::Kept(kept.mode), false);
                }
                tracing::info!(%id, mode = kept.mode.as_str(), "its boss may no longer keep it in that mode, so it starts in its own mode");
                (StartIn::Reset, kept.drop_unasking())
            })
            .await;
        decided.unwrap_or_else(|e| {
            tracing::warn!(%id, error = %e, "dropping a session's kept mode failed; it starts in its engine's default");
            StartIn::Reset
        })
    }

    /// The mode Desk keeps for `id` and it runs in, as kept now.
    pub(crate) async fn kept_mode(&self, id: Uuid) -> Option<Mode> {
        self.kept_modes()
            .await
            .get(&id)
            .filter(|k| k.holds())
            .map(|k| k.mode)
    }

    /// `id` started again out of the mode it was dropped from: nothing is
    /// left of it.
    pub(crate) async fn reset_done(&self, id: Uuid) {
        let done = self
            .edit_modes(|modes| match modes.get(&id).is_some_and(|k| !k.holds()) {
                true => ((), modes.remove(&id).is_some()),
                false => ((), false),
            })
            .await;
        if let Err(e) = done {
            tracing::warn!(%id, error = %e, "a session's dropped mode wasn't cleared; its next start resets it again");
        }
    }

    /// Whether boss `boss` may act on `id` now, as far as its mode goes:
    /// while it runs in a mode that doesn't ask, only the boss that runs it
    /// and may keep it there, until Desk has put it back in its own mode.
    pub fn boss_may_drive(&self, id: Uuid, boss: &str) -> Result<(), String> {
        let Some(mode) = self.live_mode(id) else {
            return Ok(());
        };
        if self.may_keep(id, boss, mode) {
            return Ok(());
        }
        Err(format!(
            "it still runs in {} mode, which only the boss that runs it, unbound or acting on its own, may drive; Desk puts it back in its own mode once its turn ends, and it's the person's until then",
            mode.title()
        ))
    }

    /// The mode that doesn't ask `id` runs in now, as a boss kept it.
    fn live_mode(&self, id: Uuid) -> Option<Mode> {
        let st = self.0.state.lock();
        st.modes_started
            .get(&id)
            .copied()
            .filter(|m| !m.asks() && st.live.contains_key(&id))
    }

    /// Whether `id` runs in a mode that doesn't ask while the boss that
    /// runs it (if any) may no longer keep it there: it is on its way back
    /// to its own mode, and only the person drives it until then.
    pub(crate) fn mode_ending(&self, id: Uuid) -> bool {
        self.live_mode(id).is_some_and(|mode| {
            !self
                .charge_of(id)
                .filter(|c| c.live())
                .is_some_and(|c| self.may_keep(id, &c.boss, mode))
        })
    }

    /// Whether `by` may drive `id` (type into it, allow what it asks) as far
    /// as its mode goes: while it runs in a mode that doesn't ask, only the
    /// person, Desk itself (no one), or the boss that runs it and may keep
    /// it there.
    pub(crate) fn mode_lets_anyone(&self, id: Uuid, by: Option<&By>) -> Result<(), DeskError> {
        let Some(by) = by.filter(|b| b.party.kind != PartyKind::You) else {
            return Ok(());
        };
        let Some(mode) = self.live_mode(id) else {
            return Ok(());
        };
        if by.party.kind == PartyKind::Manager && self.may_keep(id, &by.party.id, mode) {
            return Ok(());
        }
        Err(DeskError::Conflict(format!(
            "it runs in {} mode, which only the person or the boss that runs it, unbound or acting on its own, drives",
            mode.title()
        )))
    }

    /// [`Self::boss_may_drive`] for `by`, when it is a boss.
    pub(crate) fn mode_lets(&self, id: Uuid, by: Option<&By>) -> Result<(), DeskError> {
        match by.filter(|b| b.party.kind == PartyKind::Manager) {
            Some(b) => self
                .boss_may_drive(id, &b.party.id)
                .map_err(DeskError::Conflict),
            None => Ok(()),
        }
    }

    /// An agent's `[sentinel] asks` was saved: the sessions it keeps in
    /// auto, and the Codex ones it runs, follow at once.
    pub fn asks_changed(&self) {
        self.modes_changed();
    }

    /// Something that decides whose modes hold changed (a boss's grant, a
    /// charge, a turn's end): the sessions it affects go back to their own
    /// modes. Called from wherever, it runs on the runtime when there is
    /// one.
    pub(crate) fn modes_changed(&self) {
        self.0
            .modes_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "no runtime to put sessions back in their own modes on; the next change does"
            );
            return;
        };
        let d = self.clone();
        rt.spawn(async move { d.restore_modes().await });
    }

    /// Drops each kept mode that doesn't ask whose boss may no longer keep
    /// its session in it, and starts each running session still in
    /// one again in its own mode: at once when it is between turns, else
    /// once its turn ends.
    async fn restore_modes(&self) {
        // One at a time: the one running sees what is marked dirty before
        // it ends.
        let Ok(_one) = self.0.modes_restoring.try_lock() else {
            return;
        };
        use crate::model::SessionState as S;
        use std::sync::atomic::Ordering;
        loop {
            self.0.modes_dirty.store(false, Ordering::SeqCst);
            let dropped = self
                .edit_modes(|modes| {
                    let dropped = modes
                        .iter_mut()
                        .filter(|(id, k)| !self.may_keep(**id, &k.boss, k.mode))
                        .fold(false, |any, (_, k)| k.drop_unasking() | any);
                    ((), dropped)
                })
                .await;
            if let Err(e) = dropped {
                tracing::warn!(error = %e, "dropping sessions' kept modes failed");
            }
            let kept = self.kept_modes().await;
            let running: Vec<(Uuid, Restart)> = {
                let mut st = self.0.state.lock();
                // Stopped with its mode gone: nothing is left to restore.
                let live: std::collections::HashSet<Uuid> = st.live.keys().copied().collect();
                let held = |id: &Uuid| kept.get(id).is_some_and(Kept::holds);
                st.modes_started
                    .retain(|id, _| live.contains(id) || held(id));
                st.modes_started
                    .iter()
                    .filter(|(id, m)| !m.asks() && live.contains(id))
                    .filter(|(id, _)| !held(id))
                    .map(|(id, m)| (*id, Restart::Mode(*m)))
                    .collect()
            };
            let changed: Vec<(Uuid, Restart)> = self
                .permissions_changed()
                .into_iter()
                .filter(|id| !running.iter().any(|(r, _)| r == id))
                .map(|id| (id, Restart::Permissions))
                .collect();
            let running: Vec<(Uuid, Restart)> = running.into_iter().chain(changed).collect();
            if running.is_empty() {
                if self.0.modes_dirty.load(Ordering::SeqCst) {
                    continue;
                }
                return;
            }
            let mut waiting = false;
            for (id, why) in running {
                let Ok(view) = self.view(id) else { continue };
                // Mid-turn, waiting on an answer, the person typing into it,
                // or not yet up: once that is over. A turn that ended asking
                // is over: its answer waits on its new permissions
                // (`Wait::Restarting`), never the other way round.
                let asking = view.state == S::Asking && !matches!(why, Restart::Permissions);
                if view.pending.is_some()
                    || asking
                    || matches!(view.state, S::Working | S::Blocked | S::Starting)
                    || self.person_driving(id)
                {
                    waiting = true;
                    continue;
                }
                match (self.start_again(id).await, why) {
                    (Ok(v), Restart::Mode(mode)) => self.note(
                        By::desk("Its boss may no longer keep it in that mode.").event(
                            Kind::Restarted,
                            Some(Party::session(&v)),
                            format!(
                                "put {} back in its own mode from {} mode (started again in place; its conversation is kept)",
                                v.label(),
                                mode.title()
                            ),
                        ),
                    ),
                    (Ok(v), Restart::Permissions) => self.note(
                        By::desk("Who decides what it asks changed.").event(
                            Kind::Restarted,
                            Some(Party::session(&v)),
                            format!(
                                "started {} again in place in the permissions it now runs in (its conversation is kept)",
                                v.label()
                            ),
                        ),
                    ),
                    (Err(e), Restart::Mode(_)) => {
                        tracing::warn!(%id, error = %e, "a session didn't go back to its own mode; trying again");
                        waiting = true;
                    }
                    (Err(e), Restart::Permissions) => {
                        // Still running (it didn't stop in time): tried again.
                        // Else stopped, it waits on whoever starts it next.
                        tracing::warn!(%id, error = %e, "a Codex session didn't start again in its new permissions");
                        waiting = true;
                        // Said once, however often it is tried again.
                        self.change_unseen(id, |st| {
                            st.turn_failures.entry(id).or_insert_with(|| {
                                crate::limit::TurnFailure::Failed(format!("{UNAPPLIED}: {e}"))
                            });
                        });
                    }
                }
            }
            if waiting {
                tokio::time::sleep(RESTORE_EVERY).await;
            }
        }
    }

    /// The running Codex sessions whose permissions aren't what Desk would
    /// start them in now ([`Desk::permissions_due`]). One Desk now leaves
    /// to the person's own runs on as it is.
    fn permissions_changed(&self) -> Vec<Uuid> {
        let running: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.live
                .iter()
                .filter(|(_, l)| l._codex.is_some())
                .map(|(id, _)| *id)
                .collect()
        };
        running
            .into_iter()
            .filter(|id| self.permissions_due(*id))
            .collect()
    }

    /// Stops `id` and starts it again in place, resumed by id: within
    /// [`STOP_WITHIN`], or not at all.
    async fn start_again(&self, id: Uuid) -> Result<SessionView, DeskError> {
        self.0.state.lock().modes_seen.remove(&id);
        self.0.state.lock().acted.insert(id);
        self.stop(id, None)?;
        let until = tokio::time::Instant::now() + STOP_WITHIN;
        while self.0.state.lock().live.contains_key(&id) {
            if tokio::time::Instant::now() >= until {
                return Err(DeskError::Conflict(format!(
                    "it didn't stop within {} s",
                    STOP_WITHIN.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        self.0.state.lock().acted.insert(id);
        self.resume_checked(id, None, None, None, false, false)
            .await
    }

    /// The mode a boss's resume or restart of `id` starts it in, where Desk
    /// keeps none for it: the one it last ran in (one the person chose in
    /// its terminal, say), not Claude Code's default. One that doesn't ask
    /// only for an unbound boss that runs it, as [`Self::set_mode`] would;
    /// the person's own start is in its own mode.
    pub(crate) fn carried_mode(&self, id: Uuid, by: Option<&By>) -> Option<Mode> {
        let boss = by.filter(|b| b.party.kind == PartyKind::Manager)?;
        let mode = self.0.state.lock().modes_seen.get(&id).copied()?;
        let carried = self.may_keep(id, &boss.party.id, mode);
        if carried {
            tracing::info!(%id, boss = %boss.party.id, mode = mode.as_str(), "a boss's start of a session carries the mode it last ran in");
        }
        carried.then_some(mode)
    }

    /// The person resumes `id` themselves: a mode that doesn't ask, which a
    /// boss kept it in, is dropped.
    pub(crate) async fn person_resumes(&self, id: Uuid, by: Option<&By>) {
        if !by.is_some_and(|b| b.party.kind == PartyKind::You) {
            return;
        }
        let dropped = self
            .edit_modes(|modes| {
                let dropped = modes.get_mut(&id).is_some_and(Kept::drop_unasking);
                ((), dropped)
            })
            .await;
        if let Err(e) = dropped {
            tracing::warn!(%id, error = %e, "dropping a session's kept mode failed");
        }
    }

    /// The mode `id` last said it runs in (Claude Code says it on each
    /// hook).
    pub fn mode_seen(&self, id: Uuid) -> Option<Mode> {
        self.0.state.lock().modes_seen.get(&id).copied()
    }

    /// Puts `id` in `mode`, as `by`: kept, and, while it runs, started
    /// again in place in it (resumed by id, its conversation kept), since
    /// neither engine takes a new mode reliably while it runs. Claude Code's
    /// own word on the mode it started in is waited for, a while. Only
    /// between turns; and a mode that doesn't ask only by an unbound boss
    /// that runs it.
    pub async fn set_mode(&self, id: Uuid, mode: Mode, by: By) -> Result<ModeSet, DeskError> {
        let r = self.record(id)?;
        if !matches!(r.engine, Engine::Claude | Engine::Codex | Engine::Devin) {
            return Err(DeskError::Invalid(format!(
                "Desk can't set {}'s mode",
                r.engine.title()
            )));
        }
        // Devin takes no plan mode at its start ([`Mode::devin_args`]).
        if r.engine == Engine::Devin && mode.devin_args().is_none() {
            return Err(DeskError::Invalid(
                "Devin starts in plan mode only from its terminal".into(),
            ));
        }
        let view = self.view(id)?;
        if view.terminal_id.is_some() {
            return Err(DeskError::Invalid(
                "it runs in the person's own Desk terminal, so Desk can't start it again in another mode"
                    .into(),
            ));
        }
        if !mode.asks() {
            let boss = (by.party.kind == PartyKind::Manager).then_some(by.party.id.as_str());
            let alone = mode == Mode::Auto
                && r.engine == Engine::Claude
                && boss.is_some_and(|b| self.acts_on_its_own(b));
            if !(alone || boss.is_some_and(|b| self.full_of(b).unbound)) {
                return Err(DeskError::Invalid(match mode {
                    Mode::Auto => {
                        "only an unbound boss, or on Claude Code one that acts on its own, puts a session in auto mode"
                            .to_string()
                    }
                    _ => format!(
                        "only an unbound boss puts a session in {} mode",
                        mode.title()
                    ),
                }));
            }
            if !boss.is_some_and(|b| self.may_keep(id, b, mode)) {
                return Err(DeskError::Invalid(format!(
                    "take it on first: {} mode lasts only while you run it",
                    mode.title()
                )));
            }
        }
        // Started again mid-turn, its turn and what it asks would be lost.
        use crate::model::SessionState as S;
        if view.pending.is_some() || matches!(view.state, S::Working | S::Blocked | S::Asking) {
            return Err(DeskError::Conflict(
                "it's working or waiting on an answer: set its mode between turns, once it has finished"
                    .into(),
            ));
        }
        self.boss_holds(id, Some(&by))?;
        self.mode_lets(id, Some(&by))?;
        self.breaker_refuses_prompt(id, Some(&by))?;
        let kept = Kept {
            mode,
            boss: by.party.id.clone(),
            dropped: false,
        };
        self.edit_modes(|modes| ((), modes.insert(id, kept.clone()) != Some(kept)))
            .await?;
        let running = self.0.state.lock().live.contains_key(&id);
        let mut not_started = None;
        let view = if running {
            match self.start_again(id).await {
                Ok(v) => v,
                Err(DeskError::Conflict(why)) if self.0.state.lock().live.contains_key(&id) => {
                    return Err(DeskError::Conflict(format!(
                        "{why}, so Desk didn't start it again over it; it starts in {} mode once it has",
                        mode.title()
                    )));
                }
                Err(e) => {
                    tracing::warn!(%id, error = %e, "a session didn't start again in its new mode");
                    not_started = Some(e.to_string());
                    self.view(id)?
                }
            }
        } else {
            view
        };
        let confirmed = match (running && not_started.is_none(), r.engine) {
            // Claude says the mode it runs in on every hook. Devin's never
            // say it (none of 3000.12.57's payloads has `permission_mode`):
            // it isn't waited on, and its mode is left unconfirmed.
            (true, Engine::Claude) => {
                let until = tokio::time::Instant::now() + READ_BACK;
                loop {
                    if let Some(m) = self.mode_seen(id) {
                        break Some(m);
                    }
                    if tokio::time::Instant::now() >= until {
                        break None;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            _ => None,
        };
        let how = match (running, &not_started) {
            (true, None) => " (started again in place; its conversation is kept)",
            (true, Some(_)) => " (stopped; it didn't start again, and resumes in it)",
            (false, _) => " (from its next start)",
        };
        self.note(by.event(
            Kind::Restarted,
            Some(Party::session(&view)),
            format!("put {} in {} mode{how}", view.label(), mode.title()),
        ));
        Ok(ModeSet {
            view,
            running,
            confirmed,
            not_started,
        })
    }
}
