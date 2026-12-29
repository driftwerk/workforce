//! Desk reads its logins' plans itself (DW-976): an idle login unread for
//! half an hour, one full or nearly full and unheard of for a quarter of
//! an hour, or one whose reset has passed, is read with the probe a move
//! makes ([`Desk::read_claude`]), which keeps its windows as any reading is
//! and lifts a stop or refusal from before when it serves. A full login's
//! probe is refused, so costs nothing; one with room is a one-word call.
//! This computer's Codex is read through its own `account/rateLimits/read`.
//! Reads that fail wait longer each time; Check now reads every login at
//! once. A window past its reset is said as begun again.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use workforce_common::usage::{self, PlanKind};

use super::failover::{when, Probing, Read};
use super::{Desk, DeskError, State};
use crate::engine::Engine;
use crate::engine_accounts::{self as accounts, Probe, Standing};
use crate::model::SessionState;
use crate::usage::{CheckState, LimitWindow, LocalPlan, UsageCheck};

/// How recently a login must have been heard of for Check now to report it
/// as it stands instead of reading it again.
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

/// "Work", with its first letter as a sentence begins.
fn opening(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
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
    let windows: Vec<LimitWindow> = windows.iter().map(|w| w.as_of(now)).collect();
    let (state, said, until) = match (refused, standing.full_by(now)) {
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
            match accounts::windows_said(&windows) {
                said if said.is_empty() => format!("{named} has room"),
                said => format!("{named} has room: {said}"),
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

    /// Account `id` was just signed in: its plan is read at once, whatever
    /// reads of its sign-in before did.
    pub(super) fn read_usage_soon(&self, id: Uuid) {
        self.0
            .state
            .lock()
            .usage_tries
            .remove(&ReadOf::Claude(Some(id)));
        self.0.usage_kick.notify_one();
    }

    /// Reads every login's plan now (of `kind` alone when given), as the
    /// person asked: one heard of in the last minute is said as it stands,
    /// the rest read at once, those waiting after failed reads or turned
    /// away too. An account whose sign-in can't be used is said so.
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
                .partition(|(of, _)| {
                    Self::heard_of(&st, *of).is_some_and(|heard| now - heard < CHECKED_WITHIN)
                });
            let fresh: Vec<UsageCheck> = fresh
                .into_iter()
                .map(|(of, name)| Self::as_stands(&st, of, &name, now, tz))
                .collect();
            (fresh, signed_out, stale)
        };
        let read = self.read_all(stale).await;
        fresh.into_iter().chain(read).chain(signed_out).collect()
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

    /// Whether login `of` is read now by the loop: due by what was last
    /// heard of it ([`Standing::read_due`]), no session working on it, not
    /// turned away until a re-check yet, and not waiting after failed reads.
    pub(super) fn read_due(st: &State, of: ReadOf, now: DateTime<Utc>) -> bool {
        let tried = st.usage_tries.get(&of);
        let waits =
            tried.is_some_and(|t| t.failures > 0 && now < t.at + usage::read_backoff(t.failures));
        let answered = tried.filter(|t| t.failures == 0).map(|t| t.at);
        !waits
            && match of {
                ReadOf::Claude(side) => {
                    side.is_none_or(|id| !Self::refused_now(st, id, now))
                        && !Self::working_on(st, side)
                        && Self::standing_of(st, Self::canonical(st, side)).read_due(answered, now)
                }
                ReadOf::Codex => st.codex.read_due(answered, now),
            }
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

    /// When anything was last heard of login `of`.
    fn heard_of(st: &State, of: ReadOf) -> Option<DateTime<Utc>> {
        match of {
            ReadOf::Claude(side) => Self::standing_of(st, Self::canonical(st, side)).heard_at(),
            ReadOf::Codex => st.codex.heard_at(),
        }
    }

    /// Reads each of `logins` at once.
    async fn read_all(&self, logins: Vec<(ReadOf, String)>) -> Vec<UsageCheck> {
        futures::future::join_all(
            logins
                .into_iter()
                .map(|(of, name)| async move { self.read_one(of, &name).await }),
        )
        .await
    }

    /// Reads login `of`, called `name`, and keeps when, and whether it
    /// failed: a failure waits longer each time, an answer ends the wait.
    async fn read_one(&self, of: ReadOf, name: &str) -> UsageCheck {
        let check = match of {
            ReadOf::Claude(side) => self.read_claude_check(side, name).await,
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

    async fn read_claude_check(&self, side: Option<Uuid>, name: &str) -> UsageCheck {
        let tz = self.timezone();
        match self.read_claude(side, Probing::Usage).await {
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
                standing_check(
                    PlanKind::Claude,
                    &name,
                    &standing,
                    refused,
                    windows,
                    Utc::now(),
                    tz,
                )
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
                standing_check(PlanKind::Claude, name, &standing, refused, windows, now, tz)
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
