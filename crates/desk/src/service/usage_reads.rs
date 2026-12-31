//! Desk reads its logins' plans itself (DW-976) with the probe a move
//! makes ([`Desk::read_claude`]), which keeps its windows as any reading is
//! and lifts a stop or refusal from before when it serves. A login that may
//! be at its limit ([`Standing::at_limit`]) is never read, Check now
//! included: with extra usage on, the probe would be charged. It is said as
//! last heard until its reset, or until a session on it reports room; the
//! person can have it read all the same, warned that it may be charged
//! ([`Desk::check_anyway`]), as after a provider reset it early, and nothing
//! else can. Desk can't know this of a login never read, signed in again, or
//! used up elsewhere since it read with room: such a read may still be
//! charged. When its answer says the plan's windows, they show the limit,
//! which stops the next. One that says none, or doesn't come in time, shows
//! nothing, and Desk doesn't read that login by itself again until a session
//! on it reports its plan or it is signed in again.
//!
//! One never read is read whoever is there. A probe of a login with room is
//! a one-word call, which may start its 5-hour window, so one nearly full
//! and unheard of for a quarter of an hour, one whose reset has passed, or
//! one unread for half an hour is read only while Desk's window is in front
//! of the person. This computer's Codex is read through its own
//! `account/rateLimits/read`, which costs nothing, on the same cadence
//! whoever is there. Reads that fail wait longer each time; Check now reads
//! every other login, a few at a time. A window past its reset is said as
//! begun again.

use chrono::{DateTime, Utc};
use futures::StreamExt;
use uuid::Uuid;
use workforce_common::usage::{self, PlanKind, ReadDue, READS_AT_ONCE};

use super::failover::{last_heard, opening, when, Probing, Read, Untaught};
use super::identities::Raw;
use super::{Desk, DeskError, State};
use crate::engine::Engine;
use crate::engine_accounts::{self as accounts, Probe, Standing};
use crate::model::SessionState;
use crate::usage::{AskAnyway, CheckState, LimitWindow, LocalPlan, UsageCheck};

/// How recently a login's plan must have been read for Check now to report
/// it as it stands instead of reading it again.
const CHECKED_WITHIN: chrono::Duration = chrono::Duration::minutes(1);

/// What this computer's Codex is called when its plan is said.
const OWN_CODEX: &str = "this computer's Codex";

/// A login Desk reads the plan of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ReadOf {
    /// A Claude account, or (`None`) this computer's Claude Code sign-in.
    Claude(Option<Uuid>),
    Codex,
}

impl ReadOf {
    fn kind(self) -> PlanKind {
        match self {
            Self::Claude(_) => PlanKind::Claude,
            Self::Codex => PlanKind::Chatgpt,
        }
    }
}

/// Desk's last read of a login: when, and how many reads in a row before
/// it failed (none: it answered).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Tried {
    pub at: DateTime<Utc>,
    pub failures: u32,
}

/// How `name` stands as `standing` and `refused` say at `now`, the windows
/// `windows` as they stand then.
fn standing_check(
    kind: PlanKind,
    name: &str,
    standing: &Standing,
    refused: Option<&str>,
    windows: Vec<LimitWindow>,
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> UsageCheck {
    let named = opening(name);
    let windows: Vec<LimitWindow> = windows.into_iter().map(|w| w.as_of(now)).collect();
    let full = standing.held(now);
    let (state, said, until) = match (refused, full) {
        (Some(why), _) => (
            CheckState::Refused,
            format!("{named} was turned away: {why}"),
            None,
        ),
        (None, Some(full)) => (
            CheckState::Full,
            match full.until {
                Some(until) => format!(
                    "{named} is at its {} until {}",
                    full.window_name(),
                    when(until, tz)
                ),
                None => format!("{named} is at its {}", full.window_name()),
            },
            full.until,
        ),
        (None, None) => (
            CheckState::Room,
            {
                let room = match accounts::windows_said(&windows) {
                    said if said.is_empty() => format!("{named} has room"),
                    said => format!("{named} has room: {said}"),
                };
                match standing.held_said(now, |until| when(until, tz)) {
                    Some(held) => format!("{room}. It is {held}"),
                    None => room,
                }
            },
            None,
        ),
    };
    UsageCheck {
        kind,
        name: name.to_string(),
        state,
        said,
        windows,
        until,
        ask_anyway: None,
    }
}

/// `check` of Claude login `account`, which the person can have read anyway
/// when it is at its limit.
fn asking_anyway(check: UsageCheck, account: Option<Uuid>) -> UsageCheck {
    UsageCheck {
        ask_anyway: (check.state == CheckState::Full).then_some(AskAnyway { account }),
        ..check
    }
}

/// What is said of an account `name` that isn't signed in.
fn signed_out_said(name: &str) -> String {
    format!(
        "{} isn't signed in: sign it in again in Settings → Engines",
        opening(name)
    )
}

/// A login that couldn't be read, and why, in plain words.
fn unread(kind: PlanKind, name: &str, why: String) -> UsageCheck {
    UsageCheck {
        kind,
        name: name.to_string(),
        state: CheckState::Unread,
        said: why,
        windows: Vec::new(),
        until: None,
        ask_anyway: None,
    }
}

impl Desk {
    /// Reads, every [`super::Options::read_usage_every`] and as soon as a
    /// login is signed in, the logins due ([`Standing::read_due`]), one
    /// round at a time.
    pub(super) async fn usage_loop(self) {
        let Some(every) = self.0.opts.read_usage_every else {
            return;
        };
        if self.0.plans.is_none() {
            return;
        }
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {}
                () = self.0.usage_kick.notified() => {}
            }
            self.look_after_waits(Utc::now()).await;
            let _round = self.0.usage_reads.lock().await;
            let now = Utc::now();
            let due: Vec<(ReadOf, String)> = {
                let st = self.0.state.lock();
                self.usage_logins(&st)
                    .into_iter()
                    .filter(|(of, _)| Self::read_due(&st, *of, now))
                    .collect()
            };
            if !due.is_empty() {
                let read = self.read_all(due).await;
                tracing::debug!(logins = read.len(), "read the plans of logins due");
            }
        }
    }

    /// Looks at the needs again once the wait after a call that taught nothing
    /// is over ([`Self::waits_over`]): with every session stopped, nothing
    /// else would. Only while Desk is in front of the person, as the timer
    /// reads a login read before, since it may lead to a call that is charged: a
    /// wait that ends before then is kept for when they are back.
    pub(super) async fn look_after_waits(&self, now: DateTime<Utc>) {
        let over = {
            let mut st = self.0.state.lock();
            Self::attended_now(&st, now) && Self::waits_over(&mut st, now)
        };
        if over {
            self.accounts_moved().await;
        }
    }

    /// Account `id` was just signed in: its plan is read at once, whatever
    /// reads of its sign-in before did.
    pub(super) fn read_usage_soon(&self, id: Uuid) {
        {
            let mut st = self.0.state.lock();
            st.usage_tries.remove(&ReadOf::Claude(Some(id)));
            st.told_nothing.remove(&Raw::Account(id));
            st.unchecked.remove(&Some(id));
        }
        self.0.usage_kick.notify_one();
    }

    /// This computer's own Claude Code was signed in again at `at`, perhaps
    /// as who it was: what a call on it before then taught nothing of or
    /// failed at holds back no read or move now, so its plan is read again as
    /// it falls due, no sooner. A stop on its limit stands: it may be the
    /// same plan. What it was held for of one model is over: a hold that is
    /// wrong ends so, and one that isn't is made again by the next refusal.
    /// While it isn't known who that is, none ends until a read says.
    pub(super) fn own_signed_in_again(&self, at: DateTime<Utc>) {
        let ended = {
            let mut st = self.0.state.lock();
            let raw = Self::raw_of(&st, None);
            if st.told_nothing.get(&raw).is_some_and(|u| u.at <= at) {
                st.told_nothing.remove(&raw);
            }
            st.unchecked.remove(&None);
            if st.own_known {
                Self::own_holds_end(&mut st, at)
            } else {
                st.own_login_at = st.own_login_at.max(Some(at));
                false
            }
        };
        self.keep_standing();
        if ended {
            tracing::info!("this computer's Claude Code was signed in again: its login is no longer held for one model");
            self.announce_accounts();
            self.models_changed();
        }
    }

    /// Reads every login's plan now (of `kind` alone when given), as the
    /// person asked: one read in the last minute is said as it stands,
    /// the rest read a few at a time, those waiting after failed reads or
    /// turned away too. One that may be at its limit isn't read, and is said
    /// so ([`Self::unasked`]), as is an account whose sign-in can't be used.
    pub async fn check_usage(&self, kind: Option<PlanKind>) -> Vec<UsageCheck> {
        if self.0.plans.is_none() {
            return Vec::new();
        }
        let _round = self.0.usage_reads.lock().await;
        let (now, tz) = (Utc::now(), self.timezone());
        let of_kind = |k: PlanKind| kind.is_none_or(|want| want == k);
        let (fresh, signed_out, stale) = {
            let st = self.0.state.lock();
            let signed_out: Vec<UsageCheck> = st
                .accounts
                .iter()
                .filter(|_| self.0.opts.account_keys.is_some() && of_kind(PlanKind::Claude))
                .filter(|a| {
                    a.engine == Engine::Claude
                        && (!st.signed_in_accounts.contains(&a.id)
                            || st
                                .sign_in_problems
                                .get(&a.id)
                                .is_some_and(|p| *p != accounts::SignInProblem::Unreadable))
                })
                .map(|a| unread(PlanKind::Claude, &a.name, signed_out_said(&a.name)))
                .collect();
            let (fresh, stale): (Vec<_>, Vec<_>) = self
                .usage_logins(&st)
                .into_iter()
                .filter(|(of, _)| of_kind(of.kind()))
                .partition(|(of, _)| Self::read_lately(&st, *of, now));
            let fresh: Vec<UsageCheck> = fresh
                .into_iter()
                .map(|(of, name)| Self::as_stands(&st, of, &name, now, tz))
                .collect();
            (fresh, signed_out, stale)
        };
        let read = self.read_all(stale).await;
        fresh.into_iter().chain(read).chain(signed_out).collect()
    }

    /// Reads Claude login `side` once though it may be at its limit, as the
    /// person, warned that it may be charged as extra usage, asked. What it
    /// finds says when it resets, or that it has room: its provider may have
    /// reset it early, or its plan have grown.
    pub(crate) async fn check_anyway(&self, side: Option<Uuid>) -> Result<UsageCheck, DeskError> {
        let _round = self.0.usage_reads.lock().await;
        let of = ReadOf::Claude(side);
        let name = {
            let st = self.0.state.lock();
            self.usage_logins(&st)
                .into_iter()
                .find_map(|(login, name)| (login == of).then_some(name))
                .filter(|_| self.0.plans.is_some())
                .ok_or_else(|| {
                    DeskError::Invalid(
                        "Desk can't read that login's plan: it isn't signed in".into(),
                    )
                })?
        };
        Ok(self.read_one(of, &name, Probing::Anyway).await)
    }

    /// The logins whose plans Desk can read, by name: each Claude account
    /// signed in here, this computer's Claude Code sign-in when it is on a
    /// plan and none of them, and its Codex when signed in to a plan.
    fn usage_logins(&self, st: &State) -> Vec<(ReadOf, String)> {
        let sign_ins = self.sign_ins();
        let accounts = st
            .accounts
            .iter()
            .filter(|_| self.0.opts.account_keys.is_some())
            .filter(|a| {
                a.engine == Engine::Claude
                    && st.signed_in_accounts.contains(&a.id)
                    && st
                        .sign_in_problems
                        .get(&a.id)
                        .is_none_or(|p| *p == accounts::SignInProblem::Unreadable)
            })
            .map(|a| (ReadOf::Claude(Some(a.id)), a.name.clone()));
        let own = (sign_ins.of(Engine::Claude).on_plan() && Self::own_account(st).is_none())
            .then(|| (ReadOf::Claude(None), accounts::OWN_SIGN_IN.to_string()));
        let codex = (self.program_of(Engine::Codex).is_ok()
            && sign_ins.of(Engine::Codex).plan_account().is_some())
        .then(|| (ReadOf::Codex, OWN_CODEX.to_string()));
        accounts.chain(own).chain(codex).collect()
    }

    /// The app said whether Desk's window is in front of the person: back
    /// in front of them, the logins due are read at once.
    pub fn attended(&self, attending: bool) {
        let back = {
            let mut st = self.0.state.lock();
            let now = Utc::now();
            let was = Self::attended_now(&st, now);
            st.attended_at = attending.then_some(now);
            attending && !was
        };
        if back {
            self.0.usage_kick.notify_one();
        }
    }

    /// When the app last said Desk's window is in front of the person.
    #[cfg(test)]
    pub(crate) fn attended_at(&self) -> Option<DateTime<Utc>> {
        self.0.state.lock().attended_at
    }

    /// Whether Desk's window is in front of the person at `now`, as the app
    /// last said within [`crate::away::PRESENCE_FRESH`].
    pub(super) fn attended_now(st: &State, now: DateTime<Utc>) -> bool {
        let fresh = crate::away::of_minutes(crate::away::PRESENCE_FRESH);
        st.attended_at.is_some_and(|at| now - at <= fresh)
    }

    /// Whether login `of` is read now by the loop: due by what was last
    /// heard of it ([`Standing::read_due`]) and not waiting after failed
    /// reads; a Claude login never while it may be at its limit, after a read
    /// that taught nothing ([`Self::untaught`]), while a session works on
    /// it or while it is turned away until a re-check, and, once read, only
    /// while Desk is in front of the person.
    pub(super) fn read_due(st: &State, of: ReadOf, now: DateTime<Utc>) -> bool {
        let waits = st
            .usage_tries
            .get(&of)
            .is_some_and(|t| t.failures > 0 && now < t.at + usage::read_backoff(t.failures));
        let standing = Self::standing_for(st, of);
        let due = standing.read_due(Self::answered(st, of), now);
        !waits
            && match of {
                ReadOf::Claude(side) => {
                    side.is_none_or(|id| !Self::refused_now(st, id, now))
                        && !Self::working_on(st, side)
                        && standing.at_limit(now).is_none()
                        && Self::untaught(st, side).is_empty()
                        && due
                            .is_some_and(|why| why == ReadDue::Never || Self::attended_now(st, now))
                }
                ReadOf::Codex => due.is_some(),
            }
    }

    /// The calls that checked or read login `side`, one for each credential of
    /// its plan, that may have been charged and taught nothing of it, with no
    /// reading or sign-in since: another may be charged too, so the timer
    /// makes none, and Desk's own check before a move waits.
    pub(super) fn untaught(st: &State, side: Option<Uuid>) -> Vec<(Raw, Untaught)> {
        let standing = Self::standing_for(st, ReadOf::Claude(side));
        let heard = standing.read_at.max(standing.signed_in_at);
        let side = Self::canonical(st, side);
        st.told_nothing
            .iter()
            .filter(|(raw, _)| Self::side_of_raw(st, raw) == Some(side))
            .filter(|(_, untaught)| heard.is_none_or(|heard| heard <= untaught.at))
            .map(|(raw, untaught)| (raw.clone(), *untaught))
            .collect()
    }

    /// Whether a Claude session is working on `side` now: its turns report
    /// the plan as they end.
    fn working_on(st: &State, side: Option<Uuid>) -> bool {
        st.records.values().any(|r| {
            r.engine == Engine::Claude
                && r.state == SessionState::Working
                && st.live.contains_key(&r.id)
                && Self::side_of_session(st, r.id) == Some(side)
        })
    }

    /// What Desk knows of login `of`'s plan.
    fn standing_for(st: &State, of: ReadOf) -> Standing {
        match of {
            ReadOf::Claude(side) => Self::standing_of(st, Self::canonical(st, side)),
            ReadOf::Codex => st.codex.clone(),
        }
    }

    /// When Desk's last read of login `of` answered, unless one failed since.
    fn answered(st: &State, of: ReadOf) -> Option<DateTime<Utc>> {
        st.usage_tries
            .get(&of)
            .filter(|t| t.failures == 0)
            .map(|t| t.at)
    }

    /// Whether login `of`'s plan was read in the last [`CHECKED_WITHIN`] at
    /// `now`: a reading of it, or a read that answered. A call that served
    /// says nothing of its windows.
    fn read_lately(st: &State, of: ReadOf, now: DateTime<Utc>) -> bool {
        Self::standing_for(st, of)
            .read_at
            .max(Self::answered(st, of))
            .is_some_and(|read| now - read < CHECKED_WITHIN)
    }

    /// Reads each of `logins`, [`READS_AT_ONCE`] at a time, in order.
    async fn read_all(&self, logins: Vec<(ReadOf, String)>) -> Vec<UsageCheck> {
        futures::stream::iter(logins)
            .map(|(of, name)| async move { self.read_one(of, &name, Probing::Usage).await })
            .buffered(READS_AT_ONCE)
            .collect()
            .await
    }

    /// Reads login `of`, called `name`, and keeps when, and whether it
    /// failed: a failure waits longer each time, an answer ends the wait.
    /// A Claude login that may be at its limit isn't read: it is said as
    /// last heard, and that it wasn't checked; unless `by` is the person's
    /// yes to it ([`Probing::Anyway`]).
    async fn read_one(&self, of: ReadOf, name: &str, by: Probing) -> UsageCheck {
        if by != Probing::Anyway {
            if let Some(unasked) = self.unasked(of, name) {
                return unasked;
            }
        }
        let check = match of {
            ReadOf::Claude(side) => self.read_claude_check(side, name, by).await,
            ReadOf::Codex => self.read_codex_check().await,
        };
        let mut st = self.0.state.lock();
        let failures = match check.state {
            CheckState::Unread => st.usage_tries.get(&of).map_or(0, |t| t.failures) + 1,
            CheckState::Room | CheckState::Full | CheckState::Refused => 0,
        };
        st.usage_tries.insert(
            of,
            Tried {
                at: Utc::now(),
                failures,
            },
        );
        if failures > 0 {
            tracing::info!(login = %name, failures, said = %check.said, "a login's plan couldn't be read");
        }
        check
    }

    /// How Claude login `of`, called `name`, stands as last heard, when it
    /// may be at its limit and so isn't read.
    fn unasked(&self, of: ReadOf, name: &str) -> Option<UsageCheck> {
        let (now, tz) = (Utc::now(), self.timezone());
        let st = self.0.state.lock();
        let standing = match of {
            ReadOf::Claude(_) => Self::standing_for(&st, of),
            ReadOf::Codex => return None,
        };
        standing.at_limit(now)?;
        let mut check = Self::as_stands(&st, of, name, now, tz);
        check.said.push_str(&format!(
            ". Desk didn't check it now, because at its limit a check could be charged as extra \
             usage. {}",
            last_heard(&standing, tz)
        ));
        Some(check)
    }

    async fn read_claude_check(&self, side: Option<Uuid>, name: &str, by: Probing) -> UsageCheck {
        let tz = self.timezone();
        match self.read_claude(side, by).await {
            Ok(Read {
                name,
                said: Probe::Failed(why),
                ..
            }) => unread(
                PlanKind::Claude,
                &name,
                format!("Desk couldn't read {name}'s plan just now: {why}"),
            ),
            Ok(Read {
                name,
                said,
                windows,
            }) => {
                let st = self.0.state.lock();
                let standing = Self::standing_of(&st, Self::canonical(&st, side));
                let refused = match &said {
                    Probe::Refused(why) => Some(*why),
                    _ => None,
                };
                let windows = match windows.is_empty() && said == Probe::Full {
                    true => standing.windows.clone(),
                    false => windows,
                };
                let check = standing_check(
                    PlanKind::Claude,
                    &name,
                    &standing,
                    refused,
                    windows,
                    Utc::now(),
                    tz,
                );
                asking_anyway(check, side)
            }
            Err(DeskError::Conflict(_)) => {
                let gone = side.is_some_and(|id| {
                    self.0.state.lock().sign_in_problems.get(&id)
                        == Some(&accounts::SignInProblem::Gone)
                });
                unread(
                    PlanKind::Claude,
                    name,
                    match gone {
                        true => signed_out_said(name),
                        false => format!("Desk couldn't read {name}'s sign-in just now"),
                    },
                )
            }
            Err(e) => unread(
                PlanKind::Claude,
                name,
                format!("Desk couldn't read {name}'s plan: {e}"),
            ),
        }
    }

    /// How login `of`, called `name`, stands as last heard.
    fn as_stands(
        st: &State,
        of: ReadOf,
        name: &str,
        now: DateTime<Utc>,
        tz: chrono_tz::Tz,
    ) -> UsageCheck {
        match of {
            ReadOf::Claude(side) => {
                let standing = Self::standing_of(st, Self::canonical(st, side));
                let refused = side
                    .filter(|id| Self::refused_now(st, *id, now))
                    .and_then(|id| st.refused.get(&id))
                    .map(|r| r.reason.as_str());
                let windows = standing.windows.clone();
                let check =
                    standing_check(PlanKind::Claude, name, &standing, refused, windows, now, tz);
                asking_anyway(check, side)
            }
            ReadOf::Codex => standing_check(
                PlanKind::Chatgpt,
                name,
                &st.codex,
                None,
                st.codex.windows.clone(),
                now,
                tz,
            ),
        }
    }

    /// Reads this computer's Codex plan with a one-off app-server, and
    /// keeps it as a Codex session's report is.
    async fn read_codex_check(&self) -> UsageCheck {
        let (Some(plans), Ok(program)) = (&self.0.plans, self.program_of(Engine::Codex)) else {
            return unread(
                PlanKind::Chatgpt,
                OWN_CODEX,
                "Codex isn't installed on this computer".into(),
            );
        };
        let program = program.to_path_buf();
        let env = self.with_added(&self.0.state.lock().session_env.clone());
        let cwd = self.0.opts.run_dir.join("probe");
        if std::fs::create_dir_all(&cwd).is_err() {
            return unread(
                PlanKind::Chatgpt,
                OWN_CODEX,
                "Desk couldn't make a folder to read Codex's plan in".into(),
            );
        }
        match crate::codex::read_limits(&program, &env, &cwd).await {
            Ok(snapshot) => {
                let now = Utc::now();
                let windows = plans.windows(LocalPlan::Codex, &snapshot);
                plans.local_at(
                    LocalPlan::Codex,
                    snapshot.clone(),
                    crate::codex::account_of(&snapshot),
                    now,
                );
                let standing = Standing {
                    windows: windows.clone(),
                    read_at: Some(now),
                    ..Default::default()
                };
                self.0.state.lock().codex = standing.clone();
                standing_check(
                    PlanKind::Chatgpt,
                    OWN_CODEX,
                    &standing,
                    None,
                    windows,
                    now,
                    self.timezone(),
                )
            }
            Err(why) => unread(
                PlanKind::Chatgpt,
                OWN_CODEX,
                format!("Desk couldn't read {OWN_CODEX}'s plan just now: {why}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(used: f64, minutes: u32, resets: Option<DateTime<Utc>>) -> LimitWindow {
        LimitWindow {
            used_percent: used,
            resets_at: resets,
            minutes,
        }
    }

    #[test]
    fn codex_is_read_on_a_steady_cadence_sooner_when_nearly_full_and_after_an_answer_waits() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let mut st = State::default();
        assert!(Desk::read_due(&st, ReadOf::Codex, now), "never read");
        st.codex = Standing {
            windows: vec![window(90.0, 300, Some(now + mins(120)))],
            read_at: Some(now),
            ..Default::default()
        };
        assert!(!Desk::read_due(&st, ReadOf::Codex, now + mins(5)));
        assert!(Desk::read_due(&st, ReadOf::Codex, now + mins(15)));
        st.usage_tries.insert(
            ReadOf::Codex,
            Tried {
                at: now + mins(10),
                failures: 0,
            },
        );
        assert!(
            !Desk::read_due(&st, ReadOf::Codex, now + mins(15)),
            "a read answered since"
        );
        st.codex.windows = vec![window(30.0, 300, Some(now + mins(120)))];
        assert!(
            !Desk::read_due(&st, ReadOf::Codex, now + mins(30)),
            "room: not yet half an hour since the answer"
        );
        assert!(
            Desk::read_due(&st, ReadOf::Codex, now + mins(40)),
            "room: half an hour since the answer"
        );
        st.usage_tries.insert(
            ReadOf::Codex,
            Tried {
                at: now + mins(40),
                failures: 2,
            },
        );
        assert!(
            !Desk::read_due(&st, ReadOf::Codex, now + mins(60)),
            "a failed read waits out its backoff"
        );
        assert!(Desk::read_due(&st, ReadOf::Codex, now + mins(70)));
    }

    #[test]
    fn a_claude_login_whose_probe_would_serve_is_read_only_while_desk_is_in_front_of_the_person() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let id = Uuid::new_v4();
        let of = ReadOf::Claude(Some(id));
        let mut st = State::default();
        assert!(
            Desk::read_due(&st, of, now),
            "never read: read whoever is there"
        );
        let read_as = |windows, read_at| Standing {
            windows,
            read_at: Some(read_at),
            ..Default::default()
        };
        st.standing.insert(
            Some(id),
            read_as(
                vec![window(40.0, 300, Some(now + mins(120)))],
                now - mins(40),
            ),
        );
        assert!(!Desk::read_due(&st, of, now), "room: nobody at Desk");
        st.attended_at = Some(now - mins(1));
        assert!(
            Desk::read_due(&st, of, now),
            "room: Desk in front of the person"
        );
        st.attended_at = Some(now - mins(4));
        assert!(
            !Desk::read_due(&st, of, now),
            "the app stopped saying so a while ago"
        );
        st.attended_at = None;
        st.standing.insert(
            Some(id),
            read_as(
                vec![
                    window(30.0, 300, Some(now + mins(120))),
                    window(90.0, 10_080, Some(now + mins(3_000))),
                ],
                now - mins(20),
            ),
        );
        assert!(
            !Desk::read_due(&st, of, now),
            "nearly full with room: its probe would serve, nobody at Desk"
        );
        st.standing.insert(
            Some(id),
            read_as(
                vec![window(100.0, 300, Some(now - mins(2)))],
                now - mins(10),
            ),
        );
        assert!(
            !Desk::read_due(&st, of, now),
            "its reset passed: its probe would serve, nobody at Desk"
        );
        st.attended_at = Some(now);
        assert!(
            Desk::read_due(&st, of, now),
            "its reset passed: Desk in front of the person"
        );
        st.attended_at = None;
        st.standing.insert(
            Some(id),
            read_as(
                vec![window(100.0, 300, Some(now + mins(60)))],
                now - mins(20),
            ),
        );
        assert!(!Desk::read_due(&st, of, now), "full: nobody at Desk");
        st.attended_at = Some(now);
        assert!(
            !Desk::read_due(&st, of, now),
            "full: its probe could be charged, whoever is there"
        );
        st.standing.get_mut(&Some(id)).unwrap().ok_at = Some(now - mins(16));
        assert!(
            !Desk::read_due(&st, of, now),
            "full, a call served since: extra usage may have paid for it"
        );
        st.standing.insert(
            Some(id),
            Standing {
                hit_at: Some(now - mins(30)),
                hit_until: Some(now + mins(60)),
                ..read_as(Vec::new(), now - mins(20))
            },
        );
        assert!(
            !Desk::read_due(&st, of, now),
            "stopped on its limit: its probe could be charged, whoever is there"
        );
        st.attended_at = None;
        st.codex = read_as(
            vec![window(40.0, 300, Some(now + mins(120)))],
            now - mins(40),
        );
        assert!(
            Desk::read_due(&st, ReadOf::Codex, now),
            "Codex costs nothing to read: on its cadence whoever is there"
        );
    }

    #[test]
    fn check_now_reports_a_login_as_it_stands_only_when_its_plan_was_read_lately() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let mut st = State {
            codex: Standing {
                windows: vec![window(40.0, 300, Some(now + mins(120)))],
                read_at: Some(now - mins(10)),
                ok_at: Some(now),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            !Desk::read_lately(&st, ReadOf::Codex, now),
            "a call that served says nothing of its windows"
        );
        st.usage_tries.insert(
            ReadOf::Codex,
            Tried {
                at: now - chrono::Duration::seconds(30),
                failures: 0,
            },
        );
        assert!(
            Desk::read_lately(&st, ReadOf::Codex, now),
            "a read answered"
        );
        st.usage_tries.insert(
            ReadOf::Codex,
            Tried {
                at: now,
                failures: 1,
            },
        );
        assert!(!Desk::read_lately(&st, ReadOf::Codex, now), "a read failed");
        st.codex.read_at = Some(now);
        assert!(Desk::read_lately(&st, ReadOf::Codex, now), "a reading");
    }

    #[test]
    fn a_window_past_its_reset_is_said_as_begun_again() {
        let now = Utc::now();
        let mins = chrono::Duration::minutes;
        let tz = chrono_tz::Europe::London;
        let reset = Standing {
            windows: vec![
                window(100.0, 300, Some(now - mins(5))),
                window(40.0, 10_080, Some(now + mins(600))),
            ],
            read_at: Some(now - mins(60)),
            ..Default::default()
        };
        let c = standing_check(
            PlanKind::Claude,
            "work",
            &reset,
            None,
            reset.windows.clone(),
            now,
            tz,
        );
        assert_eq!(
            (c.state, c.said.as_str()),
            (CheckState::Room, "Work has room: 5-hour 0%, weekly 40%")
        );
        assert_eq!(
            c.windows,
            [
                window(0.0, 300, Some(now - mins(5))),
                window(40.0, 10_080, Some(now + mins(600)))
            ]
        );
    }

    #[test]
    fn a_login_is_said_as_it_stands_in_plain_words() {
        let now = Utc::now();
        let tz = chrono_tz::Europe::London;
        let room = Standing {
            windows: vec![window(12.4, 300, None), window(40.0, 10_080, None)],
            read_at: Some(now),
            ..Default::default()
        };
        let c = standing_check(
            PlanKind::Claude,
            "work",
            &room,
            None,
            room.windows.clone(),
            now,
            tz,
        );
        assert_eq!(
            (c.state, c.said.as_str()),
            (CheckState::Room, "Work has room: 5-hour 12%, weekly 40%")
        );
        let c = standing_check(
            PlanKind::Claude,
            accounts::OWN_SIGN_IN,
            &Standing::default(),
            None,
            Vec::new(),
            now,
            tz,
        );
        assert_eq!(c.said, "This computer's sign-in has room");
        let resets = now + chrono::Duration::hours(2);
        let held = Standing {
            model_holds: vec![workforce_common::model_limit::ModelHold {
                model: "fable".into(),
                window: None,
                until: resets,
                said: false,
                at: now,
                over_at: None,
            }],
            ..room.clone()
        };
        let windows = room.windows.clone();
        let c = standing_check(PlanKind::Claude, "Work", &held, None, windows, now, tz);
        assert_eq!(
            (c.state, c.said.as_str()),
            (
                CheckState::Room,
                "Work has room: 5-hour 12%, weekly 40%. It is held for Fable"
            )
        );
        let full = Standing {
            windows: vec![window(100.0, 300, Some(resets))],
            read_at: Some(now),
            ..Default::default()
        };
        let c = standing_check(
            PlanKind::Claude,
            "Work",
            &full,
            None,
            full.windows.clone(),
            now,
            tz,
        );
        assert_eq!(c.state, CheckState::Full);
        assert_eq!(c.until, Some(resets));
        assert!(
            c.said.starts_with("Work is at its 5-hour limit until "),
            "{}",
            c.said
        );
        let c = standing_check(
            PlanKind::Claude,
            "Work",
            &full,
            Some("the account is on hold"),
            Vec::new(),
            now,
            tz,
        );
        assert_eq!(
            (c.state, c.said.as_str()),
            (
                CheckState::Refused,
                "Work was turned away: the account is on hold"
            )
        );
        let c = unread(PlanKind::Chatgpt, OWN_CODEX, "no answer".into());
        assert_eq!((c.state, c.windows.len()), (CheckState::Unread, 0));
    }
}
