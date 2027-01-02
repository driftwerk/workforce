//! Charges ([`crate::charge`]) as the desk runs them: a boss takes a
//! session on (or the person hands it one), and lets it go; the person
//! takes the wheel by giving the session input, and hands it back. Each
//! change is stored, recorded in Activity and announced as
//! `{type: "charge", charge}`.
//!
//! While the person has the wheel the boss's messages to the session wait
//! on its line ([`crate::line::Wait::PersonDriving`]); who has it is read
//! from the person's last input each time it is asked, so a hold starts the
//! moment they type, and ends the hold after their last input
//! ([`charge::HOLD`], or what its boss's settings say). A loop of its own writes each change of hands down and
//! lets what waited go once the wheel is back.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{Desk, DeskError, Live};
use crate::charge::{self, Charge, How, NotChargeable, Wheel};
use crate::crew::{self, By, Kind, Party, PartyKind};
use crate::line::{Delivery, LineKind, LineMessage};
use crate::merging::{self, speaks_of_it, Asks, Merging, Seen};
use crate::model::{DeskEvent, SessionState, SessionView};
use crate::plan::MergeCheck;
use crate::scope::Scope;
use crate::shown_request::{has_no_secret, Hide, ShownOnPhone, ShownRequest};

/// Who answers a session's dialog questions and held requests at Act
/// fully, as the hub says each sweep: its boss (agent id), and how long
/// the person's input there keeps the session theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogAnswerer {
    pub boss: String,
    pub gap: chrono::Duration,
}

/// What one listing has asked the hub of its bosses' names: its overseer at
/// most once, and each boss's name once. Asking for the overseer reads every
/// agent's config, so it is never asked once a session. Kept no longer than
/// the listing: the next one reads them afresh.
#[derive(Default)]
struct BossNames {
    overseer: Option<Option<crew::Overseer>>,
    names: HashMap<String, String>,
}

/// What the desk keeps of charges in memory: every row, and when the
/// person last gave each session input Desk doesn't see in its terminal.
#[derive(Default)]
pub(crate) struct Charges {
    pub(super) rows: HashMap<Uuid, Charge>,
    /// The person's own prompts and composer messages, by session.
    pub(super) driven: HashMap<Uuid, DateTime<Utc>>,
    /// What each boss that took a session on is called, by agent id.
    names: HashMap<String, String>,
    /// How long the person's input holds each boss's sessions, by agent
    /// id, as its settings say; [`charge::HOLD`] for one not said.
    holds: HashMap<String, chrono::Duration>,
    /// The repositories each boss acting fully may ship in, by agent id:
    /// only those whose Act fully is in force (named repositories, a
    /// budget not yet spent), as the hub says.
    full: HashMap<String, charge::FullGrant>,
    /// Each boss's Act fully budget and today's real money against it, by
    /// agent id, as the hub last read it: only bosses that chose Act fully
    /// with a budget.
    full_budgets: HashMap<String, crate::floor::FullBudget>,
    /// Every agent's own settings files (its `config.toml` and the like),
    /// as the hub says: withheld from what a boss answers for, as Desk's
    /// data is, so no boss allows a change to its own limits.
    agent_settings: Vec<std::path::PathBuf>,
    /// Why each boss that won't answer what its sessions ask won't, by
    /// agent id, as the hub says: it only watches or suggests, or Desk's
    /// breaker holds it. A boss left out answers.
    unanswering: HashMap<String, String>,
    /// Why each boss isn't woken by what its sessions' turns end asking,
    /// by agent id, as the hub says: those questions are the person's.
    unwoken: HashMap<String, String>,
    /// The requests a boss was given and left open: the person's now.
    left: std::collections::HashSet<Uuid>,
    /// What a boss holds each session on the person's word for: its
    /// question to them, as the hub's open items say.
    asked: HashMap<Uuid, String>,
    /// The sessions whose dialog questions an Act fully boss answers, which
    /// boss that is, and how long the person's input keeps them theirs, as
    /// the hub last said.
    dialogs: HashMap<Uuid, DialogAnswerer>,
    /// How many times the hub has said `dialogs` since Desk started (0:
    /// not yet, and which sessions an Act fully boss answers isn't known).
    dialogs_said: u64,
    /// When the hub last said `dialogs`.
    dialogs_at: Option<std::time::Instant>,
    /// The sessions the hub looked at when it last said `dialogs`.
    dialogs_seen: HashSet<Uuid>,
    /// Whether the rows were read. Until they are, Desk doesn't know which
    /// sessions a boss runs or who drives them: every boss's message to a
    /// session waits, and nothing is taken on.
    loaded: bool,
    /// The sessions starting in a boss's charge that aren't yet where they
    /// belong (their group, their grant): what holds them isn't said yet.
    placing: HashSet<Uuid>,
}

/// A session reserved in its boss's charge as it starts
/// ([`Desk::reserve_charge`]), placing until dropped: once it is where it
/// belongs, or never will be, its start cut off too.
pub(super) struct Placing<'a> {
    desk: &'a Desk,
    id: Uuid,
}

impl Drop for Placing<'_> {
    fn drop(&mut self) {
        self.desk.0.state.lock().charges.placing.remove(&self.id);
    }
}

/// A charge as Desk shows it: its boss by name, and who has the wheel now.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChargeView {
    pub session: Uuid,
    pub group: Option<String>,
    pub boss: String,
    pub boss_name: String,
    pub how: How,
    pub wheel: Wheel,
    pub wheel_since: Option<DateTime<Utc>>,
    /// How long the person's last input keeps the wheel theirs (unpinned),
    /// in minutes, as its boss's settings say.
    pub hold_minutes: i64,
    pub since: DateTime<Utc>,
    pub released_at: Option<DateTime<Utc>>,
    /// Who let it go, once it was: `person` (they took it back), `boss`,
    /// `done` or `grant`; none while it runs, and for one let go before
    /// Desk kept who.
    pub released_by: Option<charge::ReleasedBy>,
}

#[cfg(test)]
use crate::crew::UNNAMED_BOSS;

/// How often who has the wheel is looked at.
const SETTLE_EVERY: Duration = Duration::from_secs(5);

impl Desk {
    /// Reads the charges as kept; whether they were. What the person
    /// typed before a restart isn't known after it, so a wheel of theirs
    /// counts its hold from now.
    pub(super) async fn charge_load(&self) -> bool {
        match self.0.store.charges().await {
            Ok(rows) => {
                let now = crew::now();
                let rows = rows.into_iter().map(|mut c| {
                    if c.wheel == Wheel::Person {
                        c.wheel_since = Some(now);
                    }
                    (c.session, c)
                });
                {
                    let mut st = self.0.state.lock();
                    st.charges.rows = rows.collect();
                    st.charges.loaded = true;
                }
                // What a Codex session started in before is known now.
                self.modes_changed();
                true
            }
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "couldn't read charges; bosses' messages wait until they are"
                );
                false
            }
        }
    }

    /// Whether Desk knows which sessions bosses run.
    pub fn charges_loaded(&self) -> bool {
        self.0.state.lock().charges.loaded
    }

    /// What the boss `id` is called: as the hub's roster says now, which
    /// outlives a restart, else as it was when it took a session on. Never
    /// its id: one with no name of its own is [`crate::crew::UNNAMED_BOSS`].
    pub(super) fn boss_name(&self, id: &str) -> String {
        self.boss_name_in(id, &mut BossNames::default())
    }

    /// [`Self::boss_name`] as one of a listing's, which `asked` is.
    fn boss_name_in(&self, id: &str, asked: &mut BossNames) -> String {
        if let Some(n) = asked.names.get(id) {
            return n.clone();
        }
        let name = self.work_out_boss_name(id, &mut asked.overseer);
        asked.names.insert(id.to_string(), name.clone());
        name
    }

    fn work_out_boss_name(
        &self,
        id: &str,
        overseer: &mut Option<Option<crew::Overseer>>,
    ) -> String {
        let named = |n: &str| !n.trim().is_empty() && n != id;
        let crew = self
            .0
            .line_crew
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        if let Some(crew) = crew {
            if let Some(n) = overseer
                .get_or_insert_with(|| crew.overseer())
                .as_ref()
                .filter(|o| o.id == id && named(&o.name))
                .map(|o| o.name.clone())
                .or_else(|| crew.agent_name(id).filter(|n| named(n)))
            {
                return n;
            }
        }
        let st = self.0.state.lock();
        crew::shown_name(id, st.charges.names.get(id).map(String::as_str), true)
    }

    /// How long the person's input holds the sessions of each boss, by its
    /// agent id, as the hub reads their settings: a boss left out holds
    /// for [`charge::HOLD`].
    pub fn set_holds(&self, holds: HashMap<String, chrono::Duration>) {
        self.0.state.lock().charges.holds = holds;
    }

    /// Why each boss that won't answer what the sessions it runs ask won't,
    /// by its agent id, as the hub reads their settings: a boss left out
    /// answers. The sessions whose badge this changes are shown again.
    pub fn set_unanswering(&self, why: HashMap<String, String>) {
        let changed = {
            let mut st = self.0.state.lock();
            let changed = st.charges.unanswering != why;
            st.charges.unanswering = why;
            changed
        };
        if changed {
            self.charges_waiting_shown();
        }
    }

    /// What a boss holds each session on the person's word for: its
    /// question to them, as the hub's open items say (a session left out
    /// holds on nothing of theirs). The sessions whose badge this changes
    /// are shown again.
    pub fn set_asked_of_you(&self, asked: HashMap<Uuid, String>) {
        let changed: HashSet<Uuid> = {
            let mut st = self.0.state.lock();
            let was = std::mem::replace(&mut st.charges.asked, asked);
            let now = &st.charges.asked;
            was.keys()
                .chain(now.keys())
                .filter(|s| was.get(s) != now.get(s))
                .copied()
                .collect()
        };
        for session in changed {
            if let Ok(view) = self.view(session) {
                self.announce(DeskEvent::Session {
                    session: Box::new(view),
                });
            }
        }
    }

    /// Why each boss isn't woken by what its sessions' turns end asking
    /// (its wake on a finish is off), by agent id, as the hub reads their
    /// settings: a boss left out is. The sessions whose badge this changes
    /// are shown again.
    pub fn set_unwoken(&self, why: HashMap<String, String>) {
        let changed = {
            let mut st = self.0.state.lock();
            let changed = st.charges.unwoken != why;
            st.charges.unwoken = why;
            changed
        };
        if changed {
            self.charges_waiting_shown();
        }
    }

    /// The request `approval` of `session` was given to its boss, whose
    /// turn left it open: the person's to answer now, as its badge says.
    pub fn leave_to_person(&self, session: Uuid, approval: Uuid) {
        // Shown again only when it is newly the person's: leaving it to them
        // again changes nothing anyone sees.
        let newly = {
            let mut st = self.0.state.lock();
            let open = st
                .live
                .get(&session)
                .and_then(|l| l.pending.as_ref())
                .is_some_and(|p| p.id == approval);
            open && {
                // Only what is still open anywhere is kept.
                let pending: std::collections::HashSet<Uuid> = st
                    .live
                    .values()
                    .filter_map(|l| l.pending.as_ref().map(|p| p.id))
                    .collect();
                st.charges.left.retain(|id| pending.contains(id));
                st.charges.left.insert(approval)
            }
        };
        if newly {
            if let Ok(view) = self.view(session) {
                self.announce(DeskEvent::Session {
                    session: Box::new(view),
                });
            }
        }
    }

    /// Shows again each session a boss runs that waits on a request or
    /// on what it asked, as who it waits on may have changed.
    fn charges_waiting_shown(&self) {
        let views: Vec<SessionView> = {
            let st = self.0.state.lock();
            st.charges
                .rows
                .values()
                .filter(|c| c.live())
                .filter_map(|c| st.records.get(&c.session).map(|r| Self::view_of(&st, r)))
                .filter(|v| {
                    v.pending.is_some()
                        || matches!(v.state, SessionState::Asking | SessionState::Blocked)
                })
                .collect()
        };
        for view in views {
            self.announce(DeskEvent::Session {
                session: Box::new(view),
            });
        }
    }

    /// Why what `view` waits on is the person's to answer though a boss
    /// runs it, if it is: they drive it, only its terminal can answer it,
    /// its boss won't answer requests, its boss left it to them, or its
    /// boss holds it on the person's word, and what it asks them. None
    /// while its boss has it, and when no boss runs it.
    pub(super) fn waits_on_you(st: &super::State, view: &SessionView) -> Option<String> {
        Self::waits_on_your_answer(st, view).or_else(|| {
            let c = st.charges.rows.get(&view.id).filter(|c| c.live())?;
            let asked = st.charges.asked.get(&view.id)?;
            Some(format!("{} asks you: {asked}", Self::boss_called(st, c)))
        })
    }

    /// What its boss calls itself, for what the person reads.
    fn boss_called(st: &super::State, c: &Charge) -> String {
        st.charges
            .names
            .get(&c.boss)
            .cloned()
            .unwrap_or_else(|| "Your boss".into())
    }

    /// [`Self::waits_on_you`] for what `view` asks: a request, or a
    /// question its turn ended on.
    fn waits_on_your_answer(st: &super::State, view: &SessionView) -> Option<String> {
        let c = st.charges.rows.get(&view.id).filter(|c| c.live())?;
        // A question its turn ended asking: the person's where they drive
        // it, its boss won't answer, or isn't woken by it. A stop with no
        // request is a dialog only its terminal answers.
        let Some(p) = view.pending.as_ref() else {
            return match view.state {
                // Codex says it waits before what it waits on comes, and
                // after Desk answered: it shows in its terminal only once
                // nothing Desk answers has come for a while.
                SessionState::Blocked if view.engine == crate::model::Engine::Codex => None,
                SessionState::Blocked => Some("Only its terminal can answer this.".into()),
                SessionState::Asking if Self::wheel_now(st, c).person() => {
                    Some("You're driving it.".into())
                }
                SessionState::Asking => st
                    .charges
                    .unanswering
                    .get(&c.boss)
                    .or_else(|| st.charges.unwoken.get(&c.boss))
                    .cloned(),
                _ => None,
            };
        };
        let name = Self::boss_called(st, c);
        if Self::wheel_now(st, c).person() {
            return Some("You're driving it.".into());
        }
        if !p.answerable {
            return Some(match (p.cli_dialog(), &p.why) {
                (true, Some(why)) => why.clone(),
                _ => "Only its terminal can answer this.".into(),
            });
        }
        // Desk wasn't sent it whole, so its boss is never given it.
        if p.request.is_none() {
            return Some(format!("{name} isn't given this one: you decide."));
        }
        if let Some(why) = st.charges.unanswering.get(&c.boss) {
            return Some(why.clone());
        }
        if st.charges.left.contains(&p.id) {
            return Some(format!("{name} left this to you."));
        }
        None
    }

    /// The boss that has `view` now, by name: a live charge, the boss at
    /// the wheel, and nothing it waits on the person's
    /// ([`Self::waits_on_you`], already set on `view`). None when no boss
    /// runs it.
    pub(super) fn boss_has(st: &super::State, view: &SessionView) -> Option<String> {
        let c = st.charges.rows.get(&view.id).filter(|c| c.live())?;
        if view.waits_on_you.is_some() || Self::wheel_now(st, c).person() {
            return None;
        }
        Some(Self::boss_called(st, c))
    }

    /// Whether a boss has session `id` now ([`Self::boss_has`]): what of it
    /// would call for the person goes to that boss first.
    pub fn boss_has_it(&self, id: Uuid) -> bool {
        self.view(id).is_ok_and(|v| v.boss_has.is_some())
    }

    /// The repositories each boss acting fully may ship in, by its agent
    /// id, as the hub reads their settings and spend: a boss left out
    /// doesn't act fully anywhere.
    pub fn set_full(&self, full: HashMap<String, charge::FullGrant>) {
        let changed = {
            let mut st = self.0.state.lock();
            let changed = st.charges.full != full;
            st.charges.full = full;
            changed
        };
        // A boss no longer unbound: its sessions go back to their own modes.
        if changed {
            self.modes_changed();
        }
    }

    /// Each boss's Act fully budget and today's real money spent against
    /// it, by agent id, as the hub reads them: the Floor and the boss's
    /// settings show it.
    pub fn set_full_budgets(&self, budgets: HashMap<String, crate::floor::FullBudget>) {
        self.0.state.lock().charges.full_budgets = budgets;
    }

    /// `boss`'s Act fully budget and today's real money, when it has one.
    pub fn full_budget_of(&self, boss: &str) -> Option<crate::floor::FullBudget> {
        self.0.state.lock().charges.full_budgets.get(boss).cloned()
    }

    /// Who judges where a boss acts fully, each time it is asked: the
    /// hub's crew. Without one, no boss served from a grant does, and the
    /// hub's own as it last said.
    pub fn judge_full_with(&self, judge: std::sync::Arc<dyn charge::FullJudge>) {
        *self.0.full_judge.lock() = Some(judge);
    }

    /// Where `boss` acts fully now; nowhere when it doesn't.
    pub(crate) fn full_of(&self, boss: &str) -> charge::FullGrant {
        self.full_grant(boss).unwrap_or_default()
    }

    /// Whether `boss` acts fully now.
    pub fn acts_fully(&self, boss: &str) -> bool {
        self.full_grant(boss).is_some()
    }

    /// Where `boss` acts fully now, when it does: a boss served from a
    /// grant judged afresh, each time ([`charge::FullJudge`]), the hub's
    /// own as it last said.
    fn full_grant(&self, boss: &str) -> Option<charge::FullGrant> {
        if crate::grant::is_served(boss) {
            let judge = self.0.full_judge.lock().clone();
            return judge.and_then(|j| j.full_of(boss));
        }
        self.0.state.lock().charges.full.get(boss).cloned()
    }

    /// Whether `boss` acts fully in the repository session `id` works in:
    /// its own folder's, named in `[oversight.full] repos`.
    pub fn acts_fully_in(&self, id: Uuid, boss: &str) -> bool {
        let grant = self.full_of(boss);
        let Ok(view) = self.view(id) else {
            return false;
        };
        // Anywhere, every session's folder is its to ship in.
        if grant.anywhere {
            return true;
        }
        let named = grant.repos;
        if named.is_empty() {
            return false;
        }
        let home = self.0.boss_bounds.lock().as_ref().map(|b| b.home.clone());
        let Some(home) = home else {
            return false;
        };
        let own = charge::own_folder(std::path::Path::new(&view.cwd));
        repo_of_own(&own).is_some_and(|r| r.named(&named, &home))
    }

    /// The repository session `id` works in, as its `origin` names it
    /// (`owner/name`, lowercased): what a preference scoped to a
    /// repository covers. `None` when it works in none (or it isn't here).
    pub fn repo_of_session(&self, id: Uuid) -> Option<String> {
        Self::repo_of_folder(&self.view(id).ok()?.cwd)
    }

    /// The repository `folder` here is a checkout of, as its `origin` names
    /// it (`owner/name`, lowercased). `None` when it is none.
    pub fn repo_of_folder(folder: &str) -> Option<String> {
        Self::origin_of_folder(folder).map(|r| r.path)
    }

    /// The repository session `id`'s folder is a checkout of, with the host
    /// its `origin` names.
    pub fn origin_of_session(&self, id: Uuid) -> Option<charge::RepoName> {
        Self::origin_of_folder(&self.view(id).ok()?.cwd)
    }

    /// The repository `folder` here is a checkout of, with the host its
    /// `origin` names.
    pub fn origin_of_folder(folder: &str) -> Option<charge::RepoName> {
        let own = charge::own_folder(std::path::Path::new(folder));
        git_line_within(
            &own,
            &["remote", "get-url", "origin"],
            Duration::from_secs(2),
        )
        .and_then(|o| charge::repo_name(&o))
    }

    /// How long the person's input holds a session `boss` runs, as the hub
    /// last said.
    pub fn hold_for(&self, boss: &str) -> chrono::Duration {
        Self::hold_of(&self.0.state.lock(), boss)
    }

    /// How long the person's input holds session `id`: the hold of the
    /// boss that runs it, [`charge::HOLD`] when none does.
    pub(super) fn hold_on(st: &super::State, id: Uuid) -> chrono::Duration {
        st.charges
            .rows
            .get(&id)
            .map_or(charge::HOLD, |c| Self::hold_of(st, &c.boss))
    }

    /// How long the person's input holds a session `boss` runs.
    fn hold_of(st: &super::State, boss: &str) -> chrono::Duration {
        st.charges.holds.get(boss).copied().unwrap_or(charge::HOLD)
    }

    /// The person is writing to `id` in Desk's composer (a draft changed,
    /// not yet sent): it counts as their input, as a keystroke in its
    /// terminal does, so the boss doesn't answer underneath them. Desk's
    /// window says so at most every [`charge::TYPING_EVERY`] while they type.
    pub fn person_typing(&self, id: Uuid) -> Result<(), DeskError> {
        self.view(id)?;
        self.person_drove(id);
        Ok(())
    }

    /// The person gave `id` a prompt or wrote to it: they take its wheel.
    pub(super) fn person_drove(&self, id: Uuid) {
        let held = {
            let mut st = self.0.state.lock();
            st.charges.driven.insert(id, Utc::now());
            // A plan its boss approved is the person's to approve now.
            if let Some(l) = st.live.get_mut(&id) {
                l.plan_approved = None;
            }
            // Codex's question held for its boss is theirs now, in front or
            // waiting behind another ask.
            if let Some((_, q)) = st.live.get_mut(&id).and_then(|l| l.codex_question.as_mut()) {
                q.answerable = false;
            }
            st.live.get(&id).and_then(|l| {
                l.pending
                    .as_ref()
                    .filter(|p| {
                        p.answerable
                            && (l.holder().is_some_and(|h| h.question)
                                || l.codex_question.as_ref().is_some_and(|(_, q)| q.id == p.id))
                    })
                    .map(|p| p.id)
            })
        };
        // A question held for its boss is theirs now: its dialog opens.
        if let Some(p) = held {
            self.release_dialog(id, p);
        }
    }

    /// The questions sessions' dialogs ask that wait behind another ask:
    /// still open, though not what their sessions wait on now.
    pub fn questions_behind(&self) -> Vec<Uuid> {
        self.0
            .state
            .lock()
            .live
            .values()
            .filter_map(|l| l.open_question.as_ref().map(|(q, _)| q.id))
            .collect()
    }

    /// Lets session `id`'s question `pending`, held at its start for its
    /// boss, go to its dialog: the person answers it there.
    pub fn release_dialog(&self, id: Uuid, pending: Uuid) -> bool {
        let answer = {
            let mut st = self.0.state.lock();
            let Some(l) = st.live.get_mut(&id) else {
                return false;
            };
            match l
                .pending
                .as_mut()
                .filter(|p| p.id == pending && p.answerable)
            {
                Some(p) => {
                    p.answerable = false;
                    // Codex's question, kept for when what it asks in front ends.
                    if let Some((_, q)) = l.codex_question.as_mut().filter(|(_, q)| q.id == pending)
                    {
                        q.answerable = false;
                    }
                    l.answer.take()
                }
                // One waiting behind the one shown goes the same way.
                None => l
                    .behind
                    .iter_mut()
                    .find(|b| b.pending.id == pending && b.pending.answerable)
                    .and_then(|b| {
                        b.pending.answerable = false;
                        b.answer.take()
                    }),
            }
        };
        let Some(a) = answer else {
            return false;
        };
        tracing::info!(session = %id, %pending, "a request held for its boss goes to its terminal");
        let _ = a.send(crate::claude::ask_in_terminal());
        self.change(id, |_, _| {});
        true
    }

    /// When the person last gave session `id` input ([`Self::last_input`]).
    pub fn last_input_of(&self, id: Uuid) -> Option<DateTime<Utc>> {
        Self::last_input(&self.0.state.lock(), id)
    }

    /// When the person last gave `id` input: typed in its terminal, had
    /// their draft put in its prompt, prompted it, or wrote to it.
    pub(super) fn last_input(st: &super::State, id: Uuid) -> Option<DateTime<Utc>> {
        let typed = st
            .live
            .get(&id)
            .and_then(|l| l.pty.typed_at().max(l.pty.draft_at()));
        typed.max(st.charges.driven.get(&id).copied())
    }

    /// `c`'s wheel now, as `st` reads.
    fn wheel_now(st: &super::State, c: &Charge) -> Wheel {
        charge::wheel(
            c,
            Self::last_input(st, c.session),
            Self::hold_of(st, &c.boss),
            Utc::now(),
        )
    }

    fn charge_view(&self, c: &Charge, wheel: Wheel) -> ChargeView {
        self.charge_view_in(c, wheel, &mut BossNames::default())
    }

    fn charge_view_in(&self, c: &Charge, wheel: Wheel, asked: &mut BossNames) -> ChargeView {
        ChargeView {
            session: c.session,
            group: c.group.clone(),
            boss: c.boss.clone(),
            boss_name: self.boss_name_in(&c.boss, asked),
            how: c.how,
            wheel,
            wheel_since: c.wheel_since,
            hold_minutes: self.hold_for(&c.boss).num_minutes(),
            since: c.since,
            released_at: c.released_at,
            released_by: c.released_by,
        }
    }

    /// `id`'s charge, released or not.
    pub fn charge_of(&self, id: Uuid) -> Option<Charge> {
        self.0.state.lock().charges.rows.get(&id).cloned()
    }

    /// Whether the person took `id` back from the boss that ran it: no
    /// boss acts on it, in any way, until they hand it to one again. Every
    /// boss still sees it. One its boss (or Desk, for a boss gone or a
    /// group with a boss of its own) let go is the usual rules', as before.
    pub fn taken_back(&self, id: Uuid) -> bool {
        self.charge_of(id).as_ref().is_some_and(Charge::taken_back)
    }

    /// What Desk shows of the charges: every live one, and every one let
    /// go of a session Desk still has (`releasedAt`, `releasedBy`), so a
    /// session the person took back shows as theirs across restarts until
    /// they hand it to a boss again.
    pub fn charges_shown(&self) -> Vec<ChargeView> {
        let rows: Vec<(Charge, Wheel)> = {
            let st = self.0.state.lock();
            st.charges
                .rows
                .values()
                .filter(|c| c.live() || st.records.contains_key(&c.session))
                .map(|c| (c.clone(), Self::wheel_now(&st, c)))
                .collect()
        };
        self.listed_views(&rows)
    }

    /// Every live charge, with its boss's name and who has the wheel.
    pub fn charges(&self) -> Vec<ChargeView> {
        let live: Vec<(Charge, Wheel)> = {
            let st = self.0.state.lock();
            st.charges
                .rows
                .values()
                .filter(|c| c.live())
                .map(|c| (c.clone(), Self::wheel_now(&st, c)))
                .collect()
        };
        self.listed_views(&live)
    }

    /// One listing of `rows`, oldest first.
    fn listed_views(&self, rows: &[(Charge, Wheel)]) -> Vec<ChargeView> {
        let mut asked = BossNames::default();
        let mut views: Vec<ChargeView> = rows
            .iter()
            .map(|(c, w)| self.charge_view_in(c, *w, &mut asked))
            .collect();
        views.sort_by_key(|v| v.since);
        views
    }

    /// The sessions `boss` runs now, oldest first: [`Self::charges`] for a
    /// caller that shows no name, which asks the hub nothing.
    pub fn sessions_of(&self, boss: &str) -> Vec<Uuid> {
        let st = self.0.state.lock();
        let mut live: Vec<&Charge> = st
            .charges
            .rows
            .values()
            .filter(|c| c.live() && c.boss == boss)
            .collect();
        live.sort_by_key(|c| c.since);
        live.iter().map(|c| c.session).collect()
    }

    /// Who drives `id` now, while a boss runs it.
    pub fn wheel_of(&self, id: Uuid) -> Option<Wheel> {
        let st = self.0.state.lock();
        let c = st.charges.rows.get(&id).filter(|c| c.live())?;
        Some(Self::wheel_now(&st, c))
    }

    /// Whether the person is in control of `id` for a question it asks:
    /// they gave it input (typed in its terminal or Desk's composer,
    /// prompted it, wrote to it) less than `gap` ago, or they pinned its
    /// wheel. A session a boss runs counts only input since the boss last
    /// had its wheel, as its wheel does; one it only oversees, any. The
    /// boss stays silent on its questions while this holds. `gap` is never
    /// shorter than the hold (the hub's `answer_gap` makes sure), so an answer is
    /// never queued behind the person's wheel.
    pub fn person_in_control(&self, id: Uuid, gap: chrono::Duration) -> bool {
        let st = self.0.state.lock();
        let input = Self::last_input(&st, id);
        match st.charges.rows.get(&id).filter(|c| c.live()) {
            Some(c) => charge::wheel(c, input, gap, Utc::now()).person(),
            None => input.is_some_and(|t| Utc::now() - t < gap),
        }
    }

    /// The sessions whose dialog questions an Act fully boss answers itself,
    /// and how long the person's input there keeps them theirs: said by the
    /// hub as it sweeps.
    pub fn set_dialog_answerers(&self, dialogs: HashMap<Uuid, DialogAnswerer>) {
        self.set_dialog_answerers_of(dialogs, HashSet::new());
    }

    /// [`Self::set_dialog_answerers`], with the sessions the hub looked at
    /// to say it (`seen`): one of them it left out isn't held, at once.
    pub fn set_dialog_answerers_of(
        &self,
        dialogs: HashMap<Uuid, DialogAnswerer>,
        seen: HashSet<Uuid>,
    ) {
        {
            let mut st = self.0.state.lock();
            st.charges.dialogs = dialogs;
            st.charges.dialogs_seen = seen;
            st.charges.dialogs_said += 1;
            st.charges.dialogs_at = Some(std::time::Instant::now());
        }
        self.release_held_for_person();
    }

    /// How many times the hub has said which sessions an Act fully boss
    /// answers since Desk started (it says so each sweep).
    pub(super) fn answerers_said(&self) -> u64 {
        self.0.state.lock().charges.dialogs_said
    }

    /// Whether `id`'s permission requests are held for its Act fully boss
    /// whatever its approvals say: its boss answers them, and the person
    /// isn't in control of it. As for its dialog's questions.
    pub(super) fn holds_requests_for_boss(&self, id: Uuid) -> bool {
        // The hub says which each sweep (two seconds): a word long stale
        // (its crew stopped) holds nothing new.
        let fresh = self
            .0
            .state
            .lock()
            .charges
            .dialogs_at
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(15));
        fresh && self.holds_dialog_for_boss(id)
    }

    /// The permission requests held for an Act fully boss in sessions whose
    /// terminal asks them (approvals = terminal) that are no longer its: the
    /// person took control, or Act fully isn't in force for it now. Each
    /// goes to Claude Code's own dialog, as the person set it to.
    fn release_held_for_person(&self) {
        let terminal: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.live
                .keys()
                .copied()
                .filter(|id| {
                    st.records
                        .get(id)
                        .is_some_and(|r| r.approvals != crate::model::Approvals::Desk)
                })
                .collect()
        };
        for id in terminal {
            if self.holds_requests_for_boss(id) {
                continue;
            }
            let answers = {
                let mut st = self.0.state.lock();
                let Some(l) = st.live.get_mut(&id) else {
                    continue;
                };
                let mut answers = Vec::new();
                // A dialog's question held at its start is `answer`'s to let go.
                let question = l.holder().is_some_and(|h| h.question);
                if !question {
                    if let Some(a) = l.answer.take() {
                        if let Some(p) = l.pending.as_mut() {
                            p.answerable = false;
                        }
                        answers.push(a);
                    }
                }
                for b in l.behind.iter_mut().filter(|b| !b.raised.question) {
                    if let Some(a) = b.answer.take() {
                        b.pending.answerable = false;
                        answers.push(a);
                    }
                }
                answers
            };
            if answers.is_empty() {
                continue;
            }
            tracing::info!(session = %id, requests = answers.len(), "requests held for the boss go to the terminal: the person took control, or Act fully ended");
            for a in answers {
                let _ = a.send(crate::claude::ask_in_terminal());
            }
            self.change(id, |_, _| {});
        }
    }

    /// Lets session `id`'s request `pending`, held for its boss, go to the
    /// terminal when that is where its approvals are asked (the boss left
    /// it to the person, or Act fully ended meanwhile); one asked in Desk
    /// stays on its card.
    pub fn let_go(&self, id: Uuid, pending: Uuid) -> bool {
        let terminal = self
            .0
            .state
            .lock()
            .records
            .get(&id)
            .is_some_and(|r| r.approvals != crate::model::Approvals::Desk);
        terminal && self.release_dialog(id, pending)
    }

    /// Whether the hub hasn't said which sessions its bosses answer for
    /// [`HELD_STALE`]: its decide loop stopped or wedged.
    pub(super) fn answerers_stale(&self) -> bool {
        self.0
            .state
            .lock()
            .charges
            .dialogs_at
            .is_none_or(|at| at.elapsed() >= super::HELD_STALE)
    }

    /// Whether the hub's last word on which sessions a boss answers looked
    /// at `id`: then it says for certain whether `id` is held.
    pub(super) fn answerers_saw(&self, id: Uuid) -> bool {
        self.0.state.lock().charges.dialogs_seen.contains(&id)
    }

    /// Whether `id`'s next dialog question is held for its boss to answer:
    /// an Act fully boss answers its questions, and the person isn't in
    /// control of it.
    pub(super) fn holds_dialog_for_boss(&self, id: Uuid) -> bool {
        let gap = self.0.state.lock().charges.dialogs.get(&id).map(|a| a.gap);
        gap.is_some_and(|gap| !self.person_in_control(id, gap))
    }

    /// Whether `boss` is the Act fully boss `id`'s requests are held for
    /// now ([`Self::holds_requests_for_boss`]): no other boss presses keys
    /// in its terminal.
    pub(super) fn holds_requests_for(&self, id: Uuid, boss: &str) -> bool {
        // Checked now too, not only as the last sweep said: a session
        // another boss has taken on since, or a boss no longer at Act
        // fully, is no longer this one's.
        let charged_to_another = self
            .charge_of(id)
            .filter(Charge::live)
            .is_some_and(|c| c.boss != boss);
        if charged_to_another || !self.boss_unbound(boss) {
            return false;
        }
        let ours = self
            .0
            .state
            .lock()
            .charges
            .dialogs
            .get(&id)
            .is_some_and(|a| a.boss == boss);
        ours && self.holds_requests_for_boss(id)
    }

    /// Whether what `id` waits on is a question its dialog asks the person
    /// (Claude's AskUserQuestion or plan, Codex's question or an MCP
    /// server's), not a permission request.
    pub fn asks_in_dialog(&self, id: Uuid) -> bool {
        let st = self.0.state.lock();
        st.live.get(&id).is_some_and(Live::asks_in_dialog)
    }

    /// Whether session `id` still asks `question`, a question of its
    /// dialog's: shown, or behind another ask.
    pub fn dialog_open(&self, id: Uuid, question: Uuid) -> bool {
        let st = self.0.state.lock();
        st.live.get(&id).is_some_and(|l| {
            l.pending.as_ref().is_some_and(|p| p.id == question)
                || l.open_question
                    .as_ref()
                    .is_some_and(|(q, _)| q.id == question)
                || l.codex_question
                    .as_ref()
                    .is_some_and(|(_, q)| q.id == question)
        })
    }

    /// Whether session `id`'s `question` is still held for its boss to
    /// answer: shown, or Codex's waiting behind its approval. A Claude
    /// question behind another ask has lost its hold, and its dialog's is it.
    pub fn question_held(&self, id: Uuid, question: Uuid) -> bool {
        let st = self.0.state.lock();
        st.live.get(&id).is_some_and(|l| {
            l.pending
                .as_ref()
                .is_some_and(|p| p.id == question && p.answerable)
                || l.codex_question
                    .as_ref()
                    .is_some_and(|(_, q)| q.id == question && q.answerable)
        })
    }

    /// Whether the person has the wheel of `id`, which a boss runs: its
    /// boss's messages to it wait.
    pub(crate) fn person_driving(&self, id: Uuid) -> bool {
        // Not knowing who drives, it is held.
        !self.charges_loaded() || self.wheel_of(id).is_some_and(Wheel::person)
    }

    /// Where a boss's answers for its sessions are judged, as the hub
    /// running it says.
    /// Desk's own run folder is always withheld: its sessions' sockets and
    /// token pipes, and each Devin session's hook token and config copy,
    /// which a boss writing could answer for Desk or launder settings
    /// through.
    pub fn boss_bounds_with(&self, mut bounds: charge::Bounds) {
        let run = &self.0.opts.run_dir;
        bounds
            .withheld
            .push(crate::computer::boss::resolve_real(run).unwrap_or_else(|| run.clone()));
        *self.0.boss_bounds.lock() = Some(bounds);
    }

    /// Every agent's own settings files, as the hub serves them now: no
    /// boss allows a session to read or change them, wherever they are.
    pub fn withhold_agent_settings(&self, paths: Vec<std::path::PathBuf>) {
        self.0.state.lock().charges.agent_settings = paths;
    }

    /// Whether `boss` may answer `id`'s open request `approval` itself; why
    /// not, in the person's words, when it may not. Where it acts fully,
    /// what ships is its to allow too.
    pub fn boss_answerable(
        &self,
        id: Uuid,
        approval: Uuid,
        boss: &str,
    ) -> Result<(), charge::Irreversible> {
        let Some(pending) = self.pending_of(id, approval) else {
            return Err(charge::Irreversible("already answered".into()));
        };
        self.boss_judges(id, &pending, boss)
    }

    /// Which of the three things that stay checked at Act fully the reason
    /// `why` Desk's own check gives for refusing a call ([`charge::answerable`])
    /// says: it reads secrets or credentials, sends data somewhere new, or
    /// changes an agent's own settings or limits.
    fn risk_in(why: &str) -> Option<&'static str> {
        use crate::computer::boss::{SECRETS, SETTINGS};
        use crate::never::Never;
        if why == SECRETS || why == Never::Secrets.why() {
            Some("it reads secrets or credentials")
        } else if why == SETTINGS || why == Never::OwnLimits.why() {
            Some("it changes an agent's own settings or limits")
        } else if why == Never::WaysOut.why() || why.contains("sends ") {
            Some("it sends data somewhere new")
        } else {
            None
        }
    }

    /// Why `id`'s open request `approval` is one a boss acting fully still
    /// has checked by its model, though everything else is allowed at once:
    /// it reads or exports secrets or credentials (a vault read, an
    /// `.env`-type file), sends data off the person's machines to somewhere
    /// new, or changes an agent's own settings or permissions. None for any
    /// other, and for one Desk can't read.
    pub fn risk_why(&self, id: Uuid, approval: Uuid, boss: &str) -> Option<String> {
        if self.touches_agent_settings(id, approval) {
            return Some("it changes an agent's own settings or limits".into());
        }
        let pending = self.pending_of(id, approval)?;
        if pending
            .request
            .as_ref()
            .is_some_and(|r| mcp_secret_tool(&r.tool))
        {
            return Some("it reads secrets or credentials".into());
        }
        let why = self.boss_judges(id, &pending, boss).err()?;
        Self::risk_in(&why.0).map(str::to_string)
    }

    /// Whether `id` may be run by a boss served from a grant: it isn't
    /// running, or its CLI was launched with the pre-tool hook that fails
    /// closed. One already running with the person's hook (which lets a
    /// call go on when Desk can't answer) is restarted for it first.
    pub fn servable_launch(&self, id: Uuid) -> bool {
        self.0
            .state
            .lock()
            .live
            .get(&id)
            .is_none_or(|l| l.fail_closed)
    }

    /// Whether a boss served from a grant runs `id` now.
    pub fn served_runs(&self, id: Uuid) -> bool {
        self.charge_of(id)
            .filter(Charge::live)
            .is_some_and(|c| crate::grant::is_served(&c.boss))
    }

    /// What becomes of a tool call of `id`, a session a boss served from a
    /// grant runs, before it runs: none when Desk judges it safe, as it
    /// would for that boss's answer to it ([`Self::boss_judges`]). Every
    /// call is judged so, sub-agents' too, whatever the person's own allow
    /// rules say: their rules are for the person, not for the boss. One
    /// Desk doesn't judge safe is refused, or, while that boss is at Act
    /// fully in force, asked, so its boss decides it as any request
    /// (never allowed by this). One that would run or be asked but for its
    /// boss's home not being heard from is to wait ([`ServedCheck::Wait`]):
    /// it doesn't run either.
    pub fn served_refuses(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
        cwd: Option<String>,
        mode: Option<crate::mode::Mode>,
    ) -> Option<ServedCheck> {
        let boss = self.charge_of(id).filter(Charge::live)?.boss;
        if !crate::grant::is_served(&boss) {
            return None;
        }
        #[cfg(test)]
        self.0
            .served_judged
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let own_machine = crate::grant::is_home(&boss) && self.full_of(&boss).unbound;
        let pending = crate::model::PendingApproval {
            id: Uuid::nil(),
            tool: tool.to_string(),
            detail: String::new(),
            since: Utc::now(),
            answerable: false,
            choices: Vec::new(),
            why: None,
            options: None,
            request: Some(crate::model::Request {
                tool: tool.to_string(),
                input: input.clone(),
                cwd,
                read_only: false,
            }),
            call: None,
            agent: None,
            cli_session: None,
        };
        let why = self.boss_judges(id, &pending, &boss).err()?;
        // The person's own machine at Act fully: only what reads secrets,
        // sends data somewhere new or changes an agent's own settings is
        // held for its boss ([`Self::risk_why`]). The rest runs where the
        // session's mode doesn't ask; where it asks, it is asked of the
        // boss as any request, which allows it at once unless the person
        // has standing directives.
        let asks = self.served_asks(id, &boss, mode);
        if own_machine && !asks && Self::risk_in(&why.0).is_none() && !mcp_secret_tool(tool) {
            return None;
        }
        // It would have run, or been asked, had its boss's home been heard
        // from in time: not the person's to answer, and not run.
        let with_word =
            asks_in(mode) || (Self::risk_in(&why.0).is_none() && !mcp_secret_tool(tool));
        if !asks && with_word && crate::grant::is_home(&boss) {
            let judge = self.0.full_judge.lock().clone();
            if let Some(back) = judge.and_then(|j| j.held_back(&boss, id)) {
                return Some(ServedCheck::Wait(back.why()));
            }
        }
        Some(match asks {
            true => ServedCheck::Ask(format!(
                "A boss on another hub runs this session, and this call {}: its boss decides it.",
                why.0
            )),
            false => ServedCheck::Deny(format!(
                "A boss on another hub runs this session, and this call {}: it needs the person, \
                 in Desk.",
                why.0
            )),
        })
    }

    /// Holds `id`'s call of `tool` with `input`, whose hook came at `came`,
    /// while all it lacks is its boss's home being heard from
    /// ([`ServedCheck::Wait`]), until [`HOME_WAIT`] after it came: a link
    /// that pauses for a moment then stops no session. Nothing is decided
    /// here: the call is judged once to see whether it waits at all, then
    /// only whether its home is heard is looked at, and the call is judged
    /// afresh after. When it may have waited, by when all that is still to
    /// be read for it must be ([`HOOK_BY`]); and, its home still not heard
    /// from, that it doesn't run, which is then its answer: judged again, a
    /// word come just now could let it by checks passed over without it
    /// ([`Self::ship_check`]).
    pub(crate) async fn wait_for_home(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
        came: tokio::time::Instant,
    ) -> Option<(tokio::time::Instant, Option<ServedCheck>)> {
        let boss = self.charge_of(id).filter(Charge::live)?.boss;
        if !crate::grant::is_home(&boss) {
            return None;
        }
        // Clocks too far apart don't come right in a few seconds: not waited
        // for.
        let unheard = || {
            let judge = self.0.full_judge.lock().clone();
            !self.full_of(&boss).unbound
                && judge
                    .and_then(|j| j.held_back(&boss, id))
                    .is_some_and(|back| back != charge::HeldBack::ClocksApart)
        };
        if !unheard() {
            return None;
        }
        let until = came + HOOK_BY;
        let judged = self.served_check(id, tool, input, Some(until)).await;
        if !matches!(judged, Some(ServedCheck::Wait(_))) {
            return Some((until, None));
        }
        let mut waiting = unheard();
        while waiting && came.elapsed() < HOME_WAIT {
            tokio::time::sleep(HOME_WAIT_EVERY).await;
            waiting = unheard();
        }
        let heard = self.full_of(&boss).unbound;
        tracing::info!(%id, tool, waited_ms = came.elapsed().as_millis() as u64, heard, "a session's call waited for its boss's home to be heard from");
        Some((until, judged.filter(|_| waiting)))
    }

    /// [`Self::served_refuses`] of `id`'s call in the mode it runs in now.
    /// With `until`, one not judged by then doesn't run
    /// ([`ServedCheck::Wait`]).
    pub(crate) async fn served_check(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
        until: Option<tokio::time::Instant>,
    ) -> Option<ServedCheck> {
        let mode = self.0.state.lock().modes_seen.get(&id).copied();
        let Some(until) = until else {
            return self.served_refuses(id, tool, input, None, mode);
        };
        let (desk, tool, input) = (self.clone(), tool.to_string(), input.clone());
        let judging =
            tokio::task::spawn_blocking(move || desk.served_refuses(id, &tool, &input, None, mode));
        match tokio::time::timeout_at(until, judging).await {
            Ok(Ok(judged)) => judged,
            _ => {
                tracing::warn!(%id, "a session's call wasn't judged in time after its boss's home was waited for: it doesn't run");
                Some(ServedCheck::Wait(NOT_READ_IN_TIME.into()))
            }
        }
    }
}

impl Desk {
    /// [`Self::shipped`]. With `until`, a call whose checks aren't read by
    /// then doesn't run ([`ServedCheck::Wait`]): being cut short is never
    /// taken as GitHub having nothing against it.
    pub(crate) async fn ship_check_by(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
        until: Option<tokio::time::Instant>,
    ) -> Shipped {
        read_by(id, until, self.shipped(id, tool, input))
            .await
            .unwrap_or_else(|late| Shipped::Checked(Some(late)))
    }

    /// What becomes of `id`'s merge or push, passed over as its boss `boss`
    /// didn't act fully when it was looked at ([`Shipped::NotFully`]), once
    /// it would run all the same: that boss may act fully by now, or have
    /// since. So it is read as for one that does, whatever is so now: its
    /// checks are never left unread for two looks that said otherwise. One
    /// whose checks aren't read by `until` doesn't run.
    pub(crate) async fn ship_check_late(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
        boss: &str,
        until: tokio::time::Instant,
    ) -> Option<ServedCheck> {
        let command = ships(tool, input)?;
        let group = self.full_of(boss).group;
        let gate = self.ship_gate(id, command, boss, group.as_deref());
        read_by(id, Some(until), gate).await.unwrap_or_else(Some)
    }

    /// What becomes of `id`'s call of `tool` with `input` before it runs,
    /// whatever its mode or its own allow rules say, while a boss acting
    /// fully has it and the person isn't in it: refused, a merge of a pull
    /// request ([`crate::computer::boss::merges_a_pull`]) while a check
    /// failed or still runs at its head, or none ran though one applies
    /// ([`Self::merge_check`]), or its session is held
    /// ([`Self::merge_hold`]); asked, for its boss to decide by the
    /// person's rules, a merge whose checks passed while they may ask for
    /// more ([`Self::merge_asks`]), or a push straight to a default branch
    /// ([`Self::pushes_a_default`]) while they have directives
    /// ([`Self::directed`]). Else it runs: said why, a merge no check
    /// applies to.
    pub(crate) async fn ship_check(
        &self,
        id: Uuid,
        tool: &str,
        input: &serde_json::Value,
    ) -> Option<ServedCheck> {
        match self.shipped(id, tool, input).await {
            Shipped::Checked(checked) => checked,
            Shipped::NotFully(_) => None,
        }
    }

    /// [`Self::ship_check`], and whether it was passed over only because its
    /// boss doesn't act fully, by one look at that.
    async fn shipped(&self, id: Uuid, tool: &str, input: &serde_json::Value) -> Shipped {
        let Some(command) = ships(tool, input) else {
            return Shipped::Checked(None);
        };
        match self.boss_alone(id) {
            None => Shipped::Checked(None),
            Some((boss, None)) => Shipped::NotFully(boss),
            Some((boss, Some(full))) => {
                let gate = self.ship_gate(id, command, &boss, full.group.as_deref());
                Shipped::Checked(gate.await)
            }
        }
    }

    /// What GitHub, and the person's directives for `boss` in `group`, say
    /// of `id`'s `command`, a merge or a push ([`Self::ship_check`]).
    async fn ship_gate(
        &self,
        id: Uuid,
        command: &str,
        boss: &str,
        group: Option<&str>,
    ) -> Option<ServedCheck> {
        let merges = crate::computer::boss::merges_a_pull(command);
        let pending = crate::model::PendingApproval {
            id: Uuid::new_v4(),
            tool: "Bash".into(),
            detail: command.to_string(),
            since: Utc::now(),
            answerable: false,
            choices: Vec::new(),
            why: None,
            options: None,
            request: Some(crate::model::Request {
                tool: "Bash".into(),
                input: serde_json::json!({ "command": command }),
                cwd: None,
                read_only: false,
            }),
            call: None,
            agent: None,
            cli_session: None,
        };
        if merges {
            if let Some((why, instead)) = self.merge_hold(id, Seen::Merges).await {
                return Some(ServedCheck::Deny(format!("{why} {instead}")));
            }
            let none = match self.merge_check(id, &pending).await {
                MergeCheck::Refused(why) => {
                    return Some(ServedCheck::Deny(crate::plan::merge_refused(&why)));
                }
                MergeCheck::NoneApply(why) => Some(why),
                MergeCheck::Passed => None,
            };
            return match self.merge_asks_in(id, boss, group).await {
                Some(asks) => Some(ServedCheck::Ask(asks.said(none.as_deref()))),
                None => {
                    none.map(|why| ServedCheck::Say(format!("Desk lets this merge run: {why}.")))
                }
            };
        }
        let desk = self.clone();
        let pushes = tokio::task::spawn_blocking(move || desk.pushes_a_default(id, &pending))
            .await
            .unwrap_or(false);
        (pushes && self.directed_in(boss, group).await)
            .then(|| ServedCheck::Ask(crate::plan::PUSH_DIRECTED.into()))
    }

    /// Whether the person has any standing directive for `boss`, in the
    /// scope it acts fully in: one they answered or wrote, or an order
    /// still open. When they can't be read, it is taken that they have.
    pub async fn directed(&self, boss: &str) -> bool {
        let group = self.full_of(boss).group;
        self.directed_in(boss, group.as_deref()).await
    }

    /// [`Self::directed`], `boss` acting fully in `group`.
    async fn directed_in(&self, boss: &str, group: Option<&str>) -> bool {
        let store = self.store();
        let scope = crate::preference::boss_scope_of(group);
        let (Ok((view, named)), Ok(items)) = (
            store.directive_view(crate::rooms::YOU, &scope).await,
            store.items_not_closed(Some(boss)).await,
        ) else {
            return true;
        };
        crate::directive::context(&view, &named, false).is_some()
            || items.iter().any(|i| {
                i.kind == crate::open_item::OpenKind::Order
                    && i.state == crate::open_item::OpenState::Open
            })
    }

    /// Why a request by `session`, `seen` to merge, is refused whatever its
    /// checks say, and what it does instead: it is under a hold Desk keeps,
    /// or whether it is couldn't be read. None for one that merges nothing.
    pub async fn merge_hold(&self, session: Uuid, seen: Seen) -> Option<(String, &'static str)> {
        if seen == Seen::No {
            return None;
        }
        match self.store().hold_standing(session).await {
            Ok(None) => None,
            Ok(Some(h)) if seen == Seen::Unclear => Some((
                merging::held_unclear_why(h.directive_id),
                merging::HELD_INSTEAD,
            )),
            Ok(Some(h)) => Some((merging::held_why(h.directive_id), merging::HELD_INSTEAD)),
            Err(e) => {
                tracing::warn!(%session, error = %format!("{e:#}"), "a session's hold couldn't be read: its merge isn't allowed");
                Some((merging::HOLD_UNREAD.into(), merging::HOLD_UNREAD_INSTEAD))
            }
        }
    }

    /// Why a merge by `session` whose checks passed is `boss`'s to decide,
    /// never allowed at once; none when nothing of the person's may ask for
    /// more than passed checks.
    pub async fn merge_asks(&self, session: Uuid, boss: &str) -> Option<Asks> {
        let group = self.full_of(boss).group;
        self.merge_asks_in(session, boss, group.as_deref()).await
    }

    /// [`Self::merge_asks`], `boss` acting fully in `group`.
    async fn merge_asks_in(&self, session: Uuid, boss: &str, group: Option<&str>) -> Option<Asks> {
        if self.directed_in(boss, group).await {
            return Some(Asks::Directed);
        }
        if crate::grant::is_served(boss) {
            return Some(Asks::Elsewhere);
        }
        match self.merge_preferences_in(session, group).await {
            Ok(prefs) if prefs.is_empty() => None,
            Ok(_) => Some(Asks::Preferred),
            Err(e) => {
                tracing::warn!(%session, error = %format!("{e:#}"), "the person's preferences couldn't be read: a merge isn't allowed at once");
                Some(Asks::Preferred)
            }
        }
    }

    /// The person's saved preferences for `boss` that may ask for more of a
    /// merge by `session` than passed checks: each that covers it, whatever
    /// it speaks of, but one known to ask for those alone
    /// ([`merging::only_checks`]). Those that speak of merging or reviews
    /// come first, then in the order they win.
    pub async fn merge_preferences(
        &self,
        session: Uuid,
        boss: &str,
    ) -> eyre::Result<Vec<crate::preference::Preference>> {
        let group = self.full_of(boss).group;
        self.merge_preferences_in(session, group.as_deref()).await
    }

    /// [`Self::merge_preferences`] of the boss that acts fully in `group`.
    async fn merge_preferences_in(
        &self,
        session: Uuid,
        group: Option<&str>,
    ) -> eyre::Result<Vec<crate::preference::Preference>> {
        use crate::preference::{boss_scope_of, ranked, PrefScope};
        let scope = boss_scope_of(group);
        let mut prefs: Vec<_> = self
            .store()
            .preferences_of(crate::rooms::YOU, &scope, false)
            .await?
            .into_iter()
            .filter(|p| p.directive.is_none() && !merging::only_checks(p))
            .collect();
        if prefs.is_empty() {
            return Ok(prefs);
        }
        let view = self.view(session).ok();
        let placed = view.is_some();
        let in_group = view.and_then(|v| v.group.map(|g| g.id));
        let repo = match prefs.iter().any(|p| matches!(p.scope, PrefScope::Repo(_))) {
            // Git is asked off the async workers.
            true => {
                let desk = self.clone();
                tokio::task::spawn_blocking(move || desk.repo_of_session(session)).await?
            }
            false => None,
        };
        prefs.retain(|p| {
            // One for a repository may cover a session whose own isn't
            // known, and one for a group a session that can't be read.
            (repo.is_none() && matches!(p.scope, PrefScope::Repo(_)))
                || (!placed && matches!(p.scope, PrefScope::Group(_)))
                || p.scope.covers(in_group.as_deref(), repo.as_deref())
        });
        let mut prefs = ranked(prefs);
        // Stable: each part stays in the order they win.
        prefs.sort_by_key(|p| !speaks_of_it(&p.rule()));
        Ok(prefs)
    }

    /// The person's rules for `boss`, this hub's own, that may ask for more
    /// of a merge than passed checks by a session it runs on another
    /// computer, in its group `group`: their directives too, as that
    /// computer keeps none of either. One for a repository is among them,
    /// whichever it is, as the session's isn't known here.
    pub async fn merge_rules_away(
        &self,
        boss: &str,
        group: &str,
    ) -> eyre::Result<Vec<crate::preference::Preference>> {
        use crate::preference::{boss_scope_of, ranked, PrefScope};
        let scope = boss_scope_of(self.full_of(boss).group.as_deref());
        let prefs = self
            .store()
            .preferences_of(crate::rooms::YOU, &scope, false)
            .await?
            .into_iter()
            .filter(|p| !merging::only_checks(p))
            .filter(|p| matches!(p.scope, PrefScope::Repo(_)) || p.scope.covers(Some(group), None))
            .collect();
        let mut prefs = ranked(prefs);
        prefs.sort_by_key(|p| !speaks_of_it(&p.rule()));
        Ok(prefs)
    }

    /// Whether `pending` merges a pull request, by `gh` or by a connector's
    /// own tool, or Desk can't tell that it doesn't.
    pub fn merge_seen(pending: &crate::model::PendingApproval) -> Seen {
        use crate::computer::boss::{
            looks_like_merges, merges_a_pull, merges_to_check, pull_merges,
        };
        let by_command = |c: &str| {
            if merges_a_pull(c) || !pull_merges(c).is_empty() {
                Seen::Merges
            } else if merges_to_check(c).is_none_or(|m| !m.is_empty()) {
                Seen::Unclear
            } else {
                Seen::No
            }
        };
        let Some(r) = &pending.request else {
            return by_command(&pending.detail);
        };
        let command = r.input["command"].as_str();
        if r.tool != "Bash" {
            return match command {
                _ if !r.read_only && connector_merges(&r.tool) => Seen::Merges,
                Some(c) if looks_like_merges(c) > 0 => Seen::Unclear,
                _ => Seen::No,
            };
        }
        match by_command(command.unwrap_or(&pending.detail)) {
            // What Desk wasn't sent of it may merge.
            Seen::No if r.clipped() => Seen::Unclear,
            seen => seen,
        }
    }

    /// The pull requests `id`'s request `pending` merges, as far as Desk can
    /// tell: by number, by the branch whose open one GitHub says it is, or
    /// as a connector's own tool names it.
    pub async fn merges_named(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Vec<crate::plan::PrRef> {
        use crate::plan::{PrRef, Pull};
        if let Some(r) = pending
            .request
            .as_ref()
            .filter(|r| r.tool != "Bash" && connector_merges(&r.tool))
        {
            let number = ["pullNumber", "pull_number", "number"]
                .iter()
                .find_map(|k| r.input[*k].as_i64());
            let named = (r.input["owner"].as_str(), r.input["repo"].as_str(), number);
            return match named {
                (Some(owner), Some(repo), Some(n)) => vec![PrRef::new(owner, repo, n)],
                _ => Vec::new(),
            };
        }
        let (desk, p) = (self.clone(), pending.clone());
        tokio::task::spawn_blocking(move || {
            let until = std::time::Instant::now() + GITHUB_WITHIN;
            desk.merge_targets(id, &p)
                .into_iter()
                .filter_map(|t| {
                    let t = t.ok()?;
                    let n = match &t.pull {
                        Pull::Number(n) => *n,
                        Pull::Branch(b) => desk.open_pull_of(&t.owner, &t.repo, b, until).ok()?.0,
                    };
                    Some(PrRef::new(&t.owner, &t.repo, n))
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// What `session`, run by `boss`, may do with its own pull request at
    /// Act fully, as every automatic note to it says
    /// ([`crate::merging`]): the strictest of its hold, the person's answer
    /// on merging, and their directives, preferences and open orders that
    /// speak of merging or reviews. One whose hold ended with the person's
    /// answer goes by their rules: what they answered is for its boss to
    /// say. A boss served from another computer keeps them there: they are
    /// the person's rules then, as they are when they can't be read; a hold
    /// kept here is read first either way. A group's boss is read with its
    /// own preferences alone, not the main boss's, as everywhere: one of
    /// those only misses the stricter words.
    pub async fn merging(&self, session: Uuid, boss: &str) -> Merging {
        let read = match self.store().hold_standing(session).await {
            Ok(Some(_)) => return Merging::Held,
            Ok(None) if crate::grant::is_served(boss) => return Merging::Rules,
            // Ended by an answer that may not have reached its boss yet:
            // never as if there had been no hold.
            Ok(None) => match self.merging_read(session, boss).await {
                Ok(Merging::Own) => self.store().hold_closed(session).await.map(|h| match h {
                    Some(_) => Merging::Rules,
                    None => Merging::Own,
                }),
                read => read,
            },
            Err(e) => Err(e),
        };
        match read {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(%session, error = %format!("{e:#}"), "what the person's rules say of merging couldn't be read");
                Merging::Rules
            }
        }
    }

    /// [`Self::merging`] of a session not held, under a boss of this hub's.
    async fn merging_read(&self, session: Uuid, boss: &str) -> eyre::Result<Merging> {
        use crate::preference::PrefScope;
        let store = self.store();
        let you = crate::rooms::YOU;
        let scope = crate::preference::boss_scope_of(self.full_of(boss).group.as_deref());
        let (view, named) = store.directive_view(you, &scope).await?;
        let answered = Merging::answered(
            view.questions
                .iter()
                .find(|q| q.key == "merge")
                .and_then(|q| Some((q.answer.as_deref()?, q.preference_id?)))
                .and_then(|(key, id)| {
                    let p = named.iter().find(|p| p.id == id)?;
                    Some((key, p.then_text.as_str()))
                }),
        );
        if answered != Merging::Own {
            return Ok(answered);
        }
        if view.own.iter().any(|o| speaks_of_it(&o.text)) {
            return Ok(Merging::Rules);
        }
        let prefs: Vec<_> = store
            .preferences_of(you, &scope, false)
            .await?
            .into_iter()
            .filter(|p| p.directive.is_none() && speaks_of_it(&p.rule()))
            .collect();
        if !prefs.is_empty() {
            let group = self.view(session).ok().and_then(|v| v.group.map(|g| g.id));
            let repo = match prefs.iter().any(|p| matches!(p.scope, PrefScope::Repo(_))) {
                // Git is asked off the async workers.
                true => {
                    let desk = self.clone();
                    tokio::task::spawn_blocking(move || desk.repo_of_session(session)).await?
                }
                false => None,
            };
            if prefs
                .iter()
                .any(|p| p.scope.covers(group.as_deref(), repo.as_deref()))
            {
                return Ok(Merging::Rules);
            }
        }
        let ordered = store.items_not_closed(Some(boss)).await?.iter().any(|i| {
            i.kind == crate::open_item::OpenKind::Order
                && i.state == crate::open_item::OpenState::Open
                && speaks_of_it(&i.text)
        });
        Ok(match ordered {
            true => Merging::Rules,
            false => Merging::Own,
        })
    }

    /// Whether `id`'s request `pending` to merge pull requests runs: it
    /// does unless, at the head of one it merges, GitHub has a check
    /// failed or still running ([`crate::plan::merge_gate`]), or has none
    /// at all though one applies to its changes, or may
    /// ([`Self::none_applies`]), read with the person's own `gh`. How it
    /// merges is its own: a merge Desk can't read, or checks GitHub can't
    /// say, are no reason to refuse it.
    pub async fn merge_check(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> MergeCheck {
        let until = std::time::Instant::now() + NONE_WITHIN;
        let (desk, p) = (self.clone(), pending.clone());
        let targets = tokio::task::spawn_blocking(move || desk.merge_targets(id, &p))
            .await
            .unwrap_or_default();
        self.gate_targets(&id.to_string(), targets, until).await
    }

    /// Why `id`'s request `pending` to merge pull requests doesn't run
    /// ([`Self::merge_check`]), when it doesn't.
    pub async fn merge_refused(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Option<String> {
        refusal(self.merge_check(id, pending).await)
    }

    /// The pull request `id`'s request `pending` merges, when merging it is
    /// all the request does, it names it by number and pins its head, and
    /// GitHub says every check there passed; else what of that isn't so.
    /// Unlike [`Self::merge_refused`], what can't be read is no pass.
    pub async fn merge_checked(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Result<crate::plan::CheckedMerge, String> {
        let (desk, p) = (self.clone(), pending.clone());
        tokio::task::spawn_blocking(move || {
            let (command, cwd) = desk
                .command_where(id, &p)
                .ok_or("Desk couldn't read the command or where it runs")?;
            let m = crate::computer::boss::sole_pull_merge(&command).ok_or(
                "it isn't one plain gh pr merge, its values written out, without --auto or --admin, \
                 and nothing else",
            )?;
            let dir = m.dir.as_deref().map_or(cwd.clone(), |d| cwd.join(d));
            // Read where `gh` merges it, as [`Self::merges_told`] does.
            if m.repo
                .as_deref()
                .is_some_and(|r| crate::plan::repo_on_github(r).is_none())
            {
                return Err("it names a repository that isn't on GitHub.com".into());
            }
            let named = m.repo.is_some() || m.pull.as_deref().is_some_and(|p| p.contains('/'));
            if !named && !gh_acts_on_origin(&dir) {
                return Err(
                    "gh may merge it in another repository than origin's: name it with --repo"
                        .into(),
                );
            }
            let target = crate::plan::merge_target(
                &m,
                || git_line(&dir, &["remote", "get-url", "origin"]),
                || None,
            )
            .map_err(|_| "it doesn't name its pull request by number in a repository Desk knows")?;
            let pin = target
                .pin
                .clone()
                .ok_or("it isn't pinned to a full commit with --match-head-commit")?;
            let (pr, head, runs, status) = desk.checks_at_head(&target)?;
            crate::plan::merge_gate(&pr, &head, &runs, &status)?;
            // The session's own folder, never one its command goes to:
            // another session's may be a `cd` away.
            let own = std::path::PathBuf::from(desk.view(id).map_err(|e| e.to_string())?.cwd);
            let checked_out = git_line(&own, &["symbolic-ref", "--short", "-q", "HEAD"]).is_some()
                && git_line(&own, &["rev-parse", "HEAD"]).as_deref() == Some(pin.as_str());
            Ok(crate::plan::CheckedMerge { pr, checked_out })
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    }

    /// Why `id`'s request `pending` doesn't run on a boss's word given after
    /// it was asked, and what its session does instead: it seems to merge a
    /// pull request Desk can't tell
    /// ([`crate::computer::boss::merges_to_check`]), or, at the head of one
    /// it merges, a check failed or is still running, none ran though one
    /// applies to its changes or may ([`Self::none_applies`]), or Desk can't
    /// read them now. Unlike [`Self::merge_refused`], where checks GitHub can't
    /// say are no reason to refuse: the account it merges with may be one
    /// GitHub lets past its required checks.
    pub async fn merge_held(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Option<(String, &'static str)> {
        let until = std::time::Instant::now() + NONE_WITHIN;
        let (desk, p) = (self.clone(), pending.clone());
        let unclear = || {
            Some((
                crate::plan::MERGE_UNCLEAR.to_string(),
                crate::plan::MERGE_PLAINLY,
            ))
        };
        let Ok(Some(targets)) = tokio::task::spawn_blocking(move || desk.merges_told(id, &p)).await
        else {
            return unclear();
        };
        let desk = self.clone();
        tokio::task::spawn_blocking(move || {
            targets.iter().find_map(|t| match desk.checks_at_head(t) {
                Ok((pr, head, runs, status)) => {
                    refusal(desk.checks_allow(&pr, &head, &runs, &status, until))
                        .map(|why| (why, crate::plan::MERGE_INSTEAD))
                }
                Err(why) => {
                    tracing::warn!(session = %id, %why, "a merge's checks weren't read: it isn't allowed");
                    Some((why, crate::plan::MERGE_AGAIN))
                }
            })
        })
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(session = %id, error = %e, "reading a merge's checks failed: it isn't allowed");
            Some((
                "Desk couldn't read its checks.".to_string(),
                crate::plan::MERGE_AGAIN,
            ))
        })
    }

    /// Each pull request `id`'s request `pending` merges, none when one it
    /// seems to merge can't be told.
    fn merges_told(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Option<Vec<crate::plan::MergeTarget>> {
        use crate::plan::{repo_on_github, Pull};
        let Some(r) = &pending.request else {
            let seems = crate::computer::boss::looks_like_merges(&pending.detail) > 0;
            return (!seems).then(Vec::new);
        };
        if r.tool != "Bash" {
            if r.input["command"]
                .as_str()
                .is_some_and(|c| crate::computer::boss::looks_like_merges(c) > 0)
            {
                return None;
            }
            return (!connector_merges(&r.tool)).then(Vec::new);
        }
        if r.clipped() {
            return None;
        }
        let command = r.input["command"].as_str().unwrap_or(&pending.detail);
        let merges = crate::computer::boss::merges_to_check(command)?;
        if merges.is_empty() {
            return Some(Vec::new());
        }
        let (_, cwd) = self.command_where(id, pending)?;
        merges
            .into_iter()
            .map(|m| {
                if m.repo
                    .as_deref()
                    .is_some_and(|r| repo_on_github(r).is_none())
                {
                    return None;
                }
                let dir = match m.dir.as_deref() {
                    None => cwd.clone(),
                    Some(d) => match d.strip_prefix("~") {
                        Ok(rest) => self.commands_home().join(rest),
                        // Another user's home (`~sam`).
                        Err(_) if d.to_string_lossy().starts_with('~') => return None,
                        Err(_) => cwd.join(d),
                    },
                };
                // Where it names none, `gh` picks its repository from its
                // folder's remotes: told only when that is `origin`'s, whose
                // checks are read.
                let named = m.repo.is_some() || m.pull.as_deref().is_some_and(|p| p.contains('/'));
                if !named && !gh_acts_on_origin(&dir) {
                    return None;
                }
                let target = crate::plan::merge_target(
                    &m,
                    || git_line(&dir, &["remote", "get-url", "origin"]),
                    || {
                        git_line(&dir, &["rev-parse", "--abbrev-ref", "HEAD"])
                            .filter(|b| b != "HEAD")
                    },
                )
                .ok()?;
                // Never `gh`'s own placeholders (`{owner}`, `:repo`).
                let plain = |n: &str| {
                    n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                };
                if !plain(&target.owner) || !plain(&target.repo) {
                    return None;
                }
                // GitHub answers, and has none open from its branch here (a
                // fork's, say).
                if let Pull::Branch(b) = &target.pull {
                    let (owner, repo) = (&target.owner, &target.repo);
                    let open = self.github_read(
                        &format!(
                            "repos/{owner}/{repo}/pulls?state=open&per_page=1&head={owner}:{}",
                            branch_query(b)
                        ),
                        std::time::Instant::now() + GITHUB_WITHIN,
                    );
                    if open.is_some_and(|o| o.get(0).is_none()) {
                        return None;
                    }
                }
                Some(target)
            })
            .collect()
    }

    /// The home folder a session's commands run with.
    fn commands_home(&self) -> std::path::PathBuf {
        self.judging_bounds()
            .map(|b| b.home)
            .or_else(|| self.home_folder())
            .unwrap_or_default()
    }

    /// [`Self::merge_refused`] for a merge that isn't a session's: `command`
    /// run in `cwd` (by the overseer agent, or a boss's check on a machine).
    pub async fn command_merge_refused(
        &self,
        command: &str,
        cwd: &std::path::Path,
    ) -> Option<String> {
        let until = std::time::Instant::now() + NONE_WITHIN;
        let (desk, command, cwd) = (self.clone(), command.to_string(), cwd.to_path_buf());
        let targets = tokio::task::spawn_blocking(move || desk.merge_targets_of(&command, &cwd))
            .await
            .unwrap_or_default();
        refusal(self.gate_targets("a command", targets, until).await)
    }

    /// [`Self::merge_refused`] for a merge of `owner/repo`'s pull request
    /// `number` that names no command (GitHub's merge tool, say).
    pub async fn pull_merge_refused(&self, owner: &str, repo: &str, number: i64) -> Option<String> {
        let target = crate::plan::MergeTarget {
            owner: owner.into(),
            repo: repo.into(),
            pull: crate::plan::Pull::Number(number),
            pin: None,
        };
        let until = std::time::Instant::now() + NONE_WITHIN;
        refusal(self.gate_targets("a tool", vec![Ok(target)], until).await)
    }

    /// Whether the merge of all `targets` runs: refused by the first whose
    /// checks don't allow it, and why. A merge Desk can't read, or checks
    /// GitHub can't say, are no reason to refuse it, except beside one
    /// GitHub has no check of: that one goes only by what was read. Their
    /// checks are read at once, so that none waits on another's; whether any
    /// applies, where GitHub has none, is read before `until`. `who` is for
    /// the log.
    async fn gate_targets(
        &self,
        who: &str,
        targets: Vec<Result<crate::plan::MergeTarget, String>>,
        until: std::time::Instant,
    ) -> MergeCheck {
        let (desk, who_owned) = (self.clone(), who.to_string());
        tokio::task::spawn_blocking(move || {
            let desk = &desk;
            let read: Vec<_> = std::thread::scope(|s| {
                let reading: Vec<_> = targets
                    .into_iter()
                    .map(|target| s.spawn(move || target.and_then(|t| desk.checks_at_head(&t))))
                    .collect();
                reading
                    .into_iter()
                    .map(|r| {
                        r.join()
                            .unwrap_or_else(|_| Err("Desk failed as it read them.".into()))
                    })
                    .collect()
            });
            let (mut unchecked, mut unread, mut passed) = (Vec::new(), None, false);
            for one in read {
                match one {
                    Ok((pr, head, runs, status)) if no_checks(&runs, &status) => {
                        unchecked.push((pr, head));
                    }
                    Ok((pr, head, runs, status)) => {
                        if let Err(why) = crate::plan::merge_gate(&pr, &head, &runs, &status) {
                            return MergeCheck::Refused(why);
                        }
                        passed = true;
                    }
                    Err(why) => {
                        unread.get_or_insert(why);
                    }
                }
            }
            match (unchecked.first(), unread) {
                (None, None) => return MergeCheck::Passed,
                (None, Some(why)) => {
                    tracing::warn!(who = %who_owned, %why, "a merge's checks weren't read: it runs");
                    return MergeCheck::Passed;
                }
                (Some((pr, head)), Some(why)) => {
                    return MergeCheck::Refused(format!(
                        "No checks have reported on {pr} at {head}, and Desk couldn't read those \
                         of another merge in the same command: {} Merge each in a command of its \
                         own.",
                        why.trim_end()
                    ));
                }
                (Some(_), None) => {}
            }
            let mut none = Vec::new();
            for (pr, head) in &unchecked {
                match desk.none_applies(pr, head, until) {
                    MergeCheck::NoneApply(why) => none.push(why),
                    other => return other,
                }
            }
            if passed {
                none.push("every check passed on the rest of what it merges".into());
            }
            let why = none.join("; ");
            tracing::info!(who = %who_owned, %why, "a merge runs with no check");
            MergeCheck::NoneApply(why)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(%who, error = %e, "reading a merge's checks failed: it runs");
            MergeCheck::Passed
        })
    }

    /// Whether `pr` merges at `head`, by what GitHub has there: `runs` and
    /// `status` ([`crate::plan::merge_gate`]), or, where that is no check,
    /// whether none applies ([`Self::none_applies`], read before `until`).
    fn checks_allow(
        &self,
        pr: &crate::plan::PrRef,
        head: &str,
        runs: &[serde_json::Value],
        status: &serde_json::Value,
        until: std::time::Instant,
    ) -> MergeCheck {
        if !no_checks(runs, status) {
            return crate::plan::merge_gate(pr, head, runs, status)
                .map_or_else(MergeCheck::Refused, |()| MergeCheck::Passed);
        }
        self.none_applies(pr, head, until)
    }

    /// Whether `pr` merges at `head`, where GitHub has no check: only when
    /// none applies to its changes ([`crate::applies`]), read from GitHub
    /// before `until`. Anything it couldn't read by then is no pass, nor is
    /// Desk itself failing at it.
    fn none_applies(
        &self,
        pr: &crate::plan::PrRef,
        head: &str,
        until: std::time::Instant,
    ) -> MergeCheck {
        let judged = || match self.change_of(pr, head, until) {
            Ok(c) => {
                let applies = crate::applies::applies(&c);
                crate::plan::merge_unchecked(pr, head, &c.base, applies)
            }
            Err(why) => crate::plan::cant_tell(pr, head, &why),
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(judged)).unwrap_or_else(|_| {
            crate::plan::cant_tell(pr, head, "Desk failed as it worked that out")
        })
    }

    /// What decides which checks apply to `pr` at `head`: what it changes,
    /// the workflows where its events read them, which are on, and what its
    /// base requires. Why not, when GitHub couldn't say all of it.
    fn change_of(
        &self,
        pr: &crate::plan::PrRef,
        head: &str,
        until: std::time::Instant,
    ) -> Result<crate::applies::Change, String> {
        if std::time::Instant::now() >= until {
            return Err("GitHub took too long to answer".into());
        }
        let repo = format!("repos/{}/{}", pr.owner, pr.repo);
        let pull = format!("{repo}/pulls/{}", pr.number);
        let of = self
            .github_read(&pull, until)
            .ok_or("Desk couldn't read the pull request from GitHub")?;
        let now = of["head"]["sha"].as_str().unwrap_or_default();
        if !now.eq_ignore_ascii_case(head) {
            return Err("that isn't its head on GitHub now".into());
        }
        // Its workflows are read at the commit GitHub merges it as to test
        // it, which it has only while it merges cleanly.
        let merge = of["merge_commit_sha"]
            .as_str()
            .filter(|_| of["mergeable"] == true)
            .ok_or("GitHub doesn't say yet that it merges cleanly")?;
        let named = |v: &serde_json::Value| v.as_str().map(str::to_string);
        let base = named(&of["base"]["ref"]).ok_or("GitHub named no base branch")?;
        let count = of["changed_files"].as_u64().unwrap_or_default();
        if count == 0 || count > FILES_READ {
            return Err(format!(
                "it changes {count} files, and Desk reads 1 to {FILES_READ}"
            ));
        }
        let theirs = named(&of["head"]["repo"]["full_name"]);
        let ours = named(&of["base"]["repo"]["full_name"]).ok_or("GitHub named no repository")?;
        let from = match theirs.is_some_and(|t| t.eq_ignore_ascii_case(&ours)) {
            true => Some(named(&of["head"]["ref"]).ok_or("GitHub named no head branch")?),
            false => None,
        };
        let branch = branch_query(&base).replace('/', "%2F");
        let list = format!("{repo}/actions/workflows?per_page=100");
        let rules = format!("{repo}/rules/branches/{branch}?per_page=100");
        let classic = format!("{repo}/branches/{branch}");
        std::thread::scope(|s| {
            let copies = s.spawn(|| self.workflow_copies(pr, merge, head, until));
            let files = s.spawn(|| {
                (1..=count.div_ceil(100))
                    .map(|page| {
                        self.github_read(&format!("{pull}/files?per_page=100&page={page}"), until)
                    })
                    .collect::<Option<Vec<_>>>()
            });
            let list = s.spawn(|| self.github_read(&list, until));
            let rules = s.spawn(|| self.github_read(&rules, until));
            let classic = self.github_read(&classic, until);
            let files = files.join().ok().flatten();
            let files = files.and_then(|pages| files_changed(&pages, count));
            let list = list.join().ok().flatten();
            let rules = rules.join().ok().flatten();
            let [at_merge, at_head, at_default] = copies
                .join()
                .ok()
                .flatten()
                .ok_or("Desk couldn't read its repository's workflows from GitHub")?;
            Ok(crate::applies::Change {
                head: from,
                files: files.ok_or("Desk couldn't read the files it changes from GitHub")?,
                at_merge,
                at_head,
                at_default,
                listed: list.as_ref().and_then(workflows_listed).ok_or(
                    "Desk couldn't read from GitHub which of its repository's workflows are on",
                )?,
                required: rules
                    .as_ref()
                    .zip(classic.as_ref())
                    .and_then(|(rules, classic)| checks_required(rules, classic))
                    .ok_or(format!(
                        "Desk couldn't read what {base} requires from GitHub"
                    ))?,
                base,
            })
        })
    }

    /// The workflow files of `pr`'s repository at its merge commit `merge`,
    /// at its `head` and on the default branch, read in one: none when
    /// GitHub didn't say all three, or `merge` isn't `head`'s.
    fn workflow_copies(
        &self,
        pr: &crate::plan::PrRef,
        merge: &str,
        head: &str,
        until: std::time::Instant,
    ) -> Option<[Vec<crate::applies::WorkflowFile>; 3]> {
        let args = [
            "graphql".to_string(),
            "-f".into(),
            format!("query={WORKFLOWS_QUERY}"),
            "-f".into(),
            format!("owner={}", pr.owner),
            "-f".into(),
            format!("name={}", pr.repo),
            "-f".into(),
            format!("merge={merge}"),
            "-f".into(),
            format!("head={head}"),
            "-f".into(),
            format!("inMerge={merge}:.github/workflows"),
            "-f".into(),
            format!("inHead={head}:.github/workflows"),
        ];
        let said = self.github_api(&args, until)?;
        let repo = &said["data"]["repository"];
        let of_head = repo["merge"]["parents"]["nodes"]
            .as_array()?
            .iter()
            .any(|p| {
                p["oid"]
                    .as_str()
                    .is_some_and(|o| o.eq_ignore_ascii_case(head))
            });
        // A commit it doesn't have has no folder either: each is named.
        let has = |commit: &serde_json::Value| commit["oid"].is_string();
        if !of_head || !has(&repo["head"]) || !has(&repo["defaultBranchRef"]["target"]) {
            return None;
        }
        Some([
            workflows_in(repo.get("atMerge"))?,
            workflows_in(repo.get("atHead"))?,
            workflows_in(repo.get("atDefault"))?,
        ])
    }

    /// The number of `owner/repo`'s open pull request from branch `b`, and
    /// its head, as GitHub says by `until`; why not, when it couldn't say.
    fn open_pull_of(
        &self,
        owner: &str,
        repo: &str,
        b: &str,
        until: std::time::Instant,
    ) -> Result<(i64, Option<String>), String> {
        let found = self
            .github_read(
                &format!(
                    "repos/{owner}/{repo}/pulls?state=open&per_page=1&head={owner}:{}",
                    branch_query(b)
                ),
                until,
            )
            .ok_or(format!(
                "Desk couldn't read {owner}/{repo}'s pull requests from GitHub."
            ))?;
        let first = found
            .get(0)
            .ok_or(format!("{owner}/{repo} has no open pull request for {b}."))?;
        let number = first["number"]
            .as_i64()
            .ok_or("GitHub named no number for the pull request.")?;
        Ok((
            number,
            first["head"]["sha"].as_str().map(str::to_ascii_lowercase),
        ))
    }

    /// The pull request `target` merges, its head (the one it is pinned
    /// to, else GitHub's), and the check runs and combined commit status
    /// GitHub has there, read at once within [`GITHUB_WITHIN`]; why not,
    /// when GitHub couldn't say.
    #[allow(clippy::type_complexity)]
    fn checks_at_head(
        &self,
        target: &crate::plan::MergeTarget,
    ) -> Result<
        (
            crate::plan::PrRef,
            String,
            Vec<serde_json::Value>,
            serde_json::Value,
        ),
        String,
    > {
        use crate::plan::Pull;
        let until = std::time::Instant::now() + GITHUB_WITHIN;
        let (owner, repo) = (&target.owner, &target.repo);
        let (number, named) = match &target.pull {
            Pull::Number(n) => (*n, None),
            Pull::Branch(b) => self.open_pull_of(owner, repo, b, until)?,
        };
        let head = match target.pin.clone().or(named) {
            Some(head) => head,
            None => self
                .github_read(&format!("repos/{owner}/{repo}/pulls/{number}"), until)
                .and_then(|p| p["head"]["sha"].as_str().map(str::to_ascii_lowercase))
                .ok_or(format!(
                    "Desk couldn't read the head of {owner}/{repo}#{number} from GitHub."
                ))?,
        };
        let pr = crate::plan::PrRef::new(owner, repo, number);
        let commit = format!("repos/{owner}/{repo}/commits/{head}");
        let (runs, status) = std::thread::scope(|s| {
            let status = s.spawn(|| self.github_read(&format!("{commit}/status"), until));
            let runs = self.github_read(&format!("{commit}/check-runs?per_page=100"), until);
            (runs, status.join().ok().flatten())
        });
        let unread = || format!("Desk couldn't read the checks of {pr} at {head} from GitHub.");
        let runs = runs.ok_or_else(unread)?;
        let all = runs["check_runs"]
            .as_array()
            .filter(|all| {
                runs["total_count"]
                    .as_u64()
                    .is_none_or(|n| n <= all.len() as u64)
            })
            .ok_or_else(unread)?
            .clone();
        let status = status.ok_or_else(unread)?;
        Ok((pr, head, all, status))
    }

    /// Each pull request `id`'s request `pending` merges, read where it
    /// runs; why not, for each that can't be told.
    fn merge_targets(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Vec<Result<crate::plan::MergeTarget, String>> {
        let Some((command, cwd)) = self.command_where(id, pending) else {
            return vec![Err(
                "Desk couldn't read the command or where it runs.".into()
            )];
        };
        self.merge_targets_of(&command, &cwd)
    }

    /// Each pull request `command` merges, run in `cwd`; why not, for each
    /// that can't be told.
    fn merge_targets_of(
        &self,
        command: &str,
        cwd: &std::path::Path,
    ) -> Vec<Result<crate::plan::MergeTarget, String>> {
        crate::computer::boss::pull_merges(command)
            .into_iter()
            .map(|m| {
                let m =
                    m.ok_or("Desk reads a merge only as a gh pr merge or GitHub's REST merge.")?;
                let dir = m.dir.as_deref().map_or(cwd.to_path_buf(), |d| cwd.join(d));
                crate::plan::merge_target(
                    &m,
                    || git_line(&dir, &["remote", "get-url", "origin"]),
                    || {
                        git_line(&dir, &["rev-parse", "--abbrev-ref", "HEAD"])
                            .filter(|b| b != "HEAD")
                    },
                )
            })
            .collect()
    }

    /// The boss that has `id` while the person isn't in it, and where it acts
    /// fully, if it does: looked at once.
    fn boss_alone(&self, id: Uuid) -> Option<(String, Option<charge::FullGrant>)> {
        let boss = self.charge_of(id).filter(Charge::live)?.boss;
        let full = self.full_grant(&boss);
        let now = Utc::now() - chrono::Duration::minutes(charge::PERSON_NOW_MINUTES);
        let person_in = self.last_input_of(id).is_some_and(|at| at > now)
            || self.wheel_of(id).is_some_and(Wheel::person);
        (!person_in).then_some((boss, full))
    }

    /// The command `id`'s request `pending` runs, and where: as Desk reads
    /// it for its boss, from the session's folder when it doesn't say.
    fn command_where(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
    ) -> Option<(String, std::path::PathBuf)> {
        let view = self.view(id).ok()?;
        let home = self.commands_home();
        let moved = self.moved(id);
        let facts = charge::facts_of(view.engine, pending, &view, &home, moved);
        let charge::What::Command(command) = facts.what else {
            return None;
        };
        let cwd = facts
            .cwd
            .unwrap_or_else(|| std::path::PathBuf::from(&view.cwd));
        Some((command, cwd))
    }

    /// Whether `id`'s request `pending` pushes straight to the default
    /// branch of the repository it pushes from
    /// ([`crate::computer::boss::pushes_a_default`]), read now where its
    /// `cd`s and `git -C` lead from where it runs (where it runs, when that
    /// isn't a repository; the session's folder, when Desk can't tell where
    /// it runs), and GitHub requires a pull request to change that branch
    /// ([`Self::requires_pull_requests`]).
    fn pushes_a_default(&self, id: Uuid, pending: &crate::model::PendingApproval) -> bool {
        let Some((command, cwd)) = self.command_where(id, pending) else {
            return false;
        };
        let from = |dir: Option<&std::path::Path>| {
            dir.and_then(|d| pushing_from(&cwd.join(d)))
                .or_else(|| pushing_from(&cwd))
        };
        crate::computer::boss::pushes_a_default(&command, &from, &|repo| {
            repo.pulls_into
                .as_ref()
                .zip(repo.default_branch.as_deref())
                .is_some_and(|(repo, branch)| self.requires_pull_requests(repo, branch))
        })
    }

    /// Whether GitHub requires a pull request to change `repo`'s `branch`,
    /// as its rulesets (`rules/branches/<branch>`) or its classic
    /// protection (`branches/<branch>/protection`) say, both read at once
    /// with the person's own `gh` within [`GITHUB_WITHIN`], and kept for
    /// [`PROTECTION_FOR`], or [`UNREAD_FOR`] when GitHub couldn't say.
    /// Unprotected, unreadable, or not the person's to read: no.
    fn requires_pull_requests(&self, repo: &crate::repos::Repo, branch: &str) -> bool {
        let key = (repo.key(), branch.to_string());
        let now = std::time::Instant::now();
        if let Some(&(until, required)) = self.0.protections.lock().get(&key) {
            if now < until {
                return required;
            }
        }
        let until = now + GITHUB_WITHIN;
        let read = |tail: &[&str]| self.github_read(&github_path(repo, tail), until);
        let (rules, classic) = std::thread::scope(|s| {
            let classic = s.spawn(|| read(&["branches", branch, "protection"]));
            let rules = read(&["rules", "branches", branch]);
            (rules, classic.join().ok().flatten())
        });
        let rules = rules.and_then(|rules| rules.as_array().cloned());
        let required = rules
            .iter()
            .flatten()
            .any(|rule| rule["type"] == "pull_request")
            || classic.is_some_and(|p| !p["required_pull_request_reviews"].is_null());
        let kept = match required || rules.is_some() {
            true => PROTECTION_FOR,
            false => UNREAD_FOR,
        };
        self.0
            .protections
            .lock()
            .insert(key, (now + kept, required));
        required
    }

    /// What the person's own `gh` answers of GitHub's REST `path`, once it
    /// does before `until`: none when it fails or isn't there.
    fn github_read(&self, path: &str, until: std::time::Instant) -> Option<serde_json::Value> {
        self.github_api(&[path.to_string()], until)
    }

    /// [`Self::github_read`] of `gh api` with `args`.
    fn github_api(&self, args: &[String], until: std::time::Instant) -> Option<serde_json::Value> {
        let env = crate::repos::kept_env(self.login_env());
        let home = self.home_folder().unwrap_or_default();
        let mut cmd = std::process::Command::new(crate::repos::program("gh", &home, &env)?);
        cmd.arg("api")
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env("HOME", &home)
            .env("GH_PROMPT_DISABLED", "1");
        output_until(cmd, until).and_then(|out| serde_json::from_str(&out).ok())
    }

    /// Whether `id`'s request `approval` pushes straight to a default
    /// branch ([`Self::pushes_a_default`]): its repository is read only when
    /// its words may push.
    pub fn request_pushes_a_default(&self, id: Uuid, approval: Uuid) -> bool {
        self.pending_of(id, approval)
            .filter(|p| {
                p.request
                    .as_ref()
                    .is_some_and(|r| crate::computer::boss::may_push(&r.input.to_string()))
            })
            .is_some_and(|p| self.pushes_a_default(id, &p))
    }

    /// Whether a call of `id` Desk doesn't judge safe is asked, for `boss`
    /// (served from a grant) to decide: while it is at Act fully in force,
    /// a live grant of it holds the session, and the session's mode, as
    /// this call's own hook says it (`mode`), is one where an asked call
    /// waits for an answer. In a mode that asks nothing (bypass, accept
    /// edits), or one not said, an asked call might run unasked, so there
    /// it is refused.
    fn served_asks(&self, id: Uuid, boss: &str, mode: Option<crate::mode::Mode>) -> bool {
        asks_in(mode)
            && self.full_of(boss).unbound
            && self
                .0
                .full_judge
                .lock()
                .clone()
                .is_some_and(|j| j.holds(boss, id))
    }
}

/// What was found of a call that may merge or push ([`Desk::ship_check_by`]).
pub(crate) enum Shipped {
    /// What becomes of it: nothing against it for none, or it is neither.
    Checked(Option<ServedCheck>),
    /// It merges or pushes, and nothing of it was read, as the boss that has
    /// its session (this one) didn't act fully.
    NotFully(String),
}

/// Whether `tool`, a connector's, merges a pull request by its name
/// (`merge_pull_request`).
fn connector_merges(tool: &str) -> bool {
    let tool = tool.to_lowercase();
    [
        "merge_pull",
        "merge_pr",
        "mergepull",
        "pull_merge",
        "pulls_merge",
    ]
    .iter()
    .any(|m| tool.contains(m))
}

/// The command `tool` runs with `input`, when it may merge or push.
fn ships<'a>(tool: &str, input: &'a serde_json::Value) -> Option<&'a str> {
    use crate::computer::boss::{may_push, merges_a_pull};
    let command = input["command"].as_str().filter(|_| tool == "Bash")?;
    (merges_a_pull(command) || may_push(command)).then_some(command)
}

/// What `reading` finds of `id`'s merge or push, by `until` when it is given;
/// else that it doesn't run.
async fn read_by<T>(
    id: Uuid,
    until: Option<tokio::time::Instant>,
    reading: impl std::future::Future<Output = T>,
) -> Result<T, ServedCheck> {
    let Some(until) = until else {
        return Ok(reading.await);
    };
    tokio::time::timeout_at(until, reading).await.map_err(|_| {
        tracing::warn!(%id, "a merge or push wasn't checked in time: it doesn't run");
        ServedCheck::Wait(NOT_READ_IN_TIME.into())
    })
}

/// Whether an asked call waits for an answer in `mode`.
fn asks_in(mode: Option<crate::mode::Mode>) -> bool {
    use crate::mode::Mode;
    matches!(mode, Some(Mode::Default | Mode::Plan | Mode::Auto))
}

/// How long after its hook came a call waits for its boss's home to be
/// heard from ([`Desk::wait_for_home`]).
const HOME_WAIT: std::time::Duration = std::time::Duration::from_secs(4);
/// How long after its hook came all that is read for a call that may have
/// waited so is read, the wait and GitHub's answers together: within the
/// pre-tool hook's 10 s, so the session hears why it didn't run.
pub(super) const HOOK_BY: std::time::Duration = std::time::Duration::from_secs(9);
/// What a call not checked by then is told.
const NOT_READ_IN_TIME: &str = "Not run: Desk couldn't finish checking this call in time. Nobody \
     refused it, and there is nothing for the person to answer. Wait about 30 seconds, then try \
     the same call again.";
/// How often whether it is heard is looked at meanwhile.
const HOME_WAIT_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether `tool` is a vault or secrets tool of an MCP server: reading
/// what credentials are kept in.
fn mcp_secret_tool(tool: &str) -> bool {
    let t = tool.to_ascii_lowercase();
    t.starts_with("mcp__")
        && ["vault", "secret", "credential"]
            .iter()
            .any(|w| t.contains(w))
}

/// What a served session's tool call Desk doesn't judge safe meets
/// ([`Desk::served_refuses`]), with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServedCheck {
    /// Refused before it runs.
    Deny(String),
    /// Asked, as a request its boss decides.
    Ask(String),
    /// Left to run as it would, with this said beside it.
    Say(String),
    /// Not run now: its boss's home isn't heard from, and nobody has
    /// anything to answer. The session tries again.
    Wait(String),
}

/// Why a merge doesn't run, when `check` says it doesn't.
fn refusal(check: MergeCheck) -> Option<String> {
    match check {
        MergeCheck::Refused(why) => Some(why),
        MergeCheck::Passed | MergeCheck::NoneApply(_) => None,
    }
}

/// Whether GitHub says there is no check at a head: no check run, and no
/// commit status in `status`, which says so.
fn no_checks(runs: &[serde_json::Value], status: &serde_json::Value) -> bool {
    runs.is_empty() && status["statuses"].as_array().is_some_and(Vec::is_empty)
}

/// The most changed files Desk reads of a pull request, for its workflows'
/// path filters.
const FILES_READ: u64 = 300;

/// A repository's workflow files at a pull request's merge commit, at its
/// head and on the default branch.
const WORKFLOWS_QUERY: &str = "query($owner:String!,$name:String!,$merge:GitObjectID!,\
$head:GitObjectID!,$inMerge:String!,$inHead:String!){repository(owner:$owner,name:$name){\
merge:object(oid:$merge){...on Commit{parents(first:5){nodes{oid}}}} \
head:object(oid:$head){oid} defaultBranchRef{target{oid}} \
atMerge:object(expression:$inMerge){...Files} atHead:object(expression:$inHead){...Files} \
atDefault:object(expression:\"HEAD:.github/workflows\"){...Files}}} \
fragment Files on Tree{entries{name type object{...on Blob{text isTruncated}}}}";

/// The workflow files in `folder`, as [`WORKFLOWS_QUERY`] says it: none in
/// a commit without one, which it says as null; `None` when it isn't said.
fn workflows_in(folder: Option<&serde_json::Value>) -> Option<Vec<crate::applies::WorkflowFile>> {
    let folder = folder?;
    if folder.is_null() {
        return Some(Vec::new());
    }
    let mut files = Vec::new();
    for e in folder["entries"].as_array()? {
        let name = e["name"].as_str()?;
        if e["type"] == "blob" && (name.ends_with(".yml") || name.ends_with(".yaml")) {
            files.push(crate::applies::WorkflowFile {
                path: format!(".github/workflows/{name}"),
                text: e["object"]["text"]
                    .as_str()
                    .filter(|_| e["object"]["isTruncated"] == false)
                    .map(str::to_string),
            });
        }
    }
    Some(files)
}

/// The files a pull request changes, as GitHub's `pages` of them say, all
/// `count` of them; `None` when they don't.
fn files_changed(pages: &[serde_json::Value], count: u64) -> Option<Vec<crate::applies::Changed>> {
    let mut files = Vec::new();
    for page in pages {
        for f in page.as_array()? {
            files.push(crate::applies::Changed {
                path: f["filename"].as_str()?.to_string(),
                was: f["previous_filename"].as_str().map(str::to_string),
            });
        }
    }
    (files.len() as u64 == count).then_some(files)
}

/// The repository's workflows and whether each is on, as GitHub's `list`
/// says them; `None` when it doesn't say them all.
fn workflows_listed(list: &serde_json::Value) -> Option<Vec<crate::applies::Listed>> {
    let all = list["workflows"].as_array()?;
    if list["total_count"].as_u64()? != all.len() as u64 {
        return None;
    }
    all.iter()
        .map(|w| {
            Some(crate::applies::Listed {
                path: w["path"].as_str()?.to_string(),
                on: !w["state"].as_str()?.starts_with("disabled"),
            })
        })
        .collect()
}

/// The rules of a branch that ask for no check: who changes it and how, and
/// what its commits are like (GitHub's REST API, "Get rules for a branch").
const ASKS_NO_CHECK: &[&str] = &[
    "branch_name_pattern",
    "commit_author_email_pattern",
    "commit_message_pattern",
    "committer_email_pattern",
    "copilot_code_review",
    "creation",
    "deletion",
    "file_extension_restriction",
    "file_path_restriction",
    "max_file_path_length",
    "max_file_size",
    "merge_queue",
    "non_fast_forward",
    "pull_request",
    "required_linear_history",
    "required_signatures",
    "tag_name_pattern",
    "update",
];

/// The checks a branch requires to have passed, by its rulesets (`rules`,
/// one page of a hundred) and its classic protection (`branch`); `None`
/// when GitHub didn't say, or named a rule Desk doesn't know.
fn checks_required(rules: &serde_json::Value, branch: &serde_json::Value) -> Option<Vec<String>> {
    let rules = rules.as_array().filter(|r| r.len() < 100)?;
    let mut required = Vec::new();
    for rule in rules {
        match rule["type"].as_str()? {
            "required_status_checks" => {
                for c in rule["parameters"]["required_status_checks"].as_array()? {
                    required.push(c["context"].as_str()?.to_string());
                }
            }
            "workflows" => required.push("a workflow its rules run".into()),
            "code_scanning" => required.push("code scanning".into()),
            "code_quality" => required.push("code quality".into()),
            "code_coverage" => required.push("code coverage".into()),
            "license_compliance_scanning" => required.push("licence scanning".into()),
            "required_deployments" => required.push("a deployment".into()),
            rule if ASKS_NO_CHECK.contains(&rule) => {}
            _ => return None,
        }
    }
    if branch["protected"].as_bool()? {
        let classic = &branch["protection"]["required_status_checks"];
        for c in classic["contexts"].as_array()? {
            required.push(c.as_str()?.to_string());
        }
    }
    required.sort();
    required.dedup();
    Some(required)
}

impl Desk {
    /// Where a boss's answer is judged now: the hub's bounds, every agent's
    /// settings, and the Devin folders Devin's sessions find
    /// ([`Desk::devin_withheld`]), which can be other than the hub's and
    /// change after the hub's bounds were said. None before the hub says
    /// them.
    pub(crate) fn judging_bounds(&self) -> Option<charge::Bounds> {
        let mut bounds = self.0.boss_bounds.lock().clone()?;
        let settings = self.0.state.lock().charges.agent_settings.clone();
        bounds.withheld.extend(settings);
        bounds.withheld.extend(self.devin_withheld());
        Some(bounds)
    }

    /// The class of the riskiest push in `id`'s open request `approval`,
    /// read as [`Self::boss_answerable`] reads it for `boss`
    /// ([`crate::computer::boss::PushKind`]); `None` when it is answered,
    /// isn't a command, or pushes nothing.
    pub fn push_kind(
        &self,
        id: Uuid,
        approval: Uuid,
        boss: &str,
    ) -> Option<crate::computer::boss::PushKind> {
        let pending = self.pending_of(id, approval)?;
        match self.judged_facts(id, &pending, boss) {
            Ok((facts, bounds)) => {
                charge::push_kind(&facts, &bounds, &crate::computer::boss::resolve_real)
            }
            // Not read: a push it may run is unknown, never none.
            Err(_) => crate::computer::boss::may_push(&pending.detail)
                .then_some(crate::computer::boss::PushKind::Unknown),
        }
    }

    /// The class of `id`'s open request `approval`, read as
    /// [`Self::push_kind`] reads it for `boss`, in its folder's repository
    /// as it is now ([`crate::computer::boss::Class`]): anything but a
    /// command Desk read in full is [`crate::computer::boss::Class::Other`].
    pub fn request_class(
        &self,
        id: Uuid,
        approval: Uuid,
        boss: &str,
    ) -> crate::computer::boss::Class {
        use crate::computer::boss::{Class, Repo};
        let Some(pending) = self
            .pending_of(id, approval)
            .filter(|p| p.request.as_ref().is_some_and(|r| r.tool == "Bash"))
        else {
            return Class::Other;
        };
        let Ok((facts, bounds)) = self.judged_facts(id, &pending, boss) else {
            return Class::Other;
        };
        let Some(cwd) = facts.cwd.clone().filter(|_| facts.branch.is_some()) else {
            return Class::Other;
        };
        let aliases = std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["config", "-z", "--get-regexp", r"^alias\."])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| aliases_of(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
        let is_branch = |b: &str| {
            git_line(
                &cwd,
                &["rev-parse", "-q", "--verify", &format!("refs/heads/{b}")],
            )
            .is_some()
        };
        let head_pushed = std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["merge-base", "--is-ancestor", "HEAD", "@{push}"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let upstream = git_line(&cwd, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
        // Read only once an alias is met, and then once.
        let env = self.with_added(&self.0.state.lock().session_env.clone());
        let listed = std::cell::OnceCell::new();
        let git_has = |name: &str| {
            listed
                .get_or_init(|| git_commands(&self.0.shell, std::path::Path::new(&cwd), &env))
                .as_ref()
                .map(|c: &HashSet<String>| c.contains(name))
        };
        let repo = Repo {
            aliases: &aliases,
            git_has: &git_has,
            is_branch: &is_branch,
            head_pushed,
            upstream: upstream.as_deref().and_then(|u| u.split('/').next()),
        };
        charge::class_of(&facts, &bounds, &crate::computer::boss::resolve_real, &repo)
    }

    /// The kind a standing directive could cover that `id`'s open request
    /// `approval` is ([`crate::covered`]), read for `boss`, its class as
    /// [`Self::request_class`] read it being `class`: none for a plain
    /// one. A request Desk can't read may be any kind.
    pub fn covered(
        &self,
        id: Uuid,
        approval: Uuid,
        boss: &str,
        class: crate::computer::boss::Class,
    ) -> Option<crate::covered::Covered> {
        use crate::covered::{self, Covered};
        if let Some(kind) = covered::of_class(class) {
            return Some(kind);
        }
        let Some(pending) = self.pending_of(id, approval) else {
            return Some(Covered::Unread);
        };
        let Ok((facts, bounds)) = self.judged_facts(id, &pending, boss) else {
            return Some(Covered::Unread);
        };
        match &facts.what {
            charge::What::Command(command) => {
                let own = crate::computer::boss::resolve_real(&facts.own);
                let at = crate::never::Where {
                    cwd: facts.cwd.as_deref(),
                    own: own.as_deref(),
                    home: &bounds.home,
                    scratch: &bounds.scratch,
                };
                // What Desk doesn't read in full and judge safe
                // ([`Self::boss_judges`]) may be any kind: `make converge
                // ENV=production` is production for all Desk can tell.
                covered::command(command, &at).or_else(|| {
                    self.boss_judges(id, &pending, boss)
                        .is_err()
                        .then_some(Covered::Unread)
                })
            }
            // A connector's write changes data in the service it reaches.
            charge::What::Mcp {
                read_only: false, ..
            } => Some(Covered::Data),
            charge::What::Unknown(_) => Some(Covered::Unread),
            charge::What::Mcp { .. }
            | charge::What::Read(_)
            | charge::What::Web { .. }
            | charge::What::Change(_)
            | charge::What::Inside => None,
        }
    }

    /// Whether `boss` may let `pending`, a request of `id`, go on itself:
    /// what Desk reads in full and judges safe.
    fn boss_judges(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
        boss: &str,
    ) -> Result<(), charge::Irreversible> {
        let (facts, bounds) = self.judged_facts(id, pending, boss)?;
        let top = crate::computer::boss::resolve_real(&facts.own);
        let tracked = |p: &std::path::Path| {
            top.as_ref().is_some_and(|top| {
                p.strip_prefix(top).is_ok_and(|rel| {
                    std::process::Command::new("git")
                        .arg("-C")
                        .arg(top)
                        .args(["ls-files", "--error-unmatch", "--"])
                        .arg(rel)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                })
            })
        };
        charge::answerable(
            &facts,
            &bounds,
            &crate::computer::boss::resolve_real,
            &tracked,
        )
    }

    /// What Desk reads of `pending`, a request of `id`, for `boss` to judge
    /// it by, and where: its folder's repository as it is now.
    fn judged_facts(
        &self,
        id: Uuid,
        pending: &crate::model::PendingApproval,
        boss: &str,
    ) -> Result<(charge::Facts, charge::Bounds), charge::Irreversible> {
        let no = |why: &str| Err(charge::Irreversible(why.into()));
        let Some(bounds) = self.judging_bounds() else {
            return no("Desk can't judge requests for a boss yet");
        };
        let Ok(view) = self.view(id) else {
            return no("that session isn't there any more");
        };
        let moved = self.moved(id);
        let mut facts = charge::facts_of(view.engine, pending, &view, &bounds.home, moved);
        // Its folder as the disk spells it.
        if let Ok(own) = std::fs::canonicalize(&facts.own) {
            facts.own = own;
        }
        // The repository the request runs in says which branch it is on
        // and which is its default, now: not what Desk last saw. Only the
        // own folder's repository counts: a push from another one (a
        // nested repository, a submodule, a cwd elsewhere) has no branch
        // the boss may push.
        if let Some(cwd) = facts.cwd.clone() {
            let top = git_line(&cwd, &["rev-parse", "--show-toplevel"])
                .and_then(|t| crate::computer::boss::resolve_real(std::path::Path::new(&t)));
            let own = crate::computer::boss::resolve_real(&facts.own);
            if top.is_some() && top == own {
                facts.branch = git_line(&cwd, &["symbolic-ref", "--short", "-q", "HEAD"]);
                facts.push_to = push_to(&cwd);
                facts.default_branch = git_line(
                    &cwd,
                    &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
                )
                .map(|d| d.strip_prefix("origin/").map(str::to_string).unwrap_or(d));
                if let Some(default) = facts.default_branch.clone() {
                    let tip = format!("refs/remotes/origin/{default}");
                    let head = git_line(&cwd, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]);
                    let at = git_line(
                        &cwd,
                        &["rev-parse", "-q", "--verify", &format!("{tip}^{{commit}}")],
                    );
                    facts.at_tip = head.is_some() && head == at;
                    facts.tip_tags = git_lines(&cwd, &["tag", "--points-at", &tip]);
                    facts.unpushed =
                        git_line(&cwd, &["rev-list", "--count", &format!("{tip}..HEAD")])
                            .is_none_or(|n| n != "0");
                }
                facts.branches = git_lines(
                    &cwd,
                    &[
                        "for-each-ref",
                        "--format=%(refname:short)",
                        "refs/heads",
                        "refs/remotes",
                    ],
                )
                .into_iter()
                .map(|b| {
                    b.split_once('/')
                        .filter(|(r, _)| *r == "origin")
                        .map_or(b.clone(), |(_, n)| n.to_string())
                })
                .collect();
                let grant = self.full_of(boss);
                let named = grant.repos;
                facts.workflows = grant.workflows;
                facts.any_workflow = grant.anywhere;
                if let Some(repo) = repo_of_own(&facts.own) {
                    facts.follow_tags = repo.follow_tags;
                    facts.hooks = repo.hooks;
                    facts.ships =
                        grant.anywhere || (!named.is_empty() && repo.named(&named, &bounds.home));
                    // gh acts on what its remotes and `set-default` say, or
                    // on GH_REPO and GH_HOST in the environment sessions
                    // start with (Desk's own); set in a command, the
                    // allowlist refuses them.
                    let gh_env = ["GH_REPO", "GH_HOST"]
                        .iter()
                        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
                    // Anywhere, whichever repository `gh` resolves is one
                    // it may ship in: the checks of the named one fall away.
                    facts.ships_gh = facts.ships
                        && (grant.anywhere
                            || (!gh_env
                                && charge::remotes_one_repo(
                                    repo.origin.as_deref(),
                                    &repo.remotes,
                                )
                                && charge::gh_resolved_named(
                                    repo.origin.as_deref(),
                                    &repo.gh_resolved,
                                )));
                    // What `origin/<default>` says is only as fresh as the
                    // last fetch: `origin` itself must say the same, now,
                    // before a tag or a push is judged by it.
                    if facts.ships {
                        let fresh = facts.default_branch.as_deref().is_some_and(|d| {
                            let remote = git_line_within(
                                &cwd,
                                &["ls-remote", "origin", &format!("refs/heads/{d}")],
                                LS_REMOTE_WITHIN,
                            )
                            .and_then(|l| l.split_whitespace().next().map(str::to_string));
                            let local = git_line(
                                &cwd,
                                &[
                                    "rev-parse",
                                    "-q",
                                    "--verify",
                                    &format!("refs/remotes/origin/{d}"),
                                ],
                            );
                            remote.is_some() && remote == local
                        });
                        if !fresh {
                            facts.at_tip = false;
                            facts.tip_tags.clear();
                            facts.unpushed = true;
                        }
                    }
                }
            }
        }
        Ok((facts, bounds))
    }

    /// Whether `id`'s open request `approval` would change an agent's own
    /// settings (its config, where its oversight, budget and limits are),
    /// as far as Desk can tell: a file it writes, or a command that may
    /// write one ([`command_may_touch_settings`]). Reading them is
    /// allowed. Not knowing where home is yet, everything counts.
    fn touches_agent_settings(&self, id: Uuid, approval: Uuid) -> bool {
        let settings = self.0.state.lock().charges.agent_settings.clone();
        if settings.is_empty() {
            return false;
        }
        let Some(pending) = self.pending_of(id, approval) else {
            return false;
        };
        // Not knowing where home is, what it reads can't be told: held, as
        // Desk allows everything else at once (`allow`).
        let Some(home) = self.0.boss_bounds.lock().as_ref().map(|b| b.home.clone()) else {
            return true;
        };
        let Ok(view) = self.view(id) else {
            return false;
        };
        let moved = self.moved(id);
        let facts = charge::facts_of(view.engine, &pending, &view, &home, moved);
        let named = |p: &std::path::Path| {
            let p = crate::computer::boss::resolve_real(p).unwrap_or_else(|| p.to_path_buf());
            settings.iter().any(|s| p.starts_with(s))
        };
        match &facts.what {
            // Reading them changes nothing: only a write is the person's.
            charge::What::Change(paths) => paths.iter().any(|p| named(p)),
            charge::What::Read(_) | charge::What::Web { .. } | charge::What::Inside => false,
            charge::What::Command(command) => command_at_may_touch_settings(
                command,
                facts.cwd.as_deref(),
                std::path::Path::new(&view.cwd),
                &settings,
                &home,
            ),
            // What Desk doesn't read (an MCP server's tool): held when its
            // input names a workspace, as it may write there. Its input, as
            // text, is no program Desk knows, so it counts as a write.
            _ => pending.request.as_ref().is_some_and(|r| {
                command_may_touch_settings(
                    &r.input.to_string(),
                    std::path::Path::new(&view.cwd),
                    &settings,
                    &home,
                )
            }),
        }
    }

    /// Whether `by`, when it is a boss, may act on `id` now: a session a
    /// boss runs is acted on only by that boss, and only while it has the
    /// wheel, unless that boss is unbound (Act fully), whom the person
    /// driving doesn't hold; one the person took back, by no boss at all.
    /// Anyone else, and a session no boss runs, is the hub's rule.
    pub(crate) fn boss_holds(&self, id: Uuid, by: Option<&By>) -> Result<(), DeskError> {
        let Some(boss) = by.filter(|b| b.party.kind == PartyKind::Manager) else {
            return Ok(());
        };
        let name = self
            .view(id)
            .map(|v| v.label().to_string())
            .unwrap_or_else(|_| "that session".into());
        // Taken back by the person: no boss touches it until they hand it
        // to one again.
        if self.taken_back(id) {
            return Err(DeskError::Conflict(charge::left_alone(&name)));
        }
        let Some(c) = self.charge_of(id).filter(Charge::live) else {
            return Ok(());
        };
        if c.boss != boss.party.id {
            return Err(DeskError::Conflict(format!(
                "another boss runs {name}; it's theirs or the person's to act on"
            )));
        }
        if self.wheel_of(id).is_some_and(Wheel::person) && !self.full_of(&boss.party.id).unbound {
            return Err(DeskError::Conflict(format!(
                "the person is driving {name}, so it's theirs to act on now"
            )));
        }
        Ok(())
    }

    /// Whether `boss` is unbound now, as the hub last said: at Act fully,
    /// in force. Desk allows what the sessions it oversees ask at once.
    pub fn boss_unbound(&self, boss: &str) -> bool {
        self.full_of(boss).unbound
    }

    /// Whether Desk knows where home is yet: until it does, an unbound
    /// boss allows nothing, as what a request reaches can't be told.
    pub fn boss_home_known(&self) -> bool {
        self.0.boss_bounds.lock().is_some()
    }

    /// The bosses unbound now.
    pub fn unbound_bosses(&self) -> Vec<String> {
        let st = self.0.state.lock();
        st.charges
            .full
            .iter()
            .filter(|(_, g)| g.unbound)
            .map(|(b, _)| b.clone())
            .collect()
    }

    /// Whether any boss is unbound now: else no request is Desk's to allow
    /// at once, and nothing need be looked at.
    pub fn any_boss_unbound(&self) -> bool {
        if self.0.state.lock().charges.full.values().any(|g| g.unbound) {
            return true;
        }
        // A boss served from a grant, judged now, for each that runs a
        // session here.
        let served: HashSet<String> = self
            .0
            .state
            .lock()
            .charges
            .rows
            .values()
            .filter(|c| c.live() && crate::grant::is_served(&c.boss))
            .map(|c| c.boss.clone())
            .collect();
        served.into_iter().any(|b| self.full_of(&b).unbound)
    }

    /// `id`'s open request `approval`: the one it waits on, or another of
    /// Codex's.
    pub(crate) fn pending_of(
        &self,
        id: Uuid,
        approval: Uuid,
    ) -> Option<crate::model::PendingApproval> {
        let st = self.0.state.lock();
        let l = st.live.get(&id)?;
        l.pending
            .iter()
            .chain(l.codex_asks.iter().map(|a| &a.pending))
            .find(|p| p.id == approval)
            .cloned()
    }

    /// Whether `id`'s shell has left the folder it began in.
    fn moved(&self, id: Uuid) -> bool {
        self.0.state.lock().live.get(&id).is_some_and(|l| l.moved)
    }

    /// What finds the secrets in what sessions say, when the hub has it.
    pub fn redactor(&self) -> Option<&dyn crate::memory::Redactor> {
        self.0.ledger.redactor.as_deref()
    }

    /// The JSON that `said` gives, as a phone reads it: with its secrets
    /// hidden by `hide`, off the async threads.
    pub(crate) async fn told_to_phone(
        &self,
        said: impl FnOnce() -> serde_json::Result<serde_json::Value> + Send + 'static,
        hide: Hide,
    ) -> Result<String, DeskError> {
        let desk = self.clone();
        let told = tokio::task::spawn_blocking(move || {
            let mut said = said()?;
            hide(&mut said, desk.redactor());
            eyre::Ok(said.to_string())
        });
        Ok(told.await.map_err(eyre::Report::from)??)
    }

    /// `pending`, a request of the session `view`, as a phone is shown it.
    pub(crate) fn shown_request(
        &self,
        view: &crate::model::SessionView,
        pending: &crate::model::PendingApproval,
    ) -> ShownRequest {
        let cwd = charge::runs_in(view.engine, pending, view, self.moved(view.id));
        ShownRequest::of(pending, view.engine, cwd.as_deref(), self.redactor())
    }

    /// Session `id`'s request `approval`, whose one line is `ask`, as a
    /// phone's floor shows it; none once it no longer waits. Off the async
    /// threads: it is looked through for secrets, and judged with git.
    pub async fn shown_on_phone(
        &self,
        id: Uuid,
        approval: Uuid,
        ask: String,
    ) -> Option<ShownOnPhone> {
        let desk = self.clone();
        tokio::task::spawn_blocking(move || desk.on_phone(id, approval, ask))
            .await
            .ok()
            .flatten()
    }

    fn on_phone(&self, id: Uuid, approval: Uuid, ask: String) -> Option<ShownOnPhone> {
        let pending = self.pending_of(id, approval)?;
        let redactor = self.redactor();
        let shown = self.shown_request(&self.view(id).ok()?, &pending);
        // A line cut through a secret has none that is found: it is shown
        // only when all it was cut from was looked through.
        let looked_through = shown.hidden == 0
            && (shown.whole || !pending.detail.contains('…'))
            && has_no_secret(redactor, &pending.detail);
        let ask = match looked_through && has_no_secret(redactor, &ask) {
            true => ask,
            false => crate::crew::approval_summary(&pending.tool, ""),
        };
        let request = pending.options.is_none().then_some(shown);
        let needs_face_id =
            request.as_ref().is_some_and(|r| r.whole) && !self.safe_unsigned(id, approval);
        Some(ShownOnPhone {
            request,
            ask,
            needs_face_id,
        })
    }

    /// Cancels the requests of `id` that `boss` decides itself, so it can
    /// close the session where it acts fully: each a command, file change
    /// or permissions request Desk was sent whole and the boss may answer,
    /// never left to the person. Codex's is cancelled and Claude's denied,
    /// each through [`Self::decide`] as `boss`'s answer. Refused, saying
    /// why, for a request left to the person (in its terminal, asked of
    /// them, or a boss served from a grant), a question the session asked
    /// itself, or where `boss` doesn't act fully. The ids it cancelled;
    /// none when nothing waits.
    pub async fn cancel_boss_pending(&self, id: Uuid, boss: &By) -> Result<Vec<Uuid>, DeskError> {
        use crate::model::Decision;
        let refuse = |why: &str| Err(DeskError::Conflict(why.into()));
        if boss.party.kind != PartyKind::Manager {
            return Err(DeskError::Invalid(
                "only a boss cancels a request to close its session".into(),
            ));
        }
        if crate::grant::is_served(&boss.party.id) {
            return refuse(
                "a boss served from a grant leaves its sessions' requests to the person",
            );
        }
        if !self.acts_fully_in(id, &boss.party.id) && !self.full_of(&boss.party.id).unbound {
            return refuse("only a boss acting fully cancels a request to close a session");
        }
        if !self
            .charge_of(id)
            .is_some_and(|c| c.live() && c.boss == boss.party.id)
        {
            return refuse("it isn't a session this boss runs");
        }
        let view = self.view(id)?;
        if view.state == SessionState::Asking || view.asked.is_some() {
            return refuse("it's asking something of its own; that's the person's to answer");
        }
        let pending: Vec<(crate::model::PendingApproval, bool)> = {
            let st = self.0.state.lock();
            let Some(l) = st.live.get(&id) else {
                return Ok(Vec::new());
            };
            if l.open_question.is_some()
                || l.codex_question.is_some()
                || l.holder().is_some_and(|h| h.question)
            {
                return refuse("it's asking something of its own; that's the person's to answer");
            }
            // Codex's front request is one of its asks: cancelled once.
            l.pending
                .iter()
                .filter(|p| !l.codex_asks.iter().any(|a| a.pending.id == p.id))
                .map(|p| (p.clone(), false))
                .chain(l.codex_asks.iter().map(|a| (a.pending.clone(), true)))
                .collect()
        };
        for (p, _) in &pending {
            if !p.answerable || p.request.is_none() || p.options.is_some() {
                return refuse("its request waits on the person; it's theirs to answer");
            }
            let key = crate::open_item::approval_key(&id.to_string(), &p.id.to_string());
            if self
                .0
                .store
                .item_ever_keyed(&boss.party.id, &key)
                .await
                .map_err(DeskError::Internal)?
            {
                return refuse("its request was left to the person; it's theirs to answer");
            }
        }
        pending
            .into_iter()
            .map(|(p, codex)| {
                let cancel =
                    codex && (p.choices.is_empty() || p.choices.contains(&Decision::Cancel));
                let decision = match cancel {
                    true => Decision::Cancel,
                    false => Decision::Deny,
                };
                self.decide(id, p.id, decision, Some(boss.clone()))
                    .map(|_| p.id)
            })
            .collect()
    }

    /// Whether `boss` may make `decision` on `id`'s request `approval`:
    /// on a session it runs, only while it has the wheel and Desk's breaker
    /// doesn't hold it, never for the rest of the session, and to allow
    /// only what [`charge::answerable`] says it may. A session no boss runs
    /// is the hub's rule to judge.
    pub(super) fn boss_decides(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: crate::model::Decision,
        boss: &By,
    ) -> Result<(), DeskError> {
        use crate::model::Decision;
        // Not knowing yet which sessions bosses run, no boss answers.
        if !self.charges_loaded() {
            return Err(DeskError::Conflict(format!(
                "{}: it can't read which sessions bosses run just now",
                super::STARTING
            )));
        }
        // Unbound, it allows what it is asked, on any session, but never
        // what reads or changes an agent's own settings: its budget and
        // limits stay the person's.
        let unbound = self.full_of(&boss.party.id).unbound;
        if unbound && decision == Decision::Allow {
            // Held by its Desk budget or a breaker of its own, it takes no
            // turn, and allows nothing either.
            if let Some(why) = self.agent_held_why(&boss.party.id) {
                return Err(DeskError::Conflict(format!(
                    "{} is {why}: it's the person's to allow until they let it go on",
                    boss.party.name
                )));
            }
            if self.0.boss_bounds.lock().is_none() {
                return Err(DeskError::Conflict(format!(
                    "{}: it doesn't know yet where home is, so it can't tell what it reaches",
                    super::STARTING
                )));
            }
            if self.touches_agent_settings(id, approval) {
                return Err(DeskError::Conflict(
                    "it may read or change an agent's own settings, where its budget and limits \
                     are: it's the person's to allow"
                        .into(),
                ));
            }
        }
        // A session Desk's breaker paused goes on only at the person's
        // word, whoever runs it.
        self.breaker_refuses_prompt(id, Some(boss))?;
        // Where its terminal asks its approvals, Desk holds a request for
        // its boss only while the person isn't in control: once they are,
        // no boss's answer is taken, however late its decision lands.
        let terminal = self.record(id).is_ok_and(|r| {
            r.approvals != crate::model::Approvals::Desk && r.engine == crate::model::Engine::Claude
        });
        if terminal && !self.holds_requests_for_boss(id) {
            return Err(DeskError::Conflict(super::ASKED_IN_TERMINAL.into()));
        }
        // Taken back by the person: what it asks is theirs alone.
        if self.taken_back(id) {
            return self.boss_holds(id, Some(boss));
        }
        if !self.charge_of(id).is_some_and(|c| c.live()) {
            return Ok(());
        }
        self.boss_holds(id, Some(boss))?;
        // Allowing what it asks drives it; denying makes nothing happen.
        if decision == Decision::Allow {
            self.mode_lets(id, Some(boss))?;
        }
        if self.pending_of(id, approval).is_none() {
            return Err(DeskError::Conflict(super::ALREADY_ANSWERED.into()));
        }
        if unbound && decision == Decision::Allow {
            return Ok(());
        }
        match decision {
            Decision::Deny | Decision::Cancel => Ok(()),
            Decision::Allow => self
                .boss_answerable(id, approval, &boss.party.id)
                .map_err(|why| DeskError::Conflict(format!("{why}: it's the person's to allow"))),
            Decision::AllowForSession | Decision::Terminal => Err(DeskError::Invalid(
                "only the person answers for the rest of a session".into(),
            )),
        }
    }

    /// How many of `boss`'s sessions are starting or working: the slots
    /// they hold.
    pub fn charges_busy(&self, boss: &str) -> usize {
        let st = self.0.state.lock();
        let mine: Vec<Charge> = st
            .charges
            .rows
            .values()
            .filter(|c| c.boss == boss)
            .cloned()
            .collect();
        let states: HashMap<Uuid, SessionState> = mine
            .iter()
            .filter_map(|c| st.records.get(&c.session).map(|r| (c.session, r.state)))
            .collect();
        charge::busy(&mine, &states)
    }

    async fn put_charge(&self, c: Charge, wheel: Wheel) -> Result<ChargeView, DeskError> {
        self.0.store.put_charge(&c).await?;
        self.0
            .state
            .lock()
            .charges
            .rows
            .insert(c.session, c.clone());
        // Released, or another boss's: a mode the last one kept it in ends.
        self.modes_changed();
        let view = self.charge_view(&c, wheel);
        let _ = self.0.events.send(DeskEvent::Charge {
            charge: Box::new(view.clone()),
        });
        // Who what it waits on waits on changes with who runs and drives it.
        if let Ok(now) = self.view(c.session) {
            if now.pending.is_some() {
                self.announce(DeskEvent::Session {
                    session: Box::new(now),
                });
            }
        }
        Ok(view)
    }

    /// `id`, run on in `group`'s grant now that it holds it, is charged in
    /// that group: its boss and wheel stay as they are.
    pub(super) async fn charge_regroup(&self, id: Uuid, group: &str) -> Result<(), DeskError> {
        let _writing = self.0.charge_write.lock().await;
        let Some(c) = self
            .charge_of(id)
            .filter(|c| c.live() && c.group.as_deref() != Some(group))
        else {
            return Ok(());
        };
        let wheel = self.wheel_of(id).unwrap_or(c.wheel);
        let c = Charge {
            group: Some(group.into()),
            updated_at: crew::now(),
            ..c
        };
        self.put_charge(c, wheel).await.map(drop)
    }

    /// Notes on `id`'s line, in its thread, `text` from `boss`: never typed
    /// in, so it starts no turn (a session just started, or one the person
    /// now runs alone, does nothing because of it). What goes wrong is only
    /// logged: the charge stands either way.
    async fn charge_note(&self, view: &crate::model::SessionView, boss: &Party, text: &str) {
        let mut m = LineMessage::new(
            boss.clone(),
            Party::session(view),
            LineKind::Tell,
            text.to_string(),
            1,
        );
        m.delivery = Delivery::Noted;
        if let Err(e) = self.0.store.put_line(&m).await {
            tracing::info!(session = %view.id, error = %e, "a session's charge wasn't noted on its line");
            return;
        }
        let _ = self.0.events.send(DeskEvent::Line {
            message: Box::new(m),
            removed: false,
        });
    }

    /// What `id`'s boss said to it that hasn't gone in never will: it no
    /// longer runs the session. Each is marked withdrawn in the thread.
    async fn charge_withdraw(&self, id: Uuid) {
        match self.0.store.line_withdraw_overseers(&id.to_string()).await {
            Ok(rows) => {
                for m in rows {
                    let _ = self.0.events.send(DeskEvent::Line {
                        message: Box::new(m),
                        removed: false,
                    });
                }
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "couldn't withdraw a boss's messages")
            }
        }
    }

    /// `boss`, the boss of `scope`, takes `id` on (`how`), as `by`: the
    /// boss itself, or the person handing it over. Only a session in its
    /// scope can be; the charge is that scope's. Taking on one already the
    /// boss's changes nothing.
    pub async fn take_on(
        &self,
        id: Uuid,
        boss: &Party,
        how: How,
        scope: &Scope,
        by: &By,
    ) -> Result<ChargeView, DeskError> {
        let view = self.view(id)?;
        if !self.charges_loaded() {
            return Err(DeskError::Conflict(
                "Desk can't read which sessions bosses run just now; try again shortly.".into(),
            ));
        }
        charge::chargeable(&view, scope, &self.bossed())
            .map_err(|e: NotChargeable| DeskError::Conflict(e.to_string()))?;
        // Only on an engine whose every call Desk checks and refuses when it
        // can't: a stopped Codex session would come back without it.
        if crate::grant::is_served(&boss.id) && !crate::engine::boss_safe(view.engine) {
            return Err(DeskError::Conflict(format!(
                "A boss on another hub runs only sessions Desk checks every call of, so not {}.",
                view.label()
            )));
        }
        if crate::grant::is_served(&boss.id) && !self.servable_launch(id) {
            return Err(DeskError::Conflict(format!(
                "{} runs without Desk's closed check of each call, so a boss on another hub can't run it; stop it, then hand it over.",
                view.label()
            )));
        }
        let writing = self.0.charge_write.lock().await;
        let existing = self.charge_of(id).filter(Charge::live);
        if let Some(c) = existing.as_ref().filter(|c| c.boss == boss.id) {
            let wheel = self.wheel_of(id).unwrap_or(Wheel::Boss);
            return Ok(self.charge_view(c, wheel));
        }
        self.0
            .state
            .lock()
            .charges
            .names
            .insert(boss.id.clone(), boss.name.clone());
        let mut c = Charge::new(id, &boss.id, how, scope.group().map(str::to_string));
        // From another boss: the person driving it keeps driving.
        let wheel = match existing {
            Some(_) => self.wheel_of(id).unwrap_or(Wheel::Boss),
            None => Wheel::Boss,
        };
        if wheel.person() {
            c.wheel = wheel;
            c.wheel_since = Some(c.since);
        }
        let shown = self.put_charge(c, wheel).await?;
        drop(writing);
        let name = view.label().to_string();
        let text = match by.party.kind {
            PartyKind::You => format!("handed {name} to {}", boss.name),
            _ => format!("took on {name}"),
        };
        self.note(by.event(Kind::TakenOn, Some(Party::session(&view)), text));
        self.charge_note(
            &view,
            boss,
            "I'm running this session with the person now. Ask me (to: \"desk\") when you're unsure; they can take over at any time.",
        )
        .await;
        Ok(shown)
    }

    /// Writes down that `id`, a session about to start, is `boss`'s from
    /// the start, in `group`: the boss started it. It is written as
    /// [`Self::reserve_charge`] made it and as it stands now: it shows
    /// already, so the person may have taken its wheel since.
    pub(super) async fn charge_started(
        &self,
        id: Uuid,
        boss: &Party,
        group: Option<&str>,
    ) -> Result<(), DeskError> {
        self.0
            .state
            .lock()
            .charges
            .names
            .insert(boss.id.clone(), boss.name.clone());
        let _writing = self.0.charge_write.lock().await;
        let c = self
            .charge_of(id)
            .unwrap_or_else(|| Charge::new(id, &boss.id, How::Started, group.map(str::to_string)));
        let wheel = self.wheel_of(id).unwrap_or(c.wheel);
        self.put_charge(c, wheel).await.map(drop)
    }

    /// Makes `id`, a session about to start, `boss`'s in `st`, under the
    /// same lock its record goes in with: no one ever sees it there and
    /// unrun, so a boss that takes on every session never takes this one
    /// on as it starts. One that fails to start is forgotten with it. It is
    /// placing while what this returns is held.
    pub(super) fn reserve_charge(
        &self,
        st: &mut super::State,
        id: Uuid,
        boss: &Party,
        group: Option<&str>,
    ) -> Placing<'_> {
        st.charges.names.insert(boss.id.clone(), boss.name.clone());
        let c = Charge::new(id, &boss.id, How::Started, group.map(str::to_string));
        st.charges.rows.insert(id, c);
        st.charges.placing.insert(id);
        Placing { desk: self, id }
    }

    /// Whether `id` starts in its boss's charge and isn't yet in its group
    /// and grant: no one judges what holds it until it is.
    pub fn charge_placing(&self, id: Uuid) -> bool {
        self.0.state.lock().charges.placing.contains(&id)
    }

    /// Says that `c`, the charge of a session that never ran, is forgotten:
    /// let go, as any charge that ends, so none is left showing.
    pub(super) fn charge_forgotten(&self, mut c: Charge) {
        let now = crew::now();
        c.released_at = Some(now);
        c.updated_at = now;
        let view = self.charge_view(&c, Wheel::Boss);
        let _ = self.0.events.send(DeskEvent::Charge {
            charge: Box::new(view),
        });
    }

    /// Notes in `view`'s thread that `boss`, which started it, runs it.
    pub(super) async fn started_note(&self, view: &crate::model::SessionView, boss: &Party) {
        self.charge_note(
            view,
            boss,
            "I started this session for the person and I'm running it with them. Ask me (to: \"desk\") when you're unsure; they can take over at any time.",
        )
        .await;
    }

    /// `id`, which a boss no longer overseeing ran, passes to `boss`; or,
    /// when it can't be run any more (it ended), is let go.
    pub async fn pass_charge(
        &self,
        id: Uuid,
        boss: &Party,
        scope: &Scope,
        by: &By,
    ) -> Result<ChargeView, DeskError> {
        let view = self.view(id)?;
        match charge::chargeable(&view, scope, &self.bossed()) {
            Ok(()) => {
                let how = self.charge_of(id).map_or(How::Taken, |c| c.how);
                self.take_on(id, boss, how, scope, by).await
            }
            Err(_) => self.release(id, by).await,
        }
    }

    /// `id`'s boss lets it go, or the person takes it back (`by`). Its row
    /// stays, so a boss that takes on every session never takes it again.
    pub async fn release(&self, id: Uuid, by: &By) -> Result<ChargeView, DeskError> {
        self.release_as(id, by, charge::ReleasedBy::Boss).await
    }

    /// [`Self::release`] by a boss whose session's work is done: it still
    /// ends it.
    pub async fn release_done(&self, id: Uuid, by: &By) -> Result<ChargeView, DeskError> {
        self.release_as(id, by, charge::ReleasedBy::Done).await
    }

    /// [`Self::release`] by Desk, as `id`'s grant no longer lets its served
    /// boss run it.
    pub async fn release_lapsed(&self, id: Uuid) -> Result<ChargeView, DeskError> {
        self.release_as(id, &By::grant_not_live(), charge::ReleasedBy::Grant)
            .await
    }

    async fn release_as(
        &self,
        id: Uuid,
        by: &By,
        why: charge::ReleasedBy,
    ) -> Result<ChargeView, DeskError> {
        let view = self.view(id)?;
        let writing = self.0.charge_write.lock().await;
        let Some(mut c) = self.charge_of(id).filter(Charge::live) else {
            return Err(DeskError::Conflict("No boss runs that session.".into()));
        };
        // What it said and the person held goes nowhere: before the release
        // lets it through, and again for anything said meanwhile.
        self.charge_withdraw(id).await;
        let now = crew::now();
        c.released_at = Some(now);
        let released_by = match by.party.kind {
            PartyKind::You => charge::ReleasedBy::Person,
            _ => why,
        };
        c.released_by = Some(released_by);
        c.updated_at = now;
        let boss = Party::manager(&c.boss, &self.boss_name(&c.boss));
        let c_boss = c.boss.clone();
        let served = crate::grant::is_served(&c.boss);
        let wheel = c.wheel;
        let shown = self.put_charge(c, wheel).await?;
        drop(writing);
        self.charge_withdraw(id).await;
        // A boss served from a grant let go of it: the turn it set going
        // ends here, so nothing of its work goes on under the person's own
        // rules. The person starts it again if they want it. A dialog its
        // terminal shows stays the person's to answer or clear. One its
        // grant no longer lets it run finishes its turn: the grant that
        // holds it next takes it on as it is.
        if served
            && released_by != charge::ReleasedBy::Grant
            && matches!(
                view.state,
                crate::model::SessionState::Working
                    | crate::model::SessionState::Blocked
                    | crate::model::SessionState::Asking
            )
        {
            if let Err(e) = self.interrupt(id, Some(By::desk("Its boss no longer runs it."))) {
                tracing::info!(%id, error = %e, "a session let go by its served boss wasn't interrupted");
            }
        }
        let name = view.label().to_string();
        let text = match by.party.kind {
            PartyKind::You => format!("took {name} back from {}", boss.name),
            _ => format!("let {name} go"),
        };
        self.note(by.event(Kind::Released, Some(Party::session(&view)), text));
        self.charge_note(
            &view,
            &boss,
            "I'm no longer running this session: the person runs it on their own now. \
             Send Desk no more reports or questions about it; talk to the person.",
        )
        .await;
        // What it asked its boss and still waits on is the person's now: no
        // boss answers it. So too when a served boss is let go, by Desk (its
        // grant no longer live) or by itself: its home answers it no more.
        let why = match by.party.kind {
            PartyKind::You => Some("You took this session back, so its question is yours."),
            PartyKind::Desk if served => {
                Some("Its boss no longer runs this session, so its question is yours.")
            }
            _ if served => Some("Its boss let this session go, so its question is yours."),
            _ => None,
        };
        if let Some(why) = why {
            self.asks_to_person(id, &c_boss, by, why).await;
        }
        Ok(shown)
    }

    /// Gives the person every question `id` asked `boss` on its line that
    /// still waits, `by` saying `why`: no boss answers it now.
    async fn asks_to_person(&self, id: Uuid, boss: &str, by: &By, why: &str) {
        let asks = match self.0.store.line_open_asks(Some(boss)).await {
            Ok(asks) => asks,
            Err(e) => {
                tracing::info!(session = %id, error = %e, "a released session's questions weren't read");
                return;
            }
        };
        for ask in asks
            .into_iter()
            .filter(|a| a.from_session() == Some(id) && a.asked == Some(crate::line::Asked::Open))
        {
            let why = crate::line::Escalation {
                why: why.into(),
                options: Vec::new(),
                draft: None,
            };
            if let Err(e) = self.line_escalate(ask.id, by, why).await {
                tracing::info!(session = %id, error = %e, "a released session's question wasn't given to the person");
            }
        }
    }

    /// The person takes the wheel of `id` until they hand it back.
    pub async fn drive(&self, id: Uuid) -> Result<ChargeView, DeskError> {
        let view = self.view(id)?;
        let _writing = self.0.charge_write.lock().await;
        let Some(mut c) = self.charge_of(id).filter(Charge::live) else {
            return Err(DeskError::Conflict("No boss runs that session.".into()));
        };
        let now = crew::now();
        c.wheel = Wheel::PersonPinned;
        c.wheel_since = Some(now);
        c.updated_at = now;
        let shown = self.put_charge(c, Wheel::PersonPinned).await?;
        self.note(By::you().event(
            Kind::Driving,
            Some(Party::session(&view)),
            format!("is driving {} until they hand it back", view.label()),
        ));
        Ok(shown)
    }

    /// The person hands `id` back to its boss: what the boss said to it
    /// while they drove goes in now.
    pub async fn hand_back(&self, id: Uuid) -> Result<ChargeView, DeskError> {
        let view = self.view(id)?;
        let _writing = self.0.charge_write.lock().await;
        let Some(c) = self.charge_of(id).filter(Charge::live) else {
            return Err(DeskError::Conflict("No boss runs that session.".into()));
        };
        let boss = self.boss_name(&c.boss);
        let shown = self.wheel_back(c).await?;
        self.note(By::you().event(
            Kind::HandedBack,
            Some(Party::session(&view)),
            format!("handed {} back to {boss}", view.label()),
        ));
        Ok(shown)
    }

    /// The boss has `c`'s wheel again, from now: input before doesn't take
    /// it back.
    async fn wheel_back(&self, mut c: Charge) -> Result<ChargeView, DeskError> {
        let now = crew::now();
        c.wheel = Wheel::Boss;
        c.wheel_since = Some(now);
        c.updated_at = now;
        let id = c.session;
        let shown = self.put_charge(c, Wheel::Boss).await?;
        self.charge_release_held(id).await;
        Ok(shown)
    }

    /// What `id`'s boss said to it while the person drove goes in: typed in
    /// now, and Desk's plugin, waiting for a message, hears of it.
    async fn charge_release_held(&self, id: Uuid) {
        match self.0.store.line_inbox(&id.to_string()).await {
            Ok(rows) => {
                for m in rows
                    .into_iter()
                    .filter(|m| m.from.kind == PartyKind::Manager && m.kind == LineKind::Tell)
                {
                    let _ = self.0.events.send(DeskEvent::Line {
                        message: Box::new(m),
                        removed: false,
                    });
                }
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "couldn't read what waited for a session")
            }
        }
        let desk = self.clone();
        tokio::spawn(async move { desk.line_pump(id).await });
    }

    /// Writes down each change of hands since last looked: the person took
    /// a wheel by their input, or it came back once their hold was up.
    async fn charge_settle(&self) {
        let changed: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.charges
                .rows
                .values()
                .filter(|c| c.live())
                .filter(|c| c.wheel != Wheel::PersonPinned && Self::wheel_now(&st, c) != c.wheel)
                .map(|c| c.session)
                .collect()
        };
        for id in changed {
            let Ok(view) = self.view(id) else {
                continue;
            };
            // Read again, as the writes' own: since it was listed the person
            // may have taken the wheel, or it may have been let go.
            let _writing = self.0.charge_write.lock().await;
            let read = {
                let st = self.0.state.lock();
                st.charges.rows.get(&id).filter(|c| c.live()).map(|c| {
                    (
                        c.clone(),
                        Self::wheel_now(&st, c),
                        Self::last_input(&st, id),
                        Self::hold_of(&st, &c.boss),
                    )
                })
            };
            let Some((mut c, now, input, hold)) =
                read.filter(|(c, now, ..)| c.wheel != Wheel::PersonPinned && *now != c.wheel)
            else {
                continue;
            };
            let result = match now {
                Wheel::Person => {
                    c.wheel = Wheel::Person;
                    c.wheel_since = input.or(Some(crew::now()));
                    c.updated_at = crew::now();
                    let done = self.put_charge(c, Wheel::Person).await;
                    if done.is_ok() {
                        self.note(By::you().event(
                            Kind::Driving,
                            Some(Party::session(&view)),
                            format!("is driving {}", view.label()),
                        ));
                    }
                    done
                }
                Wheel::Boss => {
                    let boss = Party::manager(&c.boss, &self.boss_name(&c.boss));
                    let done = self.wheel_back(c).await;
                    if done.is_ok() {
                        self.note(crew::Event::new(
                            Kind::HandedBack,
                            boss,
                            Some(Party::session(&view)),
                            format!("has {} back after {}", view.label(), quiet_for(hold)),
                        ));
                    }
                    done
                }
                Wheel::PersonPinned => continue,
            };
            if let Err(e) = result {
                tracing::warn!(session = %view.id, error = %e, "couldn't write down who drives a session");
            }
        }
    }

    /// The charges' own loop: who has each wheel is written down as it
    /// changes hands, and a forgotten session's charge goes with it.
    pub(super) async fn charge_loop(self) {
        // Read again until they are, waiting longer each time.
        let mut wait = Duration::from_secs(1);
        while !self.charges_loaded() {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            if self.charge_load().await {
                break;
            }
            wait = (wait * 2).min(Duration::from_secs(60));
        }
        let mut rx = self.0.events.subscribe();
        let mut tick = tokio::time::interval(SETTLE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => self.charge_settle().await,
                ev = rx.recv() => match ev {
                    Ok(DeskEvent::Removed { id }) => {
                        let mut st = self.0.state.lock();
                        st.charges.rows.remove(&id);
                        st.charges.driven.remove(&id);
                    }
                    Ok(DeskEvent::Session { session })
                        if self.charge_of(session.id).is_some_and(|c| c.live()) =>
                    {
                        self.charge_settle().await
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }
}

/// How long the person was quiet before a wheel came back, in words:
/// "2 quiet minutes", "1 quiet minute", "30 quiet seconds".
fn quiet_for(hold: chrono::Duration) -> String {
    match hold.num_minutes() {
        0 => format!("{} quiet seconds", hold.num_seconds().max(1)),
        1 => "1 quiet minute".into(),
        n => format!("{n} quiet minutes"),
    }
}

/// The repository a session's own folder is: its `origin`'s address and
/// its checkouts (the folder itself and, for a worktree, the main one).
struct OwnRepo {
    origin: Option<String>,
    checkouts: Vec<std::path::PathBuf>,
    /// Every remote's every address, fetch and push, as git uses them.
    remotes: Vec<String>,
    /// It says `push.followTags`.
    follow_tags: bool,
    /// What `gh repo set-default` wrote: each `remote.*.gh-resolved`.
    gh_resolved: Vec<String>,
    /// It has git hooks: a file in its hooks folder (`core.hooksPath`'s,
    /// when set) that isn't one of git's samples.
    hooks: bool,
}

impl OwnRepo {
    fn named(&self, named: &[String], home: &std::path::Path) -> bool {
        charge::repo_named(
            self.origin.as_deref(),
            &self.checkouts,
            named,
            home,
            &crate::computer::boss::resolve_real,
        )
    }
}

/// The repository whose top is `own`, a session's own folder; `None` when
/// it is no repository's top (a nested folder, no repository at all).
fn repo_of_own(own: &std::path::Path) -> Option<OwnRepo> {
    use crate::computer::boss::resolve_real;
    let own_real = resolve_real(own)?;
    let top = git_line(own, &["rev-parse", "--show-toplevel"])
        .and_then(|t| resolve_real(std::path::Path::new(&t)))?;
    if top != own_real {
        return None;
    }
    let mut checkouts = vec![top];
    // A worktree's main checkout holds the repository it shares.
    if let Some(common) = git_line(
        own,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        let common = std::path::PathBuf::from(common);
        if let Some(main) = common
            .file_name()
            .filter(|n| *n == ".git")
            .and_then(|_| common.parent())
            .and_then(resolve_real)
        {
            if !checkouts.contains(&main) {
                checkouts.push(main);
            }
        }
    }
    Some(OwnRepo {
        // Where a push to it goes: its push address, when it has one.
        origin: git_line(own, &["remote", "get-url", "--push", "origin"]),
        checkouts,
        remotes: remotes_in(own),
        follow_tags: git_line(own, &["config", "--bool", "--get", "push.followTags"])
            .is_some_and(|v| v == "true"),
        gh_resolved: gh_resolved_in(own),
        hooks: has_hooks(own),
    })
}

/// Every address of every remote of the repository at `dir`, fetch and
/// push, as git uses them and as they are written.
fn remotes_in(dir: &std::path::Path) -> Vec<String> {
    let mut remotes: Vec<String> = git_lines(dir, &["remote", "-v"])
        .iter()
        .chain(&git_lines(
            dir,
            &["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"],
        ))
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect();
    remotes.sort();
    remotes.dedup();
    remotes
}

/// What `gh repo set-default` wrote in the repository at `dir`: each
/// `remote.*.gh-resolved`.
fn gh_resolved_in(dir: &std::path::Path) -> Vec<String> {
    git_lines(
        dir,
        &["config", "--get-regexp", r"^remote\..*\.gh-resolved$"],
    )
    .iter()
    .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
    .collect()
}

/// Whether `gh`, run in `dir` and told no repository, acts on `origin`'s:
/// every remote and its default are that one, and nothing in the
/// environment sessions start with (Desk's own) names another.
fn gh_acts_on_origin(dir: &std::path::Path) -> bool {
    let origin = git_line(dir, &["remote", "get-url", "origin"]);
    let env = ["GH_REPO", "GH_HOST"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    !env && charge::remotes_one_repo(origin.as_deref(), &remotes_in(dir))
        && charge::gh_resolved_named(origin.as_deref(), &gh_resolved_in(dir))
}

/// Whether the repository at `own` has git hooks: anything in the folder
/// git runs them from that isn't one of its samples. One it can't read
/// counts as having them.
fn has_hooks(own: &std::path::Path) -> bool {
    let Some(dir) = git_line(
        own,
        &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
    ) else {
        return true;
    };
    match std::fs::read_dir(&dir) {
        Ok(entries) => entries.flatten().any(|e| {
            !e.file_name().to_string_lossy().ends_with(".sample")
                && e.file_type().is_ok_and(|t| !t.is_dir())
        }),
        // No hooks folder: none.
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// How long `origin` has to say where its default branch is.
const LS_REMOTE_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// How long GitHub has to say how a branch is protected.
const GITHUB_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// How long after Desk is asked of a merge it may still read whether a check
/// applies to it: the refusal of one it couldn't read has to reach the
/// session's hook, which lets the call run once it stops waiting.
const NONE_WITHIN: std::time::Duration = std::time::Duration::from_secs(8);
const _: () = assert!(NONE_WITHIN.as_secs() < crate::claude::CALL_WAIT_SECS);

/// How long what GitHub said of a branch's protection is kept.
const PROTECTION_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How long a branch's protection GitHub couldn't say is taken as none.
const UNREAD_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// GitHub's REST path for `repo` and `tail`, each of `tail` one segment
/// however it is spelled (a branch's `#`, `%` or `/`).
fn github_path(repo: &crate::repos::Repo, tail: &[&str]) -> String {
    let mut url = url::Url::parse("https://api.github.com").expect("a base");
    url.path_segments_mut()
        .expect("a base")
        .extend(["repos", repo.owner.as_str(), repo.name.as_str()])
        .extend(tail);
    url.path().trim_start_matches('/').to_string()
}

/// What a push from `dir` reads of its repository
/// ([`crate::computer::boss::Pushing`]): none outside one.
fn pushing_from(dir: &std::path::Path) -> Option<crate::computer::boss::Pushing> {
    git_line(dir, &["rev-parse", "--show-toplevel"])?;
    let default_branch = git_line(
        dir,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    )
    .map(|d| d.strip_prefix("origin/").map(str::to_string).unwrap_or(d));
    let published = default_branch.as_deref().is_some_and(|d| {
        git_line(
            dir,
            &[
                "rev-parse",
                "-q",
                "--verify",
                &format!("refs/remotes/origin/{d}"),
            ],
        )
        .is_some()
    });
    let pulls_into = git_line(dir, &["remote", "get-url", "--push", "origin"])
        .as_deref()
        .and_then(crate::repos::repo_of)
        .filter(|r| published && r.host == "github.com");
    Some(crate::computer::boss::Pushing {
        branch: git_line(dir, &["symbolic-ref", "--short", "-q", "HEAD"]),
        default_branch,
        push_to: push_to(dir),
        pulls_into,
    })
}

/// What `cmd` prints, read as it prints it, once it ends well before
/// `until`: none when it fails, or is killed for taking longer.
fn output_until(mut cmd: std::process::Command, until: std::time::Instant) -> Option<String> {
    use std::io::Read;
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = said.send(stdout.read_to_string(&mut out).map(|_| out));
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    }
    heard
        .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
        .ok()?
        .ok()
}

/// [`git_line`], given `within` to answer, never asking for a password or
/// a passphrase; `None` when it doesn't answer in time.
fn git_line_within(
    dir: &std::path::Path,
    args: &[&str],
    within: std::time::Duration,
) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=5",
        );
    }
    let out = output_until(cmd, std::time::Instant::now() + within)?;
    let line = out.lines().next().unwrap_or_default().trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// Git's own commands and those it finds where a session finds them: in
/// `cwd`, through its login `shell` (`-lc`, as Codex runs its commands)
/// with `env`, so an external `git-<name>` on a path the shell's profile
/// sets counts. None when that shell can't say within [`GIT_WITHIN`].
fn git_commands(
    shell: &str,
    cwd: &std::path::Path,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<HashSet<String>> {
    use std::io::Read;
    let mut child = std::process::Command::new(shell)
        .args(["-lc", "git --list-cmds=main,others"])
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let until = std::time::Instant::now() + GIT_WITHIN;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    let commands = commands_of(&out);
    (!commands.is_empty()).then_some(commands)
}

/// How long a session's login shell has to say git's commands.
const GIT_WITHIN: Duration = Duration::from_secs(5);

/// The commands `git --list-cmds` says, one a line.
fn commands_of(listed: &str) -> HashSet<String> {
    listed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Git's aliases from `git config -z --get-regexp ^alias\.`: each entry
/// its key, a newline, then its value whole, however many lines it has.
fn aliases_of(z: &str) -> HashMap<String, String> {
    z.split('\0')
        .filter_map(|e| {
            let (k, v) = e.split_once('\n')?;
            Some((k.strip_prefix("alias.")?.to_string(), v.to_string()))
        })
        .collect()
}

/// Every line git prints in `dir`; none when it can't say.
fn git_lines(dir: &std::path::Path, args: &[&str]) -> Vec<String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Where a bare `git push` in `dir` sends its branch, as git's `@{push}`
/// says (`origin/feat/x`): none when its config doesn't say plainly
/// (`push.default` of `matching` or `nothing`, a remote's own push
/// refspecs) or git can't tell.
fn push_to(dir: &std::path::Path) -> Option<String> {
    let default = git_line(dir, &["config", "push.default"]);
    let refspecs = git_lines(dir, &["config", "--get-regexp", r"^remote\..*\.push$"]);
    if matches!(default.as_deref(), Some("matching" | "nothing")) || !refspecs.is_empty() {
        return None;
    }
    git_line(
        dir,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{push}",
        ],
    )
}

/// One line git prints in `dir`, or `None` when it can't say.
fn git_line(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// Whether `command`, run in `cwd`, may change one of `settings`
/// (agents' own config files and folders, each inside its workspace), as
/// far as its words can tell. It errs towards yes, as Act fully allows
/// whatever it says no to. A word of it is held when, as a path (`~` and
/// `$HOME` read as home; a relative one read from `cwd`, from home, and
/// from every absolute path the command names, as a `cd` may have gone
/// there):
/// - it is inside a workspace, or names one of a workspace's own
///   folders above it short of home (`~/.workforce`, its `agents`);
/// - it can't be read (a variable, a substitution, a glob) and ends in,
///   or passes through, a settings file or folder's name.
///
/// Words can't catch everything a program might build at run time: the
/// budget is the person's because Desk's card is how it changes.
/// [`command_may_touch_settings`] for a command run in `runs_in` (a Devin
/// command's `workdir`; none when Desk can't tell where it runs), read from
/// there and from the session's folder `session`. Where it runs not known,
/// any command that may write counts.
pub(crate) fn command_at_may_touch_settings(
    command: &str,
    runs_in: Option<&std::path::Path>,
    session: &std::path::Path,
    settings: &[std::path::PathBuf],
    home: &std::path::Path,
) -> bool {
    match runs_in {
        None => may_write(command),
        Some(at) => [at, session]
            .iter()
            .any(|base| command_may_touch_settings(command, base, settings, home)),
    }
}

pub(crate) fn command_may_touch_settings(
    command: &str,
    cwd: &std::path::Path,
    settings: &[std::path::PathBuf],
    home: &std::path::Path,
) -> bool {
    use std::path::{Component, Path, PathBuf};
    // Only what may write is held: a command made only of reads, with no
    // output sent to a file, changes nothing.
    if !may_write(command) {
        return false;
    }
    // `p` as its links and `.`/`..` resolve, as far as it exists.
    fn real(p: &Path) -> PathBuf {
        let mut lexical = PathBuf::new();
        for c in p.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    lexical.pop();
                }
                c => lexical.push(c),
            }
        }
        let mut head = lexical.clone();
        let mut tail = Vec::new();
        loop {
            if let Some(r) = crate::computer::boss::resolve_real(&head) {
                return tail
                    .iter()
                    .rev()
                    .fold(r, |acc, t: &std::ffi::OsString| acc.join(t));
            }
            match (head.file_name().map(|n| n.to_os_string()), head.parent()) {
                (Some(name), Some(up)) => {
                    tail.push(name);
                    head = up.to_path_buf();
                }
                _ => return lexical,
            }
        }
    }
    let home_real = real(home);
    let roots: Vec<PathBuf> = {
        let mut r: Vec<PathBuf> = settings
            .iter()
            .filter_map(|s| s.parent().map(real))
            .collect();
        r.sort();
        r.dedup();
        r
    };
    // A workspace, or a folder of its above it and short of home.
    let guarded: Vec<PathBuf> = roots
        .iter()
        .flat_map(|r| {
            r.ancestors()
                .take_while(|a| a.starts_with(&home_real) && *a != home_real)
                .map(Path::to_path_buf)
                .collect::<Vec<_>>()
        })
        .chain(roots.iter().cloned())
        .collect();
    let names: Vec<String> = settings
        .iter()
        .filter_map(|s| s.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let home_s = home.display().to_string();
    // Quotes and escapes only join what they touch: `.work"force"` is
    // `.workforce` to the shell.
    let text = command
        .replace(['\'', '"', '\\'], "")
        .replace("${HOME}", &home_s)
        .replace("$HOME", &home_s);
    let words: Vec<String> = text
        .split(|c: char| c.is_whitespace() || ";|&()<>=:,".contains(c))
        .filter(|w| !w.is_empty())
        .map(|w| match w {
            "~" => home_s.clone(),
            w => match w.strip_prefix("~/") {
                Some(rest) => format!("{home_s}/{rest}"),
                None => w.to_string(),
            },
        })
        .collect();
    let mut bases = vec![real(cwd), home_real.clone()];
    bases.extend(
        words
            .iter()
            .filter(|w| w.starts_with('/'))
            .map(|w| real(Path::new(w))),
    );
    if bases.iter().any(|b| roots.iter().any(|r| b.starts_with(r))) {
        return true;
    }
    let held = |p: &Path| {
        let p = real(p);
        roots.iter().any(|r| p.starts_with(r)) || guarded.contains(&p)
    };
    // A word that can't be read (a variable, a substitution, a glob) may
    // be a path into a workspace, wherever the settings name is said.
    let unread = |w: &str| w.contains(['$', '`', '*', '?', '[']);
    // It ends in a settings file or folder's name (`config.toml`,
    // `$W/heartbeats`), not merely passes one (`~/.local/bin`).
    let through = |w: &str| {
        let last = w.trim_end_matches('/').rsplit('/').next().unwrap_or(w);
        names.iter().any(|n| n == last)
    };
    if words.iter().any(|w| unread(w)) && words.iter().any(|w| through(w)) {
        return true;
    }
    words.iter().any(|w| {
        if unread(w) {
            return false;
        }
        match w.starts_with('/') {
            true => held(Path::new(w)),
            false => bases.iter().any(|b| held(&b.join(w))),
        }
    })
}

/// Whether `command` may write anything: anything but a chain of plain
/// reads (`cat`, `grep`, `ls`, `sed` without `-i`, `find` without
/// `-exec` or `-delete`, …) with no output redirected to a file. What it
/// doesn't know counts as a write.
pub(crate) fn may_write(command: &str) -> bool {
    // Only programs that can't write a file, whatever they are given.
    const READS: &[&str] = &[
        "cat",
        "head",
        "tail",
        "less",
        "more",
        "grep",
        "egrep",
        "fgrep",
        "rg",
        "ls",
        "wc",
        "stat",
        "file",
        "du",
        "df",
        "pwd",
        "echo",
        "printf",
        "true",
        "test",
        "[",
        "diff",
        "cmp",
        "jq",
        "cut",
        "tr",
        "column",
        "nl",
        "basename",
        "dirname",
        "realpath",
        "readlink",
        "which",
        "type",
        "date",
        "id",
        "whoami",
        "uname",
        "hostname",
        "sed",
        "find",
        "od",
        "md5sum",
        "sha256sum",
        "cd",
    ];
    // What runs the program after it: judged by that program.
    const WRAPS: &[&str] = &["env", "command", "nice", "time", "nohup"];
    // Output into a file: `>` and `>>`, but not `2>&1` or `>/dev/null`.
    let cleaned = command
        .replace("2>&1", "")
        .replace(">&2", "")
        .replace(">/dev/null", "")
        .replace("> /dev/null", "")
        .replace("2>/dev/null", "");
    if cleaned.contains('>') || cleaned.contains("tee ") {
        return true;
    }
    cleaned
        .split(['|', ';', '&', '\n', '(', ')', '`'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .any(|segment| {
            let all: Vec<&str> = segment.split_whitespace().collect();
            let mut words = all.as_slice();
            // A variable set first (`M=/x; …`, `LC_ALL=C sort`) and a
            // wrapper with its flags write nothing themselves.
            loop {
                match words.first() {
                    Some(w) if w.contains('=') && !w.starts_with('-') => words = &words[1..],
                    Some(w) if WRAPS.contains(&w.rsplit('/').next().unwrap_or(w)) => {
                        words = &words[1..];
                        while words.first().is_some_and(|w| w.starts_with('-')) {
                            words = &words[1..];
                        }
                    }
                    _ => break,
                }
            }
            let Some(program) = words.first() else {
                return false;
            };
            let program = program.rsplit('/').next().unwrap_or(program);
            if !READS.contains(&program) {
                return true;
            }
            let bare = |w: &&str| w.trim_matches(['\'', '"']).to_string();
            match program {
                // `-i` in any spelling (`-Ei`, `-ni`, `--in-place=.bak`), or a
                // script that writes or runs a command: `w`, `W` or `e`
                // after an address or alone (`1,$w f`, `/re/!w f`, `e cmd`),
                // or as an `s` flag (`s/a/b/w f`, `s/a/b/e`).
                "sed" => words.iter().skip(1).any(|w| {
                    let w = bare(w);
                    if w.starts_with("--in-place") {
                        return true;
                    }
                    // A script given as `--expression=…` is read as one.
                    let w = match w.strip_prefix("--expression=") {
                        Some(script) => script.to_string(),
                        None if w.starts_with("--") => return false,
                        None if w.starts_with('-') => return w.contains('i'),
                        None => w,
                    };
                    let chars: Vec<char> = w.chars().collect();
                    chars.iter().enumerate().any(|(i, c)| {
                        let next = chars.get(i + 1);
                        "wWe".contains(*c)
                            && (i == 0 || "0123456789$/~,!;{} ".contains(chars[i - 1]))
                            && (next.is_none_or(|n| n.is_whitespace())
                                // `w` straight before its file: `1,$w/path`.
                                || (*c != 'e' && next.is_some_and(|n| "/~$.".contains(*n))))
                    })
                }),
                "find" => words.iter().any(|w| {
                    matches!(
                        *w,
                        "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fls"
                    ) || w.starts_with("-fprint")
                }),
                "rg" => words.iter().any(|w| w.starts_with("--pre")),
                _ => false,
            }
        })
}

#[cfg(test)]
#[path = "charge_tests.rs"]
mod tests;

/// `branch` as a query's value: what isn't a letter, a digit or one of
/// `-_./` escaped.
fn branch_query(branch: &str) -> String {
    branch
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
