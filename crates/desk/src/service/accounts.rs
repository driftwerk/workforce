//! The person's engine accounts: adding one (a pasted token, or signing in
//! through `claude setup-token` with its screen read here and never shown),
//! the default, removing one, and moving a session to another.
//!
//! A token is read from the store only to start a session's CLI, and goes
//! only into that CLI's environment ([`Desk::account_env`]).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use uuid::Uuid;
use workforce_common::model_limit::{self, ExtraUsage, ModelHold, ModelRoom};

use super::failover::{opening, Bar, Probing};
use super::identities::On;
use super::{Desk, DeskError, MayCost, Yes, SIGN_IN_WAIT};
use crate::crew::{By, Event, Kind, Party, PartyKind};
use crate::engine::{self, Engine};
use crate::engine_accounts::{
    self as accounts, Account, AccountPatch, AccountRef, AccountToken, AccountView, AccountsVia,
    NewAccount, SignInAgain, SignInState, SignInView, SwitchWhen,
};
use crate::model::{DeskEvent, SessionRecord, SessionState, SessionView, View};
use crate::plan::HeldStart;
use crate::pty::{Pty, Spawn};
use crate::runs_on::RunsOn;

/// How long signing in through the engine's command may take.
const SIGN_IN_FOR: Duration = Duration::from_secs(10 * 60);
/// How often its screen is read.
const SIGN_IN_EVERY: Duration = Duration::from_millis(250);
/// Wide enough that neither the page's address nor a token is ever wrapped.
const SIGN_IN_COLS: u16 = 1000;

/// The id a Desk account's plan readings are known by.
pub(super) fn plan_id(account: Uuid) -> String {
    format!("desk-account:{account}")
}

/// What adding an account did.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Added {
    /// A pasted token was checked and kept.
    Account { account: Box<AccountView> },
    /// Signing in through the engine's own command began.
    SignIn {
        #[serde(rename = "signIn")]
        sign_in: SignInView,
    },
}

/// An account's sign-in as handed to Desk to copy to another computer
/// ([`Desk::hand_over_account`]): its token is written only into the
/// answer's body, and its `Debug` says nothing of it.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandOver {
    pub engine: Engine,
    pub name: String,
    pub is_default: bool,
    #[serde(serialize_with = "exposed")]
    pub token: AccountToken,
}

impl std::fmt::Debug for HandOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandOver")
            .field("engine", &self.engine)
            .field("name", &self.name)
            .field("is_default", &self.is_default)
            .finish_non_exhaustive()
    }
}

fn exposed<S: serde::Serializer>(t: &AccountToken, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(t.expose())
}

/// A sign-in running: the engine's command, read until it gives a token.
pub(super) struct SignInRun {
    view: SignInView,
    make_default: bool,
    /// Signing an account in again (its sign-in gone from the store): the
    /// token goes to it, keeping it as it is, rather than to a new one.
    again: Option<Uuid>,
    pty: Arc<Pty>,
    /// For a sign-in made from another computer: where the page that comes
    /// back by itself is caught.
    relay: Option<Arc<Relay>>,
}

/// What `claude setup-token` would open in a browser on this computer,
/// caught for a sign-in made from another one: `BROWSER` names a script of
/// Desk's that writes the page down, in a folder only this user can open,
/// and says it couldn't open it, so the CLI also shows its page with a
/// code (what the person falls back on when the page can't come back).
/// The folder goes with the sign-in.
pub(super) struct Relay {
    dir: std::path::PathBuf,
}

impl Relay {
    pub(super) fn new(run_dir: &std::path::Path) -> eyre::Result<Self> {
        use eyre::WrapErr;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        crate::token_pipe::private_run_dir(run_dir)?;
        let dir = run_dir.join(format!("s-{}", Uuid::new_v4().simple()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .wrap_err_with(|| format!("making {}", dir.display()))?;
        let relay = Self { dir };
        let page = shell_quoted(&relay.page().display().to_string());
        let script = format!(
            "#!/bin/sh\n\
             # Desk: the sign-in page, for Desk to open on the person's own computer.\n\
             umask 077\n\
             printf '%s\\n' \"$1\" > {page}.new && mv -f {page}.new {page}\n\
             exit 1\n"
        );
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(relay.browser())
            .wrap_err("making the sign-in's browser")?;
        f.write_all(script.as_bytes())?;
        Ok(relay)
    }

    /// What `BROWSER` names.
    pub(super) fn browser(&self) -> std::path::PathBuf {
        self.dir.join("open")
    }

    fn page(&self) -> std::path::PathBuf {
        self.dir.join("page")
    }

    /// The page, once the CLI has made it, and only one that comes back to
    /// a localhost callback on Claude's own hosts.
    fn direct(&self) -> Option<accounts::Direct> {
        let said = std::fs::read_to_string(self.page()).ok()?;
        accounts::direct_sign_in(&said)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `word` as one word to `sh`, in single quotes.
fn shell_quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

impl Desk {
    fn keys(&self) -> Result<&Arc<dyn accounts::Keys>, DeskError> {
        self.0.opts.account_keys.as_ref().ok_or_else(|| {
            DeskError::Conflict(
                "this Desk keeps no accounts yet: update Desk to add accounts".into(),
            )
        })
    }

    /// Which accounts' sign-ins are in the store, looked for once the hub
    /// is up: only whether each item is there, never its secret, and never
    /// holding up the hub's start.
    pub(super) async fn look_for_sign_ins(self) {
        let Some(keys) = self.0.opts.account_keys.clone() else {
            return;
        };
        let ids: Vec<Uuid> = self.0.state.lock().accounts.iter().map(|a| a.id).collect();
        let found = tokio::task::spawn_blocking(move || {
            ids.into_iter()
                .filter(|id| match keys.has(*id) {
                    Ok(there) => there,
                    Err(e) => {
                        tracing::warn!(account = %id, error = %format!("{e:#}"), "couldn't look for an engine account's sign-in");
                        false
                    }
                })
                .collect::<HashSet<Uuid>>()
        })
        .await
        .unwrap_or_default();
        self.0.state.lock().signed_in_accounts.extend(found);
        self.announce_accounts();
    }

    /// Every account, as Settings shows them.
    pub fn accounts(&self) -> Vec<AccountView> {
        let st = self.0.state.lock();
        let effective = Self::effective_standing(&st);
        let keys = self.0.opts.account_keys.as_ref();
        st.accounts
            .iter()
            .map(|a| AccountView {
                id: a.id,
                engine: a.engine,
                name: a.name.clone(),
                is_default: a.is_default,
                plan_key: self.0.plans.as_ref().and_then(|p| {
                    let ids = Self::plan_ids(&st, &super::identities::Raw::Account(a.id))
                        .unwrap_or_default();
                    p.account_key(crate::usage::LocalPlan::Claude, &ids)
                }),
                // As it reads now: with what the CLI sign-in reported while it
                // was this account.
                standing: effective.get(&Some(a.id)).cloned(),
                identity: st.links.get(&a.id).map(|l| {
                    let profile = st.profiles.get(&l.identity.key);
                    accounts::IdentityView {
                        key: l.identity.key.clone(),
                        email: l.identity.email.clone(),
                        linked_by: l.by,
                        this_computer: st
                            .own_identity
                            .as_ref()
                            .is_some_and(|o| o.key == l.identity.key),
                        org_name: profile.and_then(|p| p.org_name.clone()),
                        plan: profile.and_then(|p| p.plan.clone()),
                    }
                }),
                refused: st.refused.get(&a.id).map(|r| accounts::RefusedView {
                    reason: r.reason.clone(),
                    recheck_at: r.recheck_at,
                }),
                // As last seen: the store is never read under this lock.
                signed_in: keys.is_some() && st.signed_in_accounts.contains(&a.id),
                // On it now, by the credential each runs on: one signed in
                // again inside counts on the account its sign-in is.
                sessions: st
                    .records
                    .values()
                    .filter(|r| {
                        st.live.contains_key(&r.id)
                            && Self::side_of_session(&st, r.id) == Some(Some(a.id))
                    })
                    .map(|r| r.id)
                    .collect(),
                created_at: a.created_at,
            })
            .collect()
    }

    /// The key this computer's CLI sign-in's plan card has on the Floor, when
    /// its identity is known: the card that is named by its email while it
    /// is none of the accounts.
    pub fn own_plan_key(&self) -> Option<String> {
        let ids = Self::own_plan_ids(&self.0.state.lock())?;
        self.0
            .plans
            .as_ref()?
            .account_key(crate::usage::LocalPlan::Claude, &ids)
    }

    /// The keys this computer's Claude plan readings are kept under now:
    /// each account's and the CLI sign-in's. A reading kept under another
    /// (an account removed, a sign-in gone, an identity learnt since) is
    /// nobody's card.
    ///
    /// `None` until this computer's sign-in has been read: until then which
    /// keys are current can't be told, and nothing is anyone's but none.
    pub fn current_plan_keys(&self) -> Option<Vec<String>> {
        let plans = self.0.plans.as_ref()?;
        let st = self.0.state.lock();
        if !st.own_read {
            return None;
        }
        st.accounts
            .iter()
            .filter(|a| a.engine == Engine::Claude)
            .filter_map(|a| Self::plan_ids(&st, &super::identities::Raw::Account(a.id)))
            .chain(Self::own_plan_ids(&st))
            .filter_map(|ids| plans.account_key(crate::usage::LocalPlan::Claude, &ids))
            .collect::<Vec<_>>()
            .into()
    }

    /// The store the accounts' sign-ins are kept in, as the person calls it;
    /// none when this Desk keeps no accounts.
    pub fn accounts_store(&self) -> Option<&'static str> {
        self.0.opts.account_keys.as_ref().map(|k| k.name())
    }

    /// What is wrong with accounts' sign-ins, for the Floor and Settings.
    pub fn sign_in_problems(&self) -> Vec<accounts::ProblemView> {
        let st = self.0.state.lock();
        let mut problems: Vec<accounts::ProblemView> = st
            .sign_in_problems
            .iter()
            .filter_map(|(id, problem)| {
                let name = st
                    .accounts
                    .iter()
                    .find(|a| a.id == *id)
                    .map(|a| a.name.clone())
                    .or_else(|| st.removed_names.get(id).cloned())?;
                Some(accounts::ProblemView {
                    account: *id,
                    name,
                    problem: *problem,
                })
            })
            .collect();
        problems.sort_by(|a, b| a.name.cmp(&b.name));
        problems
    }

    /// Forgets a sign-in problem the person has dealt with.
    pub fn dismiss_sign_in_problem(&self, account: Uuid) {
        let removed = {
            let mut st = self.0.state.lock();
            let removed = st.sign_in_problems.remove(&account).is_some();
            if !st.accounts.iter().any(|a| a.id == account)
                && !st.records.values().any(|r| r.account == Some(account))
            {
                st.removed_names.remove(&account);
            }
            removed
        };
        if removed {
            self.announce_accounts();
        }
    }

    /// The sign-ins under way, for a window that opens while one is.
    pub fn account_sign_ins(&self) -> Vec<SignInView> {
        let st = self.0.state.lock();
        st.sign_in_runs.values().map(|r| r.view.clone()).collect()
    }

    pub(super) fn announce_accounts(&self) {
        if self.0.opts.account_keys.is_none() {
            return;
        }
        self.announce(DeskEvent::Accounts {
            accounts: self.accounts(),
            needs: self.account_needs(),
            auto_switch: self.auto_switch(),
            problems: self.sign_in_problems(),
            own_plan_key: self.own_plan_key(),
        });
    }

    /// An account by id, of an engine that has them.
    pub(super) fn account(&self, id: Uuid) -> Result<Account, DeskError> {
        self.0
            .state
            .lock()
            .accounts
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .ok_or_else(|| DeskError::Invalid("there is no such account".into()))
    }

    /// Account `id`'s sign-in, handed to Desk to copy to another computer
    /// of the person's (one of their machines, over Desk's SSH connection
    /// to it), as `claude setup-token` says its token may be: set wherever
    /// the person wants to sign in. It is never refreshed, so a copy never
    /// goes stale, nor makes this one stale. Only the admin route gives it,
    /// and only Desk's native side asks it (never its page); it is never
    /// logged, announced or kept anywhere else here.
    pub async fn hand_over_account(&self, id: Uuid) -> Result<HandOver, DeskError> {
        let a = self.account(id)?;
        let keys = Arc::clone(self.keys()?);
        let token = tokio::task::spawn_blocking(move || keys.get(id))
            .await
            .map_err(|e| DeskError::Internal(e.into()))?
            .map_err(DeskError::Internal)?
            .ok_or_else(|| {
                DeskError::Conflict(format!(
                    "{}'s sign-in is no longer in {}: sign it in again",
                    a.name,
                    self.accounts_store().unwrap_or("the store")
                ))
            })?;
        tracing::warn!(account = %id, engine = a.engine.as_str(), "an engine account's sign-in was handed to Desk to copy to another computer");
        Ok(HandOver {
            engine: a.engine,
            name: a.name,
            is_default: a.is_default,
            token,
        })
    }

    /// The account `wanted` names for a new session of `engine`: absent,
    /// its default; `null`, the CLI's own sign-in (which, on a computer
    /// where the CLI has none, is an account at launch:
    /// [`Desk::instead_of_own`]).
    pub(super) fn account_for(
        &self,
        engine: Engine,
        wanted: Option<Option<Uuid>>,
        runs: RunsOn,
    ) -> Result<Option<Uuid>, DeskError> {
        let has_accounts = engine::caps(engine, View::Terminal).accounts == AccountsVia::Token;
        match wanted {
            None if !has_accounts || self.0.opts.account_keys.is_none() => Ok(None),
            None => Self::with_room(&self.0.state.lock(), engine, runs),
            Some(None) => Ok(None),
            Some(Some(_)) if !has_accounts => Err(DeskError::Invalid(format!(
                "{} sessions run on its own sign-in here",
                engine.title()
            ))),
            Some(Some(id)) => {
                self.keys()?;
                let a = self.account(id)?;
                if a.engine != engine {
                    return Err(DeskError::Invalid(format!(
                        "{} is a {} account",
                        a.name,
                        a.engine.title()
                    )));
                }
                Ok(Some(id))
            }
        }
    }

    /// When `side` is known to be full now, and until when.
    pub(super) fn full_now(
        st: &super::State,
        side: Option<Uuid>,
    ) -> Option<Option<chrono::DateTime<Utc>>> {
        Self::standing_of(st, Self::canonical(st, side)).full(Utc::now())
    }

    /// The hold that keeps what runs on `runs` off `side` now
    /// ([`accounts::Standing::model_bar`]).
    pub(super) fn model_barred(
        st: &super::State,
        side: Option<Uuid>,
        runs: RunsOn,
    ) -> Option<ModelHold> {
        Self::held_on_login(st, side, runs).map(|(_, hold)| hold)
    }

    /// [`Self::model_barred`], with what it holds: `side`, or any login while
    /// it isn't known which one the CLI's own sign-in is.
    pub(super) fn held_on_login(
        st: &super::State,
        side: Option<Uuid>,
        runs: RunsOn,
    ) -> Option<(On, ModelHold)> {
        Self::model_hold_on(st, Self::on_login(st, side), Utc::now(), |h| {
            !runs.on_another(&h.model)
        })
    }

    /// Whether a new session on `runs` naming no account may start on
    /// `side`: not known to be full, nor held for a model it may run on.
    fn starts_on(st: &super::State, side: Option<Uuid>, runs: RunsOn) -> bool {
        Self::full_now(st, side).is_none() && Self::model_barred(st, side, runs).is_none()
    }

    /// Whether the provider turned `account` away and it isn't due to be
    /// tried again yet: no move or start goes onto it.
    pub(super) fn refused_now(
        st: &super::State,
        account: Uuid,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        st.refused.get(&account).is_some_and(|r| r.recheck_at > now)
    }

    /// How far into its fullest plan window each side was as last read.
    pub(super) fn plans_used(
        standing: &std::collections::HashMap<Option<Uuid>, accounts::Standing>,
        now: chrono::DateTime<Utc>,
    ) -> std::collections::HashMap<Option<Uuid>, f64> {
        standing
            .iter()
            .filter_map(|(side, s)| Some((*side, s.plan_used(now)?)))
            .collect()
    }

    /// What a new session of `engine` naming no account starts on: the
    /// default (else the CLI's own sign-in), unless it is known to be full or
    /// is held for a model it may run on (`runs`), then the next account with
    /// room, in the order a switch takes them. None left: said plainly, and
    /// nothing starts.
    fn with_room(
        st: &super::State,
        engine: Engine,
        runs: RunsOn,
    ) -> Result<Option<Uuid>, DeskError> {
        let (first, sides) = Self::start_sides(st, engine);
        let now = Utc::now();
        let room: Vec<Option<Uuid>> = sides
            .iter()
            .filter(|s| Self::starts_on(st, **s, runs))
            .filter(|s| s.is_none_or(|id| !Self::refused_now(st, id, now)))
            .copied()
            .collect();
        if let Some(side) = room.first() {
            if *side != first {
                tracing::info!(
                    engine = engine.as_str(),
                    "a new session starts on the next account: the first is at its limit, or held for one model"
                );
            }
            return Ok(*side);
        }
        Err(Self::all_full(st, engine, &sides, runs))
    }

    /// The side a new session of `engine` naming no account starts on first,
    /// and all it may start on, that one leading.
    fn start_sides(st: &super::State, engine: Engine) -> (Option<Uuid>, Vec<Option<Uuid>>) {
        let mut ordered: Vec<&Account> =
            st.accounts.iter().filter(|a| a.engine == engine).collect();
        ordered.sort_by_key(|a| !a.is_default);
        let first: Option<Uuid> = accounts::default_of(&st.accounts, engine);
        let mut sides: Vec<Option<Uuid>> = vec![first];
        sides.extend(ordered.iter().map(|a| Some(a.id)).filter(|id| *id != first));
        // The CLI's own sign-in, when it is another account than all of
        // these: a plan to start on too.
        if st.own_identity.is_some() && Self::own_account(st).is_none() && !sides.contains(&None) {
            sides.push(None);
        }
        (first, sides)
    }

    /// Whether what a handoff to `engine` naming `wanted` starts on is signed
    /// in, and when it isn't because none has room, that refusal: signing in
    /// again is no answer to it, and would end a hold. Logins all turned away
    /// by the provider do need a sign-in.
    pub(super) fn handoff_sign_in(
        &self,
        engine: Engine,
        wanted: Option<Option<Uuid>>,
        runs: RunsOn,
    ) -> (bool, Option<DeskError>) {
        match self.account_for(engine, wanted, runs) {
            Ok(Some(a)) => (
                self.accounts().iter().any(|v| v.id == a && v.signed_in),
                None,
            ),
            Ok(None) => (
                !matches!(self.sign_ins().of(engine), engine::SignIn::Out),
                None,
            ),
            Err(e) => {
                let st = self.0.state.lock();
                let no_room = wanted.is_none()
                    && Self::start_sides(&st, engine)
                        .1
                        .into_iter()
                        .any(|side| !Self::starts_on(&st, side, runs));
                (false, no_room.then_some(e))
            }
        }
    }

    /// "Every Claude account here is at its plan limit: Work (its 5-hour
    /// limit, resets 12 Nov 09:00 UTC), Personal (its weekly limit, resets
    /// …)". Names the window each is full on, or the one model it is held
    /// for, and never extra usage.
    fn all_full(
        st: &super::State,
        engine: Engine,
        sides: &[Option<Uuid>],
        runs: RunsOn,
    ) -> DeskError {
        let now = Utc::now();
        let mut held = false;
        let until: Vec<String> = sides
            .iter()
            .map(|s| {
                let name = accounts::Side::of(&st.accounts, *s).name;
                match Self::standing_of(st, Self::canonical(st, *s)).full_by(now) {
                    Some(f) => match f.until {
                        Some(at) => format!(
                            "{name} (its {}, resets {})",
                            f.window_name(),
                            at.format("%-d %b %H:%M UTC")
                        ),
                        None => format!("{name} (its {}, no reset time yet)", f.window_name()),
                    },
                    None => match Self::model_barred(st, *s, runs) {
                        Some(hold) => {
                            held = true;
                            format!("{name} ({})", Self::held_words(&hold))
                        }
                        None => format!("{name} (no reset time yet)"),
                    },
                }
            })
            .collect();
        DeskError::Conflict(format!(
            "every {} account here is at its plan limit{}: {}{}",
            engine.title(),
            if held { " or held for one model" } else { "" },
            until.join(", "),
            if held {
                ". The person can choose one held for a model they don't need"
            } else {
                ""
            }
        ))
    }

    /// "held for Fable, resets 12 Nov 09:00 UTC".
    fn held_words(hold: &ModelHold) -> String {
        let model = model_limit::family_name(&hold.model);
        match hold.said {
            true => format!(
                "held for {model}, resets {}",
                hold.until.format("%-d %b %H:%M UTC")
            ),
            false => format!("held for {model}, no reset time yet"),
        }
    }

    /// Refuses a start of `engine` on `model` that names its login (`named`:
    /// an account, or the CLI's own sign-in, which is also what one naming
    /// none runs on where this hub keeps no accounts) while that login is
    /// held for one model: what runs on that model there may be charged. The
    /// person is warned, and it goes ahead once they say yes to that
    /// ([`By::agrees`]); for anyone else it doesn't. One known to run a model
    /// of another family goes ahead; one that doesn't say which it runs is
    /// refused. What the person is told is what else they can do: an app
    /// that can't ask for their yes shows it.
    pub(super) fn only_the_person_starts_on_held(
        &self,
        by: Option<&By>,
        engine: Engine,
        named: Option<Option<Uuid>>,
        model: Option<&str>,
    ) -> Result<(), DeskError> {
        if by.is_some_and(By::agrees) {
            return Ok(());
        }
        let no_accounts = self.0.opts.account_keys.is_none();
        if by.is_some_and(|by| by.party.kind == PartyKind::You) {
            let Some(warning) = self.start_may_charge(engine, named, model) else {
                return Ok(());
            };
            let instead = match no_accounts {
                true => "another engine",
                false => "another login or engine",
            };
            return Err(DeskError::AtLimit(format!(
                "{warning} Nothing was started. Choose {instead}, or wait until this login is no \
                 longer held"
            )));
        }
        let side = self.sure_login(named);
        let Some(side) = side.filter(|_| engine == Engine::Claude) else {
            return Ok(());
        };
        let st = self.0.state.lock();
        let Some((on, hold)) = Self::held_on_login(&st, side, RunsOn::starting(model)) else {
            return Ok(());
        };
        let other = match no_accounts {
            true => "This hub keeps no other login, so only the person can start it",
            false => "Name another login, or the person can choose this one",
        };
        Err(DeskError::Conflict(format!(
            "{} {} {}. What runs on {} there may use extra usage, which is charged, so nothing \
             was started on it. {other}",
            super::failover::opening(&Self::called_on(&st, &on)),
            on.is(),
            Self::held_words(&hold),
            model_limit::family_name(&hold.model),
        )))
    }

    /// `refused`, a start of `engine` on `model` on the login `named`, as it
    /// is told where nobody can be asked: a start from another computer. Until
    /// when the login is held, in UTC, as its reader has a clock of their own;
    /// where no end was given, that, and the latest it can be. It says nothing
    /// of a yes.
    pub(super) fn held_elsewhere(
        &self,
        refused: DeskError,
        (engine, named, model): (Engine, Option<Option<Uuid>>, Option<String>),
    ) -> DeskError {
        if !matches!(refused, DeskError::AtLimit(_)) {
            return refused;
        }
        let model = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
        let side = self.sure_login(named).filter(|_| engine == Engine::Claude);
        let st = self.0.state.lock();
        let held = side.and_then(|side| Self::held_on_login(&st, side, RunsOn::starting(model)));
        let Some((on, hold)) = held else {
            return refused;
        };
        DeskError::AtLimit(format!(
            "{}. Nothing was started. What runs on {} there may use extra usage, which is charged",
            Self::held_till(&st, &on, &hold),
            model_limit::family_name(&hold.model),
        ))
    }

    /// "This computer's sign-in is held for Fable until 12 Nov 09:00 UTC":
    /// what `on` is held for as `hold` says, and until when, with its date
    /// and in UTC.
    fn held_till(st: &super::State, on: &On, hold: &ModelHold) -> String {
        let end = hold.bars_until().format("%-d %b %H:%M UTC");
        let until = match hold.said {
            true => format!(" until {end}"),
            false => format!("; no end time was given, at the latest {end}"),
        };
        format!(
            "{} {} held for {}{until}",
            opening(&Self::called_on(st, on)),
            on.is(),
            model_limit::family_name(&hold.model),
        )
    }

    /// Whether a boss's start of `engine` on `model` naming no login would be
    /// refused now with a held login among the reasons: what a plan's ticket
    /// waits on. None where one has room, or none of them is held.
    pub fn plan_start_held(&self, engine: Engine, model: Option<&str>) -> Option<HeldStart> {
        if engine != Engine::Claude {
            return None;
        }
        let runs = RunsOn::starting(model.map(str::trim).filter(|m| !m.is_empty()));
        // What it would launch on in place of the CLI's own sign-in.
        let instead: Vec<Option<Uuid>> = match self.own_is_out(engine) {
            true => (self.instead_accounts(engine).into_iter())
                .map(|a| Some(a.id))
                .collect(),
            false => Vec::new(),
        };
        let st = self.0.state.lock();
        // With no accounts kept here it runs on the CLI's own sign-in, which
        // only a hold keeps it off.
        if self.0.opts.account_keys.is_none() {
            let (on, hold) = Self::held_on_login(&st, None, runs)?;
            return Some(HeldStart {
                why: Self::held_till(&st, &on, &hold),
                due: hold.said.then_some(hold.until),
                sure: hold.said,
            });
        }
        let now = Utc::now();
        let mut sides = Self::start_sides(&st, engine).1;
        // A login the provider turned away is passed over as one is chosen,
        // but not as a launch takes one in place of the CLI's sign-in.
        let mut passes_over = true;
        if !instead.is_empty() && sides.contains(&None) {
            passes_over = !Self::starts_on(&st, None, runs);
            sides = instead;
        }
        let (mut held, mut sure) = (false, true);
        let mut due: Option<chrono::DateTime<Utc>> = None;
        for side in &sides {
            let hold = Self::model_barred(&st, *side, runs);
            let full = Self::full_now(&st, *side);
            let away = side.and_then(|id| st.refused.get(&id).map(|r| r.recheck_at));
            let away = away.filter(|at| passes_over && *at > now);
            held |= hold.is_some();
            sure &= full.is_none() && away.is_none();
            // Free once all that keeps it off is over.
            let ends: Vec<Option<chrono::DateTime<Utc>>> = [
                hold.map(|h| h.said.then_some(h.until)),
                full,
                away.map(Some),
            ]
            .into_iter()
            .flatten()
            .collect();
            if ends.is_empty() {
                return None;
            }
            match ends.into_iter().collect::<Option<Vec<_>>>() {
                Some(ends) => due = due.into_iter().chain(ends.into_iter().max()).min(),
                None => sure = false,
            }
        }
        held.then(|| HeldStart {
            why: Self::all_full(&st, engine, &sides, runs).to_string(),
            due,
            sure,
        })
    }

    /// Reads this computer's sign-in where a start of `engine` by `by` would
    /// first: before a held login is taken to be the one it runs on.
    pub async fn read_before_start(&self, engine: Engine, by: &By) {
        let by = by.clone().in_desks_words();
        self.own_read_first(Some(&by), engine, None).await;
    }

    /// The login a start naming `named` is sure to run on: where this hub
    /// keeps no accounts, one naming none runs on the CLI's own sign-in.
    pub(super) fn sure_login(&self, named: Option<Option<Uuid>>) -> Option<Option<Uuid>> {
        let no_accounts = self.0.opts.account_keys.is_none();
        named.or(no_accounts.then_some(None))
    }

    /// `session` started on the login its starter named (its account, or the
    /// CLI's own sign-in): where that is held for one model, the person is
    /// told what it may cost, as they are of a move by hand there. Nothing
    /// is said of one known to run a model of another family.
    pub(super) fn started_on_held(&self, session: &SessionView) {
        if session.engine != Engine::Claude {
            return;
        }
        let account = session.account.as_ref().map(|a| a.id);
        let runs = RunsOn::starting(session.model.as_deref());
        let (name, on, hold) = {
            let st = self.0.state.lock();
            let Some((on, hold)) = Self::held_on_login(&st, account, runs) else {
                return;
            };
            (Self::login_called(&st, account), on, hold)
        };
        let text = format!(
            "{} started on {name}, which {} {}: what runs on {} there may use extra usage, \
             which is charged.",
            session.label(),
            on.is(),
            Self::held_words(&hold),
            model_limit::family_name(&hold.model),
        );
        self.note(
            Event::new(Kind::LoginMoved, Party::desk(), None, text).detail(serde_json::json!({
                "to": { "id": account, "name": name },
                "sessions": [session.id],
                "why": "started_there",
            })),
        );
    }

    /// A session was started on `account` (`None`: the CLI's own sign-in)
    /// just now: a reading of the account taken before can't alone say it is
    /// full from here on.
    pub(super) fn started_on(&self, account: Option<Uuid>) {
        let mut st = self.0.state.lock();
        // A start pinned to an account known to be full says nothing of it.
        if Self::full_now(&st, account).is_some() {
            return;
        }
        let raw = Self::raw_of(&st, account);
        Self::standing_mut(&mut st, &raw).started_at = Some(Utc::now());
    }

    /// The person's Claude accounts for the hub's own model calls (the
    /// overseer, the Floor's gists), in the order a switch takes them (the
    /// default first), when each is known to be full, and since when a
    /// refusal heard of it is over (its last sign-in or success). Never
    /// their tokens ([`Desk::pool_token`]); one whose sign-in is gone is
    /// left out, and one that couldn't be read just now is offered still:
    /// the hub passes it over only briefly, so a passing keychain failure
    /// never shuts out the one account with room.
    #[allow(clippy::type_complexity)]
    pub fn pool_accounts(
        &self,
    ) -> Vec<(
        Uuid,
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
    )> {
        if self.0.opts.account_keys.is_none() {
            return Vec::new();
        }
        let st = self.0.state.lock();
        let mut accounts: Vec<&Account> = st
            .accounts
            .iter()
            .filter(|a| {
                a.engine == Engine::Claude
                    && st.signed_in_accounts.contains(&a.id)
                    && st
                        .sign_in_problems
                        .get(&a.id)
                        .is_none_or(|p| *p == accounts::SignInProblem::Unreadable)
            })
            .collect();
        accounts.sort_by_key(|a| !a.is_default);
        accounts
            .into_iter()
            .map(|a| {
                let now = Utc::now();
                let standing = Self::standing_of(&st, Self::canonical(&st, Some(a.id)));
                // Full with no reset known: looked at again shortly; by a
                // stop of the hub's own, when the hub said it would.
                let full = match standing.hub_tries_at(now) {
                    Some(again_at) => Some(again_at).filter(|at| *at > now),
                    None => standing
                        .full(now)
                        .map(|until| until.unwrap_or(now + chrono::Duration::minutes(15))),
                }
                .max(standing.passed_over_until(now));
                let cleared = standing.cleared_at();
                (a.id, full, cleared)
            })
            .collect()
    }

    /// The key account `id`'s plan readings are kept under, as the Floor
    /// names its card: what a call of the hub's own on it reports is its.
    pub fn account_plan_key(&self, id: Uuid) -> Option<String> {
        let plans = self.0.plans.as_ref()?;
        let st = self.0.state.lock();
        st.accounts.iter().find(|a| a.id == id)?;
        let ids = Self::plan_ids(&st, &super::identities::Raw::Account(id))?;
        plans.account_key(crate::usage::LocalPlan::Claude, &ids)
    }

    /// Account `id`'s token, read from the store now for the one call of
    /// the hub's own it serves; never kept. The store may block, so never
    /// under the state lock. What the read found is kept as its sign-in's
    /// standing, as a session's start keeps it, so Settings says when it
    /// couldn't be read.
    pub fn pool_token(&self, id: Uuid) -> Option<AccountToken> {
        let is_claude = self
            .0
            .state
            .lock()
            .accounts
            .iter()
            .any(|a| a.id == id && a.engine == Engine::Claude);
        if !is_claude {
            return None;
        }
        let keys = Arc::clone(self.keys().ok()?);
        match keys.get(id) {
            Ok(Some(token)) => {
                self.sign_in_read(id, None);
                Some(token)
            }
            Ok(None) => {
                self.sign_in_read(id, Some(accounts::SignInProblem::Gone));
                None
            }
            Err(e) => {
                tracing::warn!(account = %id, error = %format!("{e:#}"), "couldn't read an account's sign-in for the hub's own call; the hub's next account serves meanwhile");
                self.sign_in_read(id, Some(accounts::SignInProblem::Unreadable));
                None
            }
        }
    }

    /// The models account `id` is held for, and whether a call past its
    /// limits is charged, as the hub's own calls pass it over or prefer it.
    pub fn pool_models(&self, id: Uuid) -> (Vec<ModelHold>, ExtraUsage) {
        let now = Utc::now();
        let standing = Self::standing_of(&self.0.state.lock(), Some(id));
        (standing.held_models(now), standing.extra_usage(now))
    }

    /// A call of the hub's own on `account` was refused for one model alone:
    /// no session is moved off for it, and until it ends none is moved on
    /// ([`accounts::Standing::at_limit`]). Whether Desk keeps the hold: not
    /// for an account it no longer has.
    pub fn hub_model_held(&self, account: Uuid, mut hold: ModelHold) -> bool {
        let now = Utc::now();
        hold.at = hold.at.min(now);
        let (model, until) = (hold.model.clone(), hold.until);
        {
            let mut st = self.0.state.lock();
            if !st.accounts.iter().any(|a| a.id == account) {
                return false;
            }
            // Kept as the account's own: the call ran on its token.
            let raw = super::identities::Raw::Account(account);
            let standing = Self::standing_mut(&mut st, &raw);
            if !model_limit::keep_hold(&mut standing.model_holds, hold, now) {
                return true;
            }
        }
        tracing::info!(%account, %model, %until, "the hub's own call found an account at its limit for one model");
        self.models_changed();
        true
    }

    /// What a call on the credential `raw`, begun at `began`, reported beyond
    /// how full its plan is: the models it showed `room` for, and whether
    /// extra usage is on, when it said.
    pub(super) fn report_seen(
        &self,
        raw: &super::identities::Raw,
        room: &[ModelRoom],
        extra: Option<ExtraUsage>,
        began: chrono::DateTime<Utc>,
    ) {
        let ended = {
            let mut st = self.0.state.lock();
            let standing = Self::standing_mut(&mut st, raw);
            if let Some(extra) = extra {
                standing.read_extra_usage(extra, began);
            }
            model_limit::end_holds(&mut standing.model_holds, room, began)
        };
        if ended {
            tracing::info!("a login has room again for a model it was held for");
            self.models_changed();
        }
    }

    /// [`Self::report_seen`], of a call of the hub's own on `account`.
    pub fn hub_reported(
        &self,
        account: Uuid,
        room: &[ModelRoom],
        extra: Option<ExtraUsage>,
        began: chrono::DateTime<Utc>,
    ) {
        if self.0.state.lock().accounts.iter().any(|a| a.id == account) {
            let raw = super::identities::Raw::Account(account);
            self.report_seen(&raw, room, extra, began);
        }
    }

    /// Which models an account is held for changed: kept across restarts,
    /// and where sessions may move is asked again. Told from wherever a
    /// login is resolved, which may have no runtime.
    pub(super) fn models_changed(&self) {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let desk = self.clone();
            rt.spawn(async move { desk.accounts_moved().await });
        }
    }

    /// A call of the hub's own on `account` was refused at its limit at
    /// `at`: it is full until `until` for Desk too. Kept as of when it was
    /// refused, never as of when it was told, so a refusal told again (the
    /// hub telling what it still cools) is never a newer one; and one from
    /// before the account's last sign-in or success is over.
    pub fn hub_cooling(
        &self,
        account: Uuid,
        until: chrono::DateTime<Utc>,
        at: chrono::DateTime<Utc>,
    ) {
        self.hub_stopped(account, Ok(until), at);
    }

    /// [`Self::hub_cooling`], of a refusal that said no reset: the hub's own
    /// calls try `account` again at `again_at`, and nothing says its limit
    /// is over by then, so for Desk its reset isn't said.
    pub fn hub_cooling_unsaid(
        &self,
        account: Uuid,
        again_at: chrono::DateTime<Utc>,
        at: chrono::DateTime<Utc>,
    ) {
        self.hub_stopped(account, Err(again_at), at);
    }

    /// A call of the hub's own on `account` was refused at `at` because its
    /// extra usage is spent, and is tried again at `again_at`: a window of
    /// its plan is full, the one last read so, until it resets, else one
    /// with no reset said. Where the plan was last read well below full, it
    /// says nothing of the plan, and the account is only passed over.
    pub fn hub_credit_spent(
        &self,
        account: Uuid,
        again_at: chrono::DateTime<Utc>,
        at: chrono::DateTime<Utc>,
    ) {
        let standing = Self::standing_of(&self.0.state.lock(), Some(account));
        let full = standing.plan_window_full(Utc::now());
        if full.is_none() && standing.plan_has_room(None) {
            return self.hub_passes_over(account, again_at, at);
        }
        let full = full.and_then(|full| full.until);
        self.hub_stopped(account, full.ok_or(again_at), at);
    }

    /// A call of the hub's own on `account` was refused at `at` for no limit
    /// of its plan (a passing throttle), and is tried again at `until`: until
    /// then nothing calls it or moves to it. That says nothing of the plan's
    /// limit, so it is kept apart from any stop on it.
    pub fn hub_passes_over(
        &self,
        account: Uuid,
        until: chrono::DateTime<Utc>,
        at: chrono::DateTime<Utc>,
    ) {
        let at = at.min(Utc::now());
        {
            let mut st = self.0.state.lock();
            if !st.accounts.iter().any(|a| a.id == account)
                || !Self::standing_of(&st, Some(account)).counts(at)
            {
                return;
            }
            let raw = super::identities::Raw::Account(account);
            let standing = Self::standing_mut(&mut st, &raw);
            // Told again (the hub still passing it over): nothing new.
            if standing
                .passed_over
                .is_some_and(|p| p.at >= at && p.again_at >= until)
            {
                return;
            }
            standing.passed_over = Some(accounts::HubStop {
                at,
                again_at: until,
            });
        }
        tracing::info!(%account, %until, "the hub's own call was refused on an account for no limit of its plan");
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let desk = self.clone();
            rt.spawn(async move { desk.accounts_moved().await });
        }
    }

    /// `until`: when the limit resets, or (`Err`) when the hub tries again,
    /// no reset said.
    fn hub_stopped(
        &self,
        account: Uuid,
        until: Result<chrono::DateTime<Utc>, chrono::DateTime<Utc>>,
        at: chrono::DateTime<Utc>,
    ) {
        let now = Utc::now();
        let at = at.min(now);
        {
            let mut st = self.0.state.lock();
            if !st.accounts.iter().any(|a| a.id == account) {
                return;
            }
            if !Self::standing_of(&st, Some(account)).counts(at) {
                return;
            }
            // Already full until then as it reads now, or until a reset
            // that was said when this says none: nothing new.
            let full = Self::standing_of(&st, Some(account)).full_by(now);
            let known = match until {
                Ok(until) => full.and_then(|f| f.until).is_some_and(|t| t >= until),
                Err(_) => {
                    let s = Self::standing_of(&st, Some(account));
                    full.is_some_and(|f| f.minutes.is_some() || s.hit_until.is_some())
                }
            };
            if known {
                return;
            }
            // Kept as the account's own: the call ran on its token.
            let raw = super::identities::Raw::Account(account);
            let standing = Self::standing_mut(&mut st, &raw);
            // A later stop already kept stands; the same one told again
            // (the hub still cooling it) is nothing new.
            if standing.hit_at.is_some_and(|kept| kept > at)
                || (standing.hit_at == Some(at)
                    && (until.is_err() || standing.hit_until == until.ok()))
            {
                return;
            }
            standing.hit_at = Some(at);
            // A reset said before, and not yet passed, stands.
            standing.hit_until = until.ok().or(standing.hit_until.filter(|u| *u > now));
            standing.hit_window = None;
            standing.hub_stop = until
                .err()
                .map(|again_at| accounts::HubStop { at, again_at });
            Self::wrote_hit(&mut st, &raw, super::identities::Writer::Pool);
        }
        tracing::info!(%account, until = ?until.ok(), "the hub's own call found an account at its limit");
        // Told from wherever a login is resolved, which may have no runtime.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let desk = self.clone();
            rt.spawn(async move { desk.accounts_moved().await });
        }
    }

    /// A call of the hub's own on `account` was turned away by the
    /// provider for the account itself (`reason`, in plain words): it is
    /// skipped until it is signed in again or `recheck_at`. The Floor says
    /// so once: when it is `news`, not at every hourly re-check.
    pub fn hub_refused(
        &self,
        account: Uuid,
        reason: &str,
        recheck_at: chrono::DateTime<Utc>,
        news: bool,
    ) {
        let told_changed = {
            let mut st = self.0.state.lock();
            if !st.accounts.iter().any(|a| a.id == account) {
                return;
            }
            // News to the hub's calls may be a restart's forgetting: a
            // refusal for the same reason the person was told of is that
            // one still, its need the same.
            let told = st
                .refused_told
                .get(&account)
                .filter(|t| t.reason == reason)
                .map(|t| t.at);
            let at = st
                .refused
                .get(&account)
                .filter(|_| !news)
                .map(|r| r.at)
                .or(told)
                .unwrap_or_else(Utc::now);
            st.refused.insert(
                account,
                accounts::Refused {
                    reason: reason.to_string(),
                    recheck_at,
                    at,
                },
            );
            let now_told = Told {
                reason: reason.to_string(),
                at,
            };
            st.refused_told.insert(account, now_told.clone()) != Some(now_told)
        };
        if told_changed {
            self.keep_refused_told();
        }
        tracing::warn!(%account, reason, %recheck_at, "the hub's own call found an account turned away by the provider");
        self.announce_accounts();
        if news {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let desk = self.clone();
                rt.spawn(async move { desk.accounts_moved().await });
            }
        }
    }

    /// A call of the hub's own on `account`, begun at `at`, succeeded: a
    /// stop it had from before then is over.
    pub fn hub_served(&self, account: Uuid, at: chrono::DateTime<Utc>) {
        if !self.0.state.lock().accounts.iter().any(|a| a.id == account) {
            return;
        }
        if self.0.state.lock().refused.remove(&account).is_some() {
            tracing::info!(%account, "an account the provider turned away serves again");
            self.announce_accounts();
        }
        self.forget_told(account);
        // Told from wherever a login is settled, which may have no runtime.
        if tokio::runtime::Handle::try_current().is_err() {
            let raw = super::identities::Raw::Account(account);
            Self::mark_ok(&mut self.0.state.lock(), &raw, at);
            return;
        }
        self.ok_seen(&super::identities::Raw::Account(account), at);
    }

    /// An account by the name the person or an agent gave it, or its id
    /// ([`Desk::login_named`]).
    pub fn account_named(&self, engine: Engine, name: &str) -> Result<Uuid, DeskError> {
        self.login_named(Some(engine), name)
    }

    /// One of the person's logins (engine accounts) by what someone called
    /// it: its id, else its whole name, case aside. Of `engine` alone when
    /// given. A part of a name is offered back, never taken; two of one name
    /// are said, never guessed between.
    pub fn login_named(&self, engine: Option<Engine>, said: &str) -> Result<Uuid, DeskError> {
        let said = said.trim();
        let st = self.0.state.lock();
        let of: Vec<&Account> = st
            .accounts
            .iter()
            .filter(|a| engine.is_none_or(|e| a.engine == e))
            .collect();
        let what = engine.map_or_else(|| "login".to_string(), |e| format!("{} login", e.title()));
        if let Ok(id) = said.parse::<Uuid>() {
            return of
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.id)
                .ok_or_else(|| DeskError::Invalid(format!("no {what} has the id {id}")));
        }
        let lower = said.to_lowercase();
        let exact: Vec<&&Account> = of
            .iter()
            .filter(|a| a.name.trim().to_lowercase() == lower)
            .collect();
        let named = |list: &[&&Account]| -> String {
            list.iter()
                .map(|a| format!("{} ({}, {})", a.name, a.engine.title(), a.id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match exact[..] {
            [one] => Ok(one.id),
            [] if of.is_empty() => Err(DeskError::Invalid(format!("there are no {what}s"))),
            [] => {
                // A part of a name is offered, never taken.
                let near: Vec<&&Account> = of
                    .iter()
                    .filter(|a| !lower.is_empty() && a.name.to_lowercase().contains(&lower))
                    .collect();
                Err(DeskError::Invalid(match near.is_empty() {
                    true => format!(
                        "there is no {what} called {said}; there are {}",
                        named(&of.iter().collect::<Vec<_>>())
                    ),
                    false => format!(
                        "there is no {what} called {said}: did you mean {}? Say it by its full name or id",
                        named(&near)
                    ),
                }))
            }
            _ => Err(DeskError::Invalid(format!(
                "more than one {what} is called {said}: {}. Say which by its id",
                named(&exact)
            ))),
        }
    }

    /// The token a session's account signs its CLI in with, read from the
    /// store now; none for a session on the CLI's own sign-in. It is handed
    /// over on a descriptor ([`crate::token_pipe`]), never put in an
    /// environment.
    pub(super) async fn account_token(
        &self,
        engine: Engine,
        account: Option<Uuid>,
    ) -> Result<Option<AccountToken>, DeskError> {
        let Some(id) = account else {
            return Ok(None);
        };
        let a = self.account(id).map_err(|_| {
            DeskError::Conflict(
                "the account this session ran on was removed: choose another for it".into(),
            )
        })?;
        match engine {
            Engine::Claude => {}
            Engine::Codex
            | Engine::Gemini
            | Engine::Copilot
            | Engine::OpenCode
            | Engine::Cursor
            | Engine::Devin
            | Engine::Custom => {
                return Err(DeskError::Invalid(format!(
                    "{} sessions run on its own sign-in here",
                    engine.title()
                )))
            }
        }
        self.read_token(&a).await.map(Some)
    }

    /// What a session of `engine` on no account (`None`: the CLI's own
    /// sign-in) runs on instead when this computer's CLI has no sign-in of
    /// its own (it says it isn't logged in): the first of its accounts, in
    /// the order a switch takes them (the default first, then oldest
    /// first), whose sign-in reads, with that sign-in. A session there
    /// never starts at the CLI's login prompt. `None` when the CLI may be
    /// signed in here, or there are no accounts to start on (as before
    /// accounts, the CLI's own login).
    pub(super) async fn instead_of_own(
        &self,
        engine: Engine,
        runs: RunsOn,
    ) -> Result<Option<(Uuid, AccountToken)>, DeskError> {
        let ordered = self.instead_accounts(engine);
        if ordered.is_empty() || self.own_sign_in_works(engine).await {
            return Ok(None);
        }
        // One known to be full, or held for a model it may run on, is passed
        // over for the next with room.
        let (room, full): (Vec<Account>, Vec<Account>) = {
            let st = self.0.state.lock();
            ordered
                .into_iter()
                .partition(|a| Self::starts_on(&st, Some(a.id), runs))
        };
        if room.is_empty() {
            let st = self.0.state.lock();
            let sides: Vec<Option<Uuid>> = full.iter().map(|a| Some(a.id)).collect();
            return Err(Self::all_full(&st, engine, &sides, runs));
        }
        for a in &room {
            if let Ok(token) = self.read_token(a).await {
                tracing::info!(account = %a.id, engine = engine.as_str(), "a session runs on an account: the CLI has no sign-in of its own on this computer");
                return Ok(Some((a.id, token)));
            }
        }
        Err(DeskError::Conflict(format!(
            "{} isn't signed in on this computer, and none of its accounts here can sign in \
             just now: add one again in Settings → Engines",
            engine.title()
        )))
    }

    /// The accounts a session of `engine` on no account may run on where the
    /// CLI has no sign-in of its own ([`Self::own_is_out`]), in the order they
    /// are taken: the default first, then oldest first.
    fn instead_accounts(&self, engine: Engine) -> Vec<Account> {
        if engine::caps(engine, View::Terminal).accounts != AccountsVia::Token
            || self.0.opts.account_keys.is_none()
        {
            return Vec::new();
        }
        let mut ordered: Vec<Account> = {
            let st = self.0.state.lock();
            st.accounts
                .iter()
                .filter(|a| a.engine == engine)
                .cloned()
                .collect()
        };
        ordered.sort_by_key(|a| !a.is_default);
        ordered
    }

    /// Whether `engine`'s CLI said, as last read, that it isn't signed in on
    /// this computer.
    fn own_is_out(&self, engine: Engine) -> bool {
        self.engine_read(engine) == Some(engine::SignIn::Out)
    }

    /// Whether `engine`'s CLI may be signed in on this computer by itself:
    /// false only once it says it isn't. A "logged out" read before is read
    /// again (a login since is honoured at once), as is one never read; one
    /// that can't be read is left to the CLI, as before accounts, and isn't
    /// asked again for each session.
    async fn own_sign_in_works(&self, engine: Engine) -> bool {
        match self.engine_read(engine) {
            Some(engine::SignIn::In { .. } | engine::SignIn::Unknown) => return true,
            Some(engine::SignIn::Out) | None => {}
        }
        self.read_engine_since(engine, self.read_asked(), super::Since::Ended)
            .await;
        self.spend_signed_in();
        !self.own_is_out(engine)
    }

    /// `a`'s token from the store, off the runtime's threads and never under
    /// the state lock (a locked keychain or a prompt may block). A sign-in
    /// that can't be read is a Floor need until it can.
    pub(super) async fn read_token(&self, a: &Account) -> Result<AccountToken, DeskError> {
        self.read_token_for(a, Probing::Move).await
    }

    /// [`Self::read_token`], for what `by` probes: a read of a plan alone
    /// leaves a sign-in it couldn't read just now as it stood, so a blip
    /// hides no account from moves.
    pub(super) async fn read_token_for(
        &self,
        a: &Account,
        by: Probing,
    ) -> Result<AccountToken, DeskError> {
        let keys = Arc::clone(self.keys()?);
        let store = keys.name();
        let id = a.id;
        let read = tokio::task::spawn_blocking(move || keys.get(id))
            .await
            .map_err(|e| DeskError::Internal(e.into()));
        let problem = match read {
            Ok(Ok(Some(token))) => {
                self.sign_in_read(id, None);
                return Ok(token);
            }
            Ok(Ok(None)) => accounts::SignInProblem::Gone,
            Ok(Err(e)) | Err(DeskError::Internal(e)) => {
                tracing::warn!(account = %id, error = %format!("{e:#}"), "couldn't read an engine account's sign-in");
                accounts::SignInProblem::Unreadable
            }
            Err(e) => return Err(e),
        };
        if by.is_move() || problem == accounts::SignInProblem::Gone {
            self.sign_in_read(id, Some(problem));
        }
        Err(DeskError::Conflict(match problem {
            accounts::SignInProblem::Gone => format!(
                "{}'s sign-in is no longer in {store}: sign it in again in Settings → Engines",
                a.name
            ),
            accounts::SignInProblem::Unreadable | accounts::SignInProblem::NotRemoved => format!(
                "Desk couldn't read {}'s sign-in from {store} just now: nothing was switched",
                a.name
            ),
        }))
    }

    /// Account `id`'s sign-in was just read from the store: well (`None`),
    /// or with `problem`, which Settings shows until a read goes well. One
    /// no longer there is signed out. Every Desk is told of a change.
    fn sign_in_read(&self, id: Uuid, problem: Option<accounts::SignInProblem>) {
        let changed = {
            let mut st = self.0.state.lock();
            match problem {
                None => {
                    st.sign_in_problems.remove(&id).is_some() | st.signed_in_accounts.insert(id)
                }
                Some(problem) => {
                    let gone = problem == accounts::SignInProblem::Gone
                        && st.signed_in_accounts.remove(&id);
                    (st.sign_in_problems.insert(id, problem) != Some(problem)) | gone
                }
            }
        };
        if changed {
            self.announce_accounts();
        }
    }

    /// Whether Claude Code, run as a session on `token` is (the session's
    /// environment, the token on descriptor 3), signs in by it.
    async fn check_claude_token(&self, token: &AccountToken) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let program = self
            .program_of(Engine::Claude)
            .map_err(|e| e.to_string())?
            .to_path_buf();
        let mut env = self.with_added(&self.0.state.lock().session_env.clone());
        for k in accounts::OUTRANKS_CLAUDE_TOKEN {
            env.remove(k);
        }
        env.remove(accounts::CLAUDE_TOKEN_ENV);
        env.insert(
            crate::token_pipe::FD_ENV.into(),
            crate::token_pipe::FD.into(),
        );
        let (sh, args) = crate::token_pipe::one_off(&program, &["auth", "status", "--json"]);
        let run = async {
            let mut child = tokio::process::Command::new(sh)
                .args(args)
                .env_clear()
                .envs(env)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| "Claude Code couldn't be run".to_string())?;
            if let Some(mut stdin) = child.stdin.take() {
                let mut line = token.expose().as_bytes().to_vec();
                line.push(b'\n');
                let _ = stdin.write_all(&line).await;
            }
            child
                .wait_with_output()
                .await
                .map_err(|_| "Claude Code couldn't be run".to_string())
        };
        let out = tokio::time::timeout(SIGN_IN_WAIT, run)
            .await
            .map_err(|_| "Claude Code didn't answer in time".to_string())??;
        accounts::claude_token_works(&String::from_utf8_lossy(&out.stdout))
    }

    /// Adds an account: a pasted token is checked and kept; without one,
    /// signing in through the engine's own command begins.
    pub async fn add_account(&self, new: NewAccount) -> Result<Added, DeskError> {
        let keys = Arc::clone(self.keys()?);
        if engine::caps(new.engine, View::Terminal).accounts != AccountsVia::Token {
            return Err(DeskError::Invalid(format!(
                "Desk can't keep accounts for {} yet",
                new.engine.title()
            )));
        }
        let name = {
            let st = self.0.state.lock();
            let of_engine: Vec<String> = st
                .accounts
                .iter()
                .filter(|a| a.engine == new.engine)
                .map(|a| a.name.clone())
                .chain(
                    st.sign_in_runs
                        .values()
                        .filter(|r| !r.view.state.is_over())
                        .map(|r| r.view.name.clone()),
                )
                .collect();
            if of_engine.len() >= accounts::MAX_PER_ENGINE {
                return Err(DeskError::Invalid(format!(
                    "{} has {} accounts, the most Desk keeps",
                    new.engine.title(),
                    accounts::MAX_PER_ENGINE
                )));
            }
            accounts::check_name(&new.name, of_engine).map_err(DeskError::Invalid)?
        };
        match new
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(pasted) => {
                let token = AccountToken::new(pasted).map_err(DeskError::Invalid)?;
                self.check_claude_token(&token)
                    .await
                    .map_err(DeskError::Invalid)?;
                let account = self
                    .keep_account(keys, new.engine, name, new.make_default, &token, false)
                    .await?;
                let view = self
                    .accounts()
                    .into_iter()
                    .find(|a| a.id == account.id)
                    .ok_or_else(|| DeskError::Internal(eyre::eyre!("account not kept")))?;
                Ok(Added::Account {
                    account: Box::new(view),
                })
            }
            None => self
                .start_sign_in(new.engine, name, new.make_default, new.remote, None)
                .map(|sign_in| Added::SignIn { sign_in }),
        }
    }

    /// Signs account `id` in again, its sign-in gone from the store (or
    /// replaced): a pasted token is checked and kept for it; without one,
    /// the engine's own sign-in begins and its token goes to the account.
    /// The account keeps its id, name, default and plan, and its sessions
    /// carry on with it.
    pub async fn sign_in_again(&self, id: Uuid, again: SignInAgain) -> Result<Added, DeskError> {
        let keys = Arc::clone(self.keys()?);
        let account = self.account(id)?;
        // As adding one: only an engine whose accounts sign in by a token.
        if engine::caps(account.engine, View::Terminal).accounts != AccountsVia::Token {
            return Err(DeskError::Invalid(format!(
                "Desk can't sign {} accounts in yet",
                account.engine.title()
            )));
        }
        match again
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(pasted) => {
                let token = AccountToken::new(pasted).map_err(DeskError::Invalid)?;
                self.check_claude_token(&token)
                    .await
                    .map_err(DeskError::Invalid)?;
                self.renew_account(keys, id, &token).await?;
                let view = self
                    .accounts()
                    .into_iter()
                    .find(|a| a.id == id)
                    .ok_or_else(|| DeskError::Invalid("there is no such account".into()))?;
                Ok(Added::Account {
                    account: Box::new(view),
                })
            }
            None => self
                .start_sign_in(account.engine, account.name, false, again.remote, Some(id))
                .map(|sign_in| Added::SignIn { sign_in }),
        }
    }

    /// Keeps a checked token for account `id`, which is signed in again.
    ///
    /// The new sign-in may be another Anthropic account than the one it
    /// was, so what Desk knew of which one it is goes: its link (the
    /// person's word, or a match by usage), its usage prints and its plan's
    /// standing. They are learned again from what it reports next.
    ///
    /// An account removed while it signed in leaves no sign-in behind:
    /// [`Desk::remove_account`] takes it out of the list before it deletes
    /// its sign-in, and this keeps the token before it looks at the list,
    /// so either the removal deletes what this kept, or this sees it gone
    /// and deletes it itself.
    pub(super) async fn renew_account(
        &self,
        keys: Arc<dyn accounts::Keys>,
        id: Uuid,
        token: &AccountToken,
    ) -> Result<Account, DeskError> {
        let account = self.account(id)?;
        let (kept, store) = (token.clone(), Arc::clone(&keys));
        tokio::task::spawn_blocking(move || store.set(id, &kept))
            .await
            .map_err(|e| DeskError::Internal(e.into()))?
            .map_err(DeskError::Internal)?;
        let still = self.0.state.lock().accounts.iter().any(|a| a.id == id);
        if !still {
            if let Err(e) = tokio::task::spawn_blocking(move || keys.delete(id))
                .await
                .map_err(|e| eyre::eyre!(e))
                .and_then(|r| r)
            {
                tracing::warn!(account = %id, error = %format!("{e:#}"), "couldn't delete the sign-in of an account removed while it signed in");
            }
            return Err(DeskError::Invalid(
                "that account was removed while it signed in".into(),
            ));
        }
        // Forgotten in the store first: should that fail, Desk still knows
        // what it knew, and a restart doesn't bring back one it forgot.
        self.0
            .store
            .put_account_link(id, None)
            .await
            .map_err(DeskError::Internal)?;
        {
            let mut st = self.0.state.lock();
            // A removal since cleans up after itself (and deletes the token).
            if st.accounts.iter().any(|a| a.id == id) {
                st.signed_in_accounts.insert(id);
                st.sign_in_problems.remove(&id);
                st.refused.remove(&id);
                st.links.remove(&id);
                st.prints.remove(&super::identities::Raw::Account(id));
                // What it knew goes, and when it was signed in is kept: a
                // stop told back from before (a transcript's old refusal,
                // the hub's cooldown, another computer) is over, here and
                // in the hub's pool ([`Desk::pool_accounts`]).
                st.standing.insert(
                    Some(id),
                    crate::engine_accounts::Standing {
                        signed_in_at: Some(Utc::now()),
                        ..Default::default()
                    },
                );
            }
        }
        self.forget_told(id);
        self.keep_prints();
        self.keep_standing();
        self.announce_accounts();
        self.read_usage_soon(id);
        self.accounts_moved().await;
        tracing::info!(account = %id, "engine account signed in again");
        Ok(account)
    }

    /// Keeps a checked token and its account, the token first: an account
    /// is never listed without its sign-in.
    ///
    /// `signed_in`: the sign-in was made here just now, so what another
    /// computer passes on from before it is over. A token given whole may be
    /// a copy of an older sign-in, whose limits stand.
    async fn keep_account(
        &self,
        keys: Arc<dyn accounts::Keys>,
        engine: Engine,
        name: String,
        make_default: bool,
        token: &AccountToken,
        signed_in: bool,
    ) -> Result<Account, DeskError> {
        let account = Account {
            id: Uuid::new_v4(),
            engine,
            name,
            is_default: make_default,
            created_at: Utc::now(),
        };
        let (id, kept) = (account.id, token.clone());
        let store = Arc::clone(&keys);
        tokio::task::spawn_blocking(move || store.set(id, &kept))
            .await
            .map_err(|e| DeskError::Internal(e.into()))?
            .map_err(DeskError::Internal)?;
        if let Err(e) = self.0.store.put_account(&account).await {
            let _ = tokio::task::spawn_blocking(move || keys.delete(id)).await;
            return Err(DeskError::Internal(e));
        }
        {
            let mut st = self.0.state.lock();
            if account.is_default {
                st.accounts
                    .iter_mut()
                    .filter(|a| a.engine == engine)
                    .for_each(|a| a.is_default = false);
            }
            st.accounts.push(account.clone());
            st.signed_in_accounts.insert(account.id);
            if signed_in {
                let raw = super::identities::Raw::Account(account.id);
                Self::standing_mut(&mut st, &raw).signed_in_at = Some(Utc::now());
            }
        }
        self.keep_standing();
        self.announce_accounts();
        self.read_usage_soon(account.id);
        tracing::info!(account = %account.id, engine = engine.as_str(), "engine account added");
        Ok(account)
    }

    /// Starts `claude setup-token` on a terminal of the hub's own, which no
    /// one is shown: its screen is read here for the sign-in page, whether
    /// it asks for a code, and the token it prints.
    ///
    /// For a sign-in made from another computer (`remote`), the page the CLI
    /// would open in a browser here is caught instead ([`Relay`]), for Desk
    /// to open there.
    fn start_sign_in(
        &self,
        engine: Engine,
        name: String,
        make_default: bool,
        remote: bool,
        again: Option<Uuid>,
    ) -> Result<SignInView, DeskError> {
        let program = self.program_of(engine)?.to_path_buf();
        let mut env = self.with_added(&self.0.state.lock().session_env.clone());
        for k in accounts::OUTRANKS_CLAUDE_TOKEN {
            env.remove(k);
        }
        env.remove(accounts::CLAUDE_TOKEN_ENV);
        let (full_link, on) = accounts::CLAUDE_FULL_LINK;
        env.insert(full_link.into(), on.into());
        // Without one, the sign-in goes on with its page and a code.
        let relay = match remote {
            true => match Relay::new(&self.0.opts.run_dir) {
                Ok(r) => Some(Arc::new(r)),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "couldn't catch a sign-in's page: it goes on with a code");
                    None
                }
            },
            false => None,
        };
        if let Some(r) = &relay {
            env.insert("BROWSER".into(), r.browser().display().to_string());
        }
        let spec = Spawn {
            program,
            args: vec!["setup-token".into()],
            cwd: env
                .get("HOME")
                .map(Into::into)
                .unwrap_or_else(std::env::temp_dir),
            env,
        };
        let (pty, exit) =
            Pty::spawn(&spec, SIGN_IN_COLS, crate::pty::DEFAULT_ROWS, 200).map_err(|e| {
                DeskError::Internal(e.wrap_err(format!("starting {}'s sign-in", engine.title())))
            })?;
        let view = SignInView {
            id: Uuid::new_v4(),
            engine,
            name,
            state: SignInState::Starting,
            direct: None,
            direct_ready: false,
        };
        self.0.state.lock().sign_in_runs.insert(
            view.id,
            SignInRun {
                view: view.clone(),
                make_default,
                again,
                pty: Arc::new(pty),
                relay,
            },
        );
        self.announce(DeskEvent::AccountSignIn {
            sign_in: view.clone(),
        });
        tokio::spawn(self.clone().follow_sign_in(view.id, exit));
        Ok(view)
    }

    fn sign_in_moved(&self, id: Uuid, state: SignInState) {
        let view = {
            let mut st = self.0.state.lock();
            let Some(run) = st.sign_in_runs.get_mut(&id) else {
                return;
            };
            if run.view.state == state {
                return;
            }
            // Once it's over, there's no page to come back to.
            if state.is_over() {
                run.view.direct = None;
                run.view.direct_ready = false;
                run.relay = None;
            }
            run.view.state = state;
            run.view.clone()
        };
        self.announce(DeskEvent::AccountSignIn { sign_in: view });
    }

    /// The page that comes back by itself, once its CLI has made it.
    fn sign_in_direct_found(&self, id: Uuid, direct: accounts::Direct) {
        let view = {
            let mut st = self.0.state.lock();
            let Some(run) = st.sign_in_runs.get_mut(&id) else {
                return;
            };
            if run.view.direct.as_ref() == Some(&direct) || run.view.state.is_over() {
                return;
            }
            run.view.direct = Some(direct);
            run.view.direct_ready = true;
            run.view.clone()
        };
        self.announce(DeskEvent::AccountSignIn { sign_in: view });
    }

    /// Reads a sign-in's screen until it gives a token that works, says it
    /// failed, ends, or takes too long.
    async fn follow_sign_in(
        self,
        id: Uuid,
        mut exit: tokio::sync::oneshot::Receiver<crate::pty::Exit>,
    ) {
        let started = tokio::time::Instant::now();
        let mut tried: Option<AccountToken> = None;
        // Why the last token read was refused, said if the run ends on it.
        let mut refused: Option<String> = None;
        let mut exited = false;
        let outcome = loop {
            let Some((pty, make_default, engine, name, relay, again)) = ({
                let st = self.0.state.lock();
                st.sign_in_runs.get(&id).map(|r| {
                    (
                        Arc::clone(&r.pty),
                        r.make_default,
                        r.view.engine,
                        r.view.name.clone(),
                        r.relay.clone(),
                        r.again,
                    )
                })
            }) else {
                return; // cancelled
            };
            if let Some(direct) = relay.as_deref().and_then(Relay::direct) {
                self.sign_in_direct_found(id, direct);
            }
            let said = accounts::setup_said(&pty.text());
            // Read only once drawn whole: the check isn't what tells a token
            // cut short from a whole one.
            if let Some(token) = said.token.filter(|t| tried.as_ref() != Some(t)) {
                tried = Some(token.clone());
                self.sign_in_moved(id, SignInState::Checking);
                match self.check_claude_token(&token).await {
                    Err(why) => refused = Some(why),
                    Ok(()) => {
                        let kept = match self.keys() {
                            Ok(keys) => {
                                let keys = Arc::clone(keys);
                                match again {
                                    Some(account) => {
                                        self.renew_account(keys, account, &token).await
                                    }
                                    None => {
                                        self.keep_account(
                                            keys,
                                            engine,
                                            name,
                                            make_default,
                                            &token,
                                            true,
                                        )
                                        .await
                                    }
                                }
                            }
                            Err(e) => Err(e),
                        };
                        pty.kill();
                        break match kept {
                            Ok(a) => SignInState::Done { account: a.id },
                            Err(e) => {
                                tracing::warn!(error = %format!("{e:#}"), "couldn't keep an engine account");
                                SignInState::Failed {
                                    why: "Desk couldn't keep the sign-in: try again".into(),
                                }
                            }
                        };
                    }
                }
            }
            if exited {
                break SignInState::Failed {
                    why: match (refused.take(), said.failed) {
                        (Some(why), _) => why,
                        (None, true) => accounts::SETUP_FAILED.into(),
                        (None, false) => accounts::SETUP_UNREAD.into(),
                    },
                };
            }
            if started.elapsed() > SIGN_IN_FOR {
                pty.kill();
                break SignInState::Failed {
                    why: "the sign-in took too long: start it again".into(),
                };
            }
            self.sign_in_moved(
                id,
                match said.asks_code {
                    true => SignInState::Code { url: said.url },
                    false if said.url.is_some() => SignInState::Open { url: said.url },
                    false => SignInState::Starting,
                },
            );
            tokio::select! {
                _ = &mut exit, if !exited => {
                    exited = true;
                    // Read the screen it left once more.
                    tokio::time::sleep(SIGN_IN_EVERY).await;
                }
                _ = tokio::time::sleep(SIGN_IN_EVERY) => {}
                _ = self.0.cancel.cancelled() => {
                    pty.kill();
                    return;
                }
            }
        };
        self.sign_in_moved(id, outcome);
        self.forget_sign_in_later(id);
    }

    /// Lets a finished sign-in be seen for a while, then drops it.
    fn forget_sign_in_later(&self, id: Uuid) {
        let desk = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            desk.0.state.lock().sign_in_runs.remove(&id);
        });
    }

    /// The page that comes back by itself for sign-in `id`, while it runs
    /// and has one: for the Desk that forwards its port, never announced.
    pub fn sign_in_direct(&self, id: Uuid) -> Result<accounts::Direct, DeskError> {
        self.0
            .state
            .lock()
            .sign_in_runs
            .get(&id)
            .filter(|r| !r.view.state.is_over())
            .and_then(|r| r.view.direct.clone())
            .ok_or(DeskError::NotFound)
    }

    /// Types the code the browser showed into a sign-in waiting for it.
    pub fn sign_in_code(&self, id: Uuid, code: &str) -> Result<SignInView, DeskError> {
        let code = code.trim();
        if code.is_empty() || code.len() > 512 || code.chars().any(char::is_control) {
            return Err(DeskError::Invalid(
                "paste the code the sign-in page shows".into(),
            ));
        }
        let (pty, view) = {
            let st = self.0.state.lock();
            let run = st
                .sign_in_runs
                .get(&id)
                .filter(|r| !r.view.state.is_over())
                .ok_or_else(|| DeskError::Conflict("that sign-in has ended".into()))?;
            (Arc::clone(&run.pty), run.view.clone())
        };
        pty.write(format!("{code}\r").as_bytes())
            .map_err(DeskError::Internal)?;
        Ok(view)
    }

    /// Ends a sign-in the person gave up on.
    pub fn cancel_sign_in(&self, id: Uuid) -> Result<(), DeskError> {
        let run = self.0.state.lock().sign_in_runs.remove(&id);
        let run = run.ok_or_else(|| DeskError::Conflict("that sign-in has ended".into()))?;
        run.pty.kill();
        Ok(())
    }

    /// Renames an account, or makes it (or none) the default.
    pub async fn update_account(
        &self,
        id: Uuid,
        patch: AccountPatch,
    ) -> Result<AccountView, DeskError> {
        let mut a = self.account(id)?;
        if let Some(name) = patch.name {
            let taken: Vec<String> = self
                .0
                .state
                .lock()
                .accounts
                .iter()
                .filter(|o| o.engine == a.engine && o.id != id)
                .map(|o| o.name.clone())
                .collect();
            a.name = accounts::check_name(&name, taken).map_err(DeskError::Invalid)?;
        }
        if let Some(d) = patch.is_default {
            a.is_default = d;
        }
        self.0
            .store
            .put_account(&a)
            .await
            .map_err(DeskError::Internal)?;
        {
            let mut st = self.0.state.lock();
            for o in st.accounts.iter_mut().filter(|o| o.engine == a.engine) {
                if o.id == id {
                    *o = a.clone();
                } else if a.is_default {
                    o.is_default = false;
                }
            }
        }
        self.announce_accounts();
        self.announce_sessions_on(id);
        self.accounts()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or(DeskError::NotFound)
    }

    /// Removes an account and its sign-in. The sessions on it move to the
    /// default account (or the CLI's own sign-in, or with none here the
    /// first account that signs in) at their next start;
    /// running ones carry on as they are until then.
    pub async fn remove_account(&self, id: Uuid) -> Result<(), DeskError> {
        let a = self.account(id)?;
        let to = {
            let st = self.0.state.lock();
            accounts::default_of(&st.accounts, a.engine).filter(|d| *d != id)
        };
        self.0
            .store
            .delete_account(id, to)
            .await
            .map_err(DeskError::Internal)?;
        let store = self.accounts_store().unwrap_or("the store");
        // Out of the list before its sign-in is deleted: a sign-in again
        // finishing meanwhile then sees it gone ([`Desk::renew_account`]).
        self.0.state.lock().accounts.retain(|o| o.id != id);
        // Why its sign-in couldn't be deleted, if it couldn't.
        let not_deleted: Option<String> = match self.keys().map(Arc::clone) {
            Ok(keys) => match tokio::task::spawn_blocking(move || keys.delete(id)).await {
                Ok(Ok(())) => None,
                Ok(Err(e)) => {
                    let why = format!("{e:#}");
                    tracing::warn!(account = %id, error = %why, "couldn't remove an engine account's sign-in");
                    Some(why)
                }
                Err(e) => {
                    tracing::warn!(account = %id, error = %e, "couldn't remove an engine account's sign-in");
                    Some(e.to_string())
                }
            },
            Err(_) => None,
        };
        let deleted = not_deleted.is_none();
        let (running, stopped): (Vec<Uuid>, Vec<Uuid>) = {
            let mut st = self.0.state.lock();
            st.accounts.retain(|o| o.id != id);
            st.links.remove(&id);
            // Nothing of it is anyone's now.
            st.prints.remove(&super::identities::Raw::Account(id));
            st.standing.remove(&Some(id));
            let gone = super::identities::Raw::Account(id);
            st.moved_off.retain(|m| m.from != gone && m.to != gone);
            st.signed_in_accounts.remove(&id);
            st.switches.retain(|_, to| *to != Some(id));
            st.sign_in_problems.remove(&id);
            st.refused.remove(&id);
            if !deleted {
                st.sign_in_problems
                    .insert(id, accounts::SignInProblem::NotRemoved);
            }
            let on: Vec<Uuid> = st
                .records
                .values()
                .filter(|r| r.account == Some(id))
                .map(|r| r.id)
                .collect();
            // Running ones keep its name until they have moved.
            if !deleted || on.iter().any(|s| st.live.contains_key(s)) {
                st.removed_names.insert(id, a.name.clone());
            }
            on.into_iter().partition(|s| st.live.contains_key(s))
        };
        self.forget_told(id);
        for s in stopped {
            self.change(s, |r, _| r.account = to);
        }
        self.announce_accounts();
        // Running sessions move to the default as a switch does: idle ones
        // now, working ones once their turn ends.
        for s in running {
            // Desk moves them, for the account the person removed.
            let by = By::desk(&format!("{} was removed", a.name));
            {
                let mut st = self.0.state.lock();
                st.older_moves.remove(&s);
                st.waiting_told.remove(&s);
                st.switches.insert(s, to);
                st.switch_by.insert(s, by.clone());
            }
            let desk = self.clone();
            tokio::spawn(async move {
                if let Err(e) = desk.drive_switch(s, Some(by)).await {
                    tracing::warn!(session = %s, error = %e, "couldn't move a session off a removed account");
                }
            });
        }
        match not_deleted {
            None => Ok(()),
            Some(why) => Err(DeskError::Conflict(format!(
                "The account was removed, but its sign-in couldn't be deleted from {store}: {why}"
            ))),
        }
    }

    fn announce_sessions_on(&self, account: Uuid) {
        let views: Vec<SessionView> = {
            let st = self.0.state.lock();
            st.records
                .values()
                .filter(|r| {
                    r.account == Some(account) || st.switches.get(&r.id) == Some(&Some(account))
                })
                .map(|r| Self::view_of(&st, r))
                .collect()
        };
        for v in views {
            self.announce(DeskEvent::Session {
                session: Box::new(v),
            });
        }
    }

    /// What an account is called, for the ledger and the plan its calls run on.
    pub fn account_name(&self, account: Option<Uuid>) -> Option<String> {
        let id = account?;
        let st = self.0.state.lock();
        st.accounts
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
    }

    /// The names of a session's account and of the one it moves to, for
    /// its view.
    pub(super) fn account_refs(
        st: &super::State,
        r: &crate::model::SessionRecord,
    ) -> (Option<AccountRef>, Option<AccountRef>) {
        let named = |id: Option<Uuid>| {
            let id = id?;
            st.accounts
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.name.clone())
                .or_else(|| st.removed_names.get(&id).map(|n| format!("{n} (removed)")))
                .map(|name| AccountRef { id, name })
        };
        let to = st.switches.get(&r.id).map(|to| {
            named(*to).unwrap_or_else(|| AccountRef {
                id: Uuid::nil(),
                name: "this computer's sign-in".into(),
            })
        });
        (named(r.account), to)
    }

    /// Moves a session to another account (`None`: the CLI's own sign-in).
    /// One idle or done is restarted on it now; one working, once its turn
    /// ends; one whose last turn stopped on its limit, now and told to
    /// carry on; one not running, at its next start. The account it moves to
    /// must be signed in now: if its sign-in can't be read, the session
    /// stays where it is and the Floor says why. Switches of one session are
    /// carried out one at a time, the latest asked for winning, with one
    /// restart.
    pub async fn switch_account(
        &self,
        id: Uuid,
        to: Option<Uuid>,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        self.switch_account_as(id, to, by, MayCost::No).await
    }

    /// [`Self::switch_account`]; to a login at its limit too once the person,
    /// warned that it may use extra usage, said yes: nothing is called to
    /// check it, and Desk leaves the session there until the limit resets.
    /// From an app that can't warn them, a check that serves is enough
    /// ([`MayCost::OlderApp`]).
    pub(crate) async fn switch_account_as(
        &self,
        id: Uuid,
        to: Option<Uuid>,
        by: Option<By>,
        may: MayCost,
    ) -> Result<SessionView, DeskError> {
        let r = self.record(id)?;
        if engine::caps(r.engine, r.view).accounts != AccountsVia::Token {
            return Err(DeskError::Invalid(format!(
                "{} sessions run on its own sign-in here",
                r.engine.title()
            )));
        }
        if let Some(to) = to {
            self.account_for(r.engine, Some(Some(to)), RunsOn::default())?;
        }
        if r.terminal_id.is_some() || r.origin == crate::model::Origin::External {
            return Err(DeskError::Conflict(
                "this session runs in a terminal of its own: start it again there, or sign in \
                 there with /login"
                    .into(),
            ));
        }
        // What a yes with it is for, as it was asked: who the CLI is signed
        // in as may change while the rest is looked at.
        let of = Self::yes_is_for(&self.0.state.lock(), id, to);
        self.hear_model(id, Some(to)).await;
        // Never onto a login that can't serve: probed first. Staying on its
        // own, its sign-in is still read.
        let mut kept = None;
        if r.account != to {
            // Nor, but for their own yes, onto one held for its model.
            let held = Self::held_from(&self.0.state.lock(), id, r.engine, to);
            let over = held.as_ref().map(ModelHold::bars_until);
            if let Some(hold) = held.filter(|_| may != MayCost::PersonSaidYes) {
                return Err(self.at_limit_said(to, &Bar::Model(hold)));
            }
            let theirs = by
                .as_ref()
                .is_some_and(|by| by.party.kind == PartyKind::You);
            let persons = !theirs
                && r.engine == Engine::Claude
                && Self::persons_to_move(&self.0.state.lock(), id, to);
            if persons {
                return Err(self.at_limit_said(to, &Bar::MayCharge));
            }
            kept = self.verify_move(by.as_ref(), r.engine, to, may).await?;
            kept = kept.max(over);
        } else {
            if let Some(to) = to {
                let a = self.account(to)?;
                self.read_token(&a).await?;
            }
            // Going on where it stopped takes their yes as a move there does.
            if may == MayCost::PersonSaidYes && r.engine == Engine::Claude {
                // For as long as what it runs on is held: not what its login
                // is held for, where that is another sign-in by now.
                let (elsewhere, side) = {
                    let st = self.0.state.lock();
                    let elsewhere = Self::runs_elsewhere(&st, id);
                    (elsewhere, elsewhere.then(|| Self::side_of_session(&st, id)))
                };
                if let Some(side) = side.unwrap_or(Some(to)) {
                    if let Some(full) = self.limit_on(side) {
                        kept = self.past_limit(side, full, may).await?;
                    }
                }
                let st = self.0.state.lock();
                let held = [
                    Self::held_from(&st, id, r.engine, to).filter(|_| !elsewhere),
                    Self::held_where_it_runs(&st, id),
                ];
                let until = held.iter().flatten().map(ModelHold::bars_until).max();
                kept = kept.max(until);
            }
        }
        let tried = {
            let mut st = self.0.state.lock();
            // Not enough to go on where it runs: nothing is kept, and a yes
            // from before stands.
            if may == MayCost::PersonSaidYes && r.account == to {
                if let Some(held) = Self::other_held(&st, id, Utc::now()) {
                    drop(st);
                    return Err(self.restart_first(id, held));
                }
            }
            let still = Self::yes_is_for(&st, id, to) == of;
            // One given while that wasn't known is over once it is.
            match kept.filter(|_| still || of.is_some()) {
                Some(until) => st.kept_at_limit.insert(id, Yes { of, until }),
                None => st.kept_at_limit.remove(&id),
            };
            st.older_moves.remove(&id);
            st.waiting_told.remove(&id);
            if may == MayCost::OlderApp && Self::bars_landing(&st, id, r.engine, to).is_some() {
                st.older_moves.insert(id, to);
            }
            st.switches.insert(id, to);
            // Said to be by whoever asked for it, when it is carried out.
            match &by {
                Some(by) => st.switch_by.insert(id, by.clone()),
                None => st.switch_by.remove(&id),
            };
            let runs = Self::runs_on(&st, id);
            may == MayCost::PersonSaidYes
                && r.engine == Engine::Claude
                && still
                && Self::yes_ends_holds(&st, id, to)
                && Self::try_held_model(&mut st, runs, to)
        };
        if tried {
            self.keep_standing();
            self.announce_accounts();
            self.held_words_go();
        } else if kept.is_some() {
            // No hold ended: it alone is held no longer.
            self.tell_model_held(Some(id));
        }
        self.drive_switch(id, by).await
    }

    /// Carries out the switch a session waits on, unless one is already
    /// being carried out (that one takes the latest when it is done).
    pub(super) async fn drive_switch(
        &self,
        id: Uuid,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        if !self.0.state.lock().switching.insert(id) {
            let view = self.view(id)?;
            self.announce(DeskEvent::Session {
                session: Box::new(view.clone()),
            });
            return Ok(view);
        }
        let result = self.drive_switch_now(id, by).await;
        self.0.state.lock().switching.remove(&id);
        self.held_words_go_to(id);
        result
    }

    /// Whether `r`'s last turn stopped on its login: on its plan's limit, or
    /// turned away, so it can't go on there. As its CLI said when the turn
    /// ended; one that ended before this hub took the session on is read
    /// from the error Claude Code marked in its transcript. Never from the
    /// words of a reply.
    async fn stopped_on_its_login(&self, r: &SessionRecord) -> bool {
        let stops = |f: &crate::limit::TurnFailure| f.limit().is_some() || f.refused();
        {
            let st = self.0.state.lock();
            if let Some(f) = st.turn_failures.get(&r.id) {
                return stops(f);
            }
            // A turn ended here and its CLI reported no failure (Claude Code
            // does from 2.1.78): it didn't stop on its login.
            if st.live.get(&r.id).is_some_and(|l| l.ends > 0) {
                return false;
            }
        }
        let Some(path) = r.transcript.clone().filter(|_| r.engine == Engine::Claude) else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            crate::transcript::read_tail(std::path::Path::new(&path))
                .ok()
                .and_then(|t| t.failure)
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|f| stops(&f))
    }

    async fn drive_switch_now(&self, id: Uuid, by: Option<By>) -> Result<SessionView, DeskError> {
        // Whoever asked for it, when it waited; Desk itself, never the
        // person, when no one did.
        let mut asked = by;
        loop {
            // Read each time: a switch asked for while one ran is its
            // asker's.
            let given = asked.take();
            // Nobody waits on an answer to it: what comes of it is told.
            let waited = given.is_none();
            let by = given
                .or_else(|| self.0.state.lock().switch_by.get(&id).cloned())
                .unwrap_or_else(|| By::desk("it moves to another account"));
            let Some(to) = self.0.state.lock().switches.get(&id).copied() else {
                return self.view(id);
            };
            let limited = self.stopped_on_its_login(&self.record(id)?).await;
            let r = self.record(id)?;
            let (live, running, kept_cut_off) = {
                let st = self.0.state.lock();
                let live = st.live.contains_key(&id);
                // Work it started that still runs (CI watchers, sub-agents).
                let running = st.live.get(&id).map_or(0, |l| l.background.count());
                // What it stopped, kept to be said as it carries on.
                let kept_cut_off = st.cut_off.contains_key(&id);
                (live, running, kept_cut_off)
            };
            let hit_limit = limited && matches!(r.state, SessionState::Done | SessionState::Idle);
            // Its process still runs in the holder though this hub lost
            // hold of it, so no hook says when its turn ends: it moves now,
            // in place, even to the login its record names when that one
            // stopped it.
            let held = !live && (r.account != to || limited) && self.held_untaken(id).await;
            if r.account == to && !hit_limit && !held {
                Self::forget_switch(&mut self.0.state.lock(), id);
                return self.view(id);
            }
            let when = match (held, r.state) {
                (true, SessionState::Closed) => SwitchWhen::NextStart,
                (true, _) if limited => SwitchWhen::NowWithContinue,
                (true, _) => SwitchWhen::Now,
                (false, state) => match accounts::switch_when(state, live, hit_limit) {
                    // A restart now would stop what it left running: it
                    // moves once that ends. On the old account's limit it
                    // can't go on, so it moves now, told what was stopped.
                    SwitchWhen::Now if running > 0 => SwitchWhen::AfterTurn,
                    when => when,
                },
            };
            if when == SwitchWhen::AfterTurn {
                let view = self.view(id)?;
                self.announce(DeskEvent::Session {
                    session: Box::new(view.clone()),
                });
                return Ok(view);
            }
            // Read again just before it is stopped: a sign-in gone since it
            // was asked for leaves it where it is.
            if let Some(to) = to {
                let read = match self.account(to) {
                    Ok(a) => self.read_token(&a).await.map(drop),
                    Err(e) => Err(e),
                };
                if let Err(e) = read {
                    let why = format!(
                        "Desk couldn't use {}'s sign-in",
                        Self::login_called(&self.0.state.lock(), Some(to))
                    );
                    if self.didnt_land(id, &r, Some(to), &why, waited).await {
                        continue;
                    }
                    return Err(e);
                }
            }
            // Before its limit is looked at: refused by the start itself, a
            // move that waited would be told to no one.
            let words = match when {
                SwitchWhen::NowWithContinue => by.clone().in_desks_words(),
                _ => by.clone(),
            };
            self.own_read_first(Some(&words), r.engine, to).await;
            self.hear_model(id, Some(to)).await;
            let from = r.account;
            // Why Desk moved it, when it did: told as it goes on.
            let landing = {
                let mut st = self.0.state.lock();
                // Its limit is looked at again as the move is made: it may
                // have filled up while the move waited.
                match Self::bars_landing(&st, id, r.engine, to) {
                    Some(bar) => Err(bar),
                    // Only Desk's own move to where it now goes.
                    None => Ok(Self::forget_switch(&mut st, id)
                        .filter(|(for_to, _)| *for_to == to)
                        .map(|(_, note)| note)),
                }
            };
            let note = match landing {
                Ok(note) => note,
                Err(bar) => {
                    let refused = match self.goes_on_elsewhere(id, &r, to, &bar) {
                        Some(why) => why,
                        None => self.at_limit_said(to, &bar),
                    };
                    let why = self.bar_said(to, &bar);
                    if self.didnt_land(id, &r, to, &why, waited).await {
                        continue;
                    }
                    return Err(refused);
                }
            };
            self.change(id, |r, _| r.account = to);
            let restarted = match when {
                SwitchWhen::NextStart | SwitchWhen::AfterTurn => None,
                SwitchWhen::Now => Some(self.restart(id, None, by.clone()).await),
                SwitchWhen::NowWithContinue => {
                    let prompt = match note {
                        // What it ran is named first, when Desk knew of it
                        // ([`crate::background::CutOff`]).
                        Some(note) if running > 0 || kept_cut_off => {
                            format!("{note} Carry on.")
                        }
                        Some(note) => format!(
                            "{note} Anything you had running in the background (subagents, \
                             shells) stopped: check what each was doing, restart what you \
                             still need, then carry on."
                        ),
                        None => accounts::CONTINUE.into(),
                    };
                    let by = by.clone().in_desks_words();
                    Some(self.restart(id, Some(prompt), by).await)
                }
            };
            // Not started on it: it is left on the login it was on before.
            if let Some(Err(e)) = restarted {
                self.change(id, |r, _| {
                    if r.account == to {
                        r.account = from;
                    }
                });
                return Err(e);
            }
            {
                // A removed account's name is kept only while something is on it.
                let mut st = self.0.state.lock();
                if let Some(from) = from {
                    let still = st.records.values().any(|r| r.account == Some(from))
                        || st.sign_in_problems.contains_key(&from);
                    if !still {
                        st.removed_names.remove(&from);
                    }
                }
            }
            if restarted.is_none() {
                return self.view(id);
            }
            // A switch asked for while it restarted: carried out next.
        }
    }

    /// Why session `r` can't go on where it stopped, when `bar` keeps it off
    /// what it would be started on: another sign-in than it runs on, by now.
    /// No yes was asked for that one, and none can be before it runs there,
    /// so the app isn't told to ask.
    fn goes_on_elsewhere(
        &self,
        id: Uuid,
        r: &SessionRecord,
        to: Option<Uuid>,
        bar: &Bar,
    ) -> Option<DeskError> {
        let (on, unsure) = {
            let st = self.0.state.lock();
            if r.account != to || !Self::runs_elsewhere(&st, id) {
                return None;
            }
            let on = Self::on_login(&st, to);
            let unsure = on == On::Unread || Self::on_session(&st, id) == On::Unread;
            (on, unsure)
        };
        if unsure {
            return Some(DeskError::Conflict(format!(
                "{}. Desk can't tell whether that is the sign-in this session last ran on, and \
                 going on would start it there, where a turn may be charged as extra usage. \
                 Nothing was stopped. Restart the session first: you can then choose to go on",
                opening(&self.bar_said_on(&on, bar))
            )));
        }
        Some(DeskError::Conflict(format!(
            "{}. This session last ran on another sign-in, and going on would start it on that \
             login, where a turn may be charged as extra usage. A yes to the sign-in it ran on \
             doesn't cover that, so nothing was stopped. Restart the session first: it then runs \
             on that login, and you can choose to go on",
            opening(&self.bar_said_on(&on, bar))
        )))
    }

    /// Session `id`'s switch is over: what it was to be told of it, and for
    /// a move to which login.
    fn forget_switch(st: &mut super::State, id: Uuid) -> Option<(Option<Uuid>, String)> {
        st.switches.remove(&id);
        st.switch_by.remove(&id);
        st.older_moves.remove(&id);
        st.waiting_told.remove(&id);
        st.switch_notes.remove(&id)
    }

    /// Session `r` couldn't be carried over to `to` as its switch was made:
    /// it is left where it is, and the needs are looked at again, so that
    /// Desk moves it on if its own login can't serve. That never comes back
    /// to `to`: a login full, or whose sign-in couldn't be read, is offered
    /// to no move until it is heard to be otherwise.
    ///
    /// One whose own login was removed has none to be left on, and no need
    /// says so: it goes to another with room (true: carry that out), or its
    /// switch waits for the next change of the logins
    /// ([`Self::drive_off_removed`]). True too when another switch was asked
    /// for meanwhile.
    ///
    /// The person is told `why` once: of a session that waits so, and of a
    /// move of their own that `waited` and is dropped.
    async fn didnt_land(
        &self,
        id: Uuid,
        r: &crate::model::SessionRecord,
        to: Option<Uuid>,
        why: &str,
        waited: bool,
    ) -> bool {
        let label = self
            .view(id)
            .map_or_else(|_| "a session".to_string(), |v| v.label().to_string());
        let (removed, asked_since) = {
            let st = self.0.state.lock();
            (Self::on_removed(&st, r), st.switches.get(&id) != Some(&to))
        };
        if asked_since {
            return true;
        }
        if removed {
            if r.engine != Engine::Claude {
                return false;
            }
            let other = self.room_instead(id).await;
            {
                let mut st = self.0.state.lock();
                // Unless another was asked for meanwhile.
                if st.switches.get(&id) != Some(&to) {
                    return true;
                }
                if other.is_some() {
                    st.switches.insert(id, other);
                    return true;
                }
                if !st.waiting_told.insert(id) {
                    return false;
                }
            }
            self.tell_not_moved(
                id,
                to,
                format!(
                    "{label} still runs on a login that was removed: {why}, and no other has \
                     room. Desk moves it once one does."
                ),
            );
            return false;
        }
        let (theirs, on) = {
            let mut st = self.0.state.lock();
            let theirs = waited
                && st
                    .switch_by
                    .get(&id)
                    .is_some_and(|by| by.party.kind == crate::crew::PartyKind::You);
            Self::forget_switch(&mut st, id);
            (theirs, Self::login_called(&st, r.account))
        };
        if theirs {
            let text = format!("{label} wasn't moved as you asked: {why}, so it stayed on {on}.");
            self.tell_not_moved(id, to, text);
        }
        if let Ok(view) = self.view(id) {
            self.announce(DeskEvent::Session {
                session: Box::new(view),
            });
        }
        let desk = self.clone();
        tokio::spawn(async move { desk.accounts_moved().await });
        false
    }

    /// Whether the account session `r` runs on was removed.
    fn on_removed(st: &super::State, r: &crate::model::SessionRecord) -> bool {
        r.account
            .is_some_and(|on| !st.accounts.iter().any(|a| a.id == on))
    }

    /// Carries out the switches still waiting of sessions whose account was
    /// removed, their turns over: no login could take them until now.
    fn drive_off_removed(&self) {
        let waiting: Vec<Uuid> = {
            let st = self.0.state.lock();
            st.switches
                .keys()
                .filter_map(|id| st.records.get(id))
                .filter(|r| {
                    Self::on_removed(&st, r)
                        && !matches!(
                            r.state,
                            SessionState::Starting | SessionState::Working | SessionState::Blocked
                        )
                })
                .map(|r| r.id)
                .collect()
        };
        for id in waiting {
            self.drive_waiting_switch(id);
        }
    }

    /// The first Claude account a move may go to now, the default before the
    /// rest and one well under its plan before one nearly full, `besides`
    /// apart, of those that `takes` what moves.
    pub(super) fn first_with_room(
        st: &super::State,
        besides: Option<Uuid>,
        takes: impl Fn(Option<Uuid>) -> bool,
    ) -> Option<Uuid> {
        let room: Vec<Option<Uuid>> = Self::logins_with_room(st, besides, takes)
            .into_iter()
            .map(Some)
            .collect();
        let used = Self::plans_used(&Self::effective_standing(st), Utc::now());
        accounts::with_headroom(&room, &used).flatten()
    }

    /// The Claude accounts a move may go to now, the default first, `besides`
    /// apart, of those that `takes` what moves.
    pub(super) fn logins_with_room(
        st: &super::State,
        besides: Option<Uuid>,
        takes: impl Fn(Option<Uuid>) -> bool,
    ) -> Vec<Uuid> {
        let now = Utc::now();
        let mut ordered: Vec<&accounts::Account> = st
            .accounts
            .iter()
            .filter(|a| a.engine == Engine::Claude)
            .collect();
        ordered.sort_by_key(|a| !a.is_default);
        ordered
            .into_iter()
            .filter(|a| {
                Some(a.id) != besides
                    && st.signed_in_accounts.contains(&a.id)
                    && !st.sign_in_problems.contains_key(&a.id)
                    && !Self::refused_now(st, a.id, now)
                    && !Self::unchecked_now(st, Some(a.id))
                    && Self::standing_of(st, Some(a.id)).held(now).is_none()
                    && takes(Some(a.id))
            })
            .map(|a| a.id)
            .collect()
    }
}

/// Where the needs the person put off are kept.
pub(super) const PUT_OFF: &str = "accounts.putOff";
/// Where the refusals the person was told of are kept ([`Told`]).
pub(super) const REFUSED_TOLD: &str = "accounts.refusedTold";

/// A turned-away account's refusal as the person was told of it: why, and
/// when it was found (its need's id). Kept until a call on the account
/// serves again or it is signed in again or removed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Told {
    pub reason: String,
    pub at: chrono::DateTime<Utc>,
}
/// The start of the id of the need that asks which account a sign-in is.
const WHICH_SIGN_IN: &str = "which-sign-in:";

/// Where the person's "switch automatically" choice is kept.
pub(super) const AUTO_SWITCH: &str = "accounts.autoSwitch";
/// Where each account's standing and the moves off a full one are kept, so
/// "full until 9am" and "switch back?" outlive a restart.
pub(super) const STANDING: &str = "accounts.standing";

/// Each credential's standing, the moves off full ones, and the stops each
/// session marked, as kept: never merged ([`super::identities::Raw`]).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct KeptStanding {
    /// Each account's, by its id. An `own` entry an earlier Desk kept here
    /// can't be told whose it was, so it is dropped.
    pub standing: std::collections::BTreeMap<String, accounts::Standing>,
    /// The CLI sign-in's, by the identity it was signed in as.
    pub own: std::collections::BTreeMap<String, accounts::Standing>,
    pub moves: Vec<super::identities::RawMove>,
    pub marks: Vec<(Uuid, super::LimitMark)>,
    /// Who wrote each credential's standing as it is.
    pub by: Vec<(super::identities::Raw, super::identities::WrittenBy)>,
}

type KeptState = (
    std::collections::HashMap<Option<Uuid>, accounts::Standing>,
    std::collections::HashMap<String, accounts::Standing>,
    Vec<super::identities::RawMove>,
    std::collections::HashMap<Uuid, super::LimitMark>,
    std::collections::HashMap<super::identities::Raw, super::identities::WrittenBy>,
);

impl KeptStanding {
    pub(super) fn of(st: &super::State) -> Self {
        Self {
            standing: st
                .standing
                .iter()
                .filter_map(|(side, s)| Some((side.as_ref()?.to_string(), s.clone())))
                .collect(),
            own: st
                .own_standing
                .iter()
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect(),
            moves: st.moved_off.clone(),
            marks: st
                .limit_marks
                .iter()
                .map(|(id, m)| (*id, m.clone()))
                .collect(),
            by: st
                .written_by
                .iter()
                .map(|(r, b)| (r.clone(), b.clone()))
                .collect(),
        }
    }

    /// As the state keeps it: entries whose key doesn't read are dropped.
    pub(super) fn into_state(self) -> KeptState {
        let standing = self
            .standing
            .into_iter()
            .filter_map(|(k, s)| Uuid::parse_str(&k).ok().map(|id| (Some(id), s)))
            .collect();
        (
            standing,
            self.own.into_iter().collect(),
            self.moves,
            self.marks.into_iter().collect(),
            self.by.into_iter().collect(),
        )
    }
}

impl Desk {
    /// Writes each account's standing and the moves off full ones, when
    /// they changed since last written.
    pub(super) fn keep_standing(&self) {
        if !self.standing_changed() {
            return;
        }
        let desk = self.clone();
        tokio::spawn(async move { desk.write_standing().await });
    }

    /// Notes each account's standing as what [`Self::write_standing`] writes
    /// next. Whether it changed since last noted.
    pub(super) fn standing_changed(&self) -> bool {
        let kept = KeptStanding::of(&self.0.state.lock());
        let mut last = self.0.standing_kept.lock();
        if last.as_ref() == Some(&kept) {
            return false;
        }
        *last = Some(kept);
        true
    }

    /// Writes each account's standing as last noted, one write at a time.
    /// Whether it is written.
    pub(super) async fn write_standing(&self) -> bool {
        let _one = self.0.standing_writes.lock().await;
        // The newest, whichever change asked for this write.
        let kept = self.0.standing_kept.lock().clone();
        let value = match serde_json::to_value(&kept) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't write accounts' standing");
                return false;
            }
        };
        if let Err(e) = self.0.store.put_state(STANDING, &value).await {
            tracing::warn!(error = %format!("{e:#}"), "couldn't keep accounts' standing");
            return false;
        }
        true
    }
}

/// Each sign-in problem as a Floor need.
fn sign_in_needs(st: &super::State) -> Vec<accounts::AccountNeed> {
    st.sign_in_problems
        .iter()
        .filter_map(|(id, problem)| {
            let name = st
                .accounts
                .iter()
                .find(|a| a.id == *id)
                .map(|a| a.name.clone())
                .or_else(|| st.removed_names.get(id).cloned())?;
            Some(accounts::AccountNeed::SignIn {
                id: format!("sign-in:{}", id.simple()),
                engine: Engine::Claude,
                account: accounts::Side {
                    id: Some(*id),
                    name,
                },
                problem: *problem,
            })
        })
        .collect()
}

/// Each account the provider turned away, once per refusal: who it is,
/// why, and the account Desk uses meanwhile (the first, the default first,
/// signed in and neither turned away nor full).
fn refused_needs(st: &super::State) -> Vec<accounts::AccountNeed> {
    let mut out: Vec<accounts::AccountNeed> = st
        .refused
        .iter()
        .filter_map(|(id, refused)| {
            let account = st.accounts.iter().find(|a| a.id == *id)?;
            // One held for no model first: it takes every session. Else one
            // that takes some of them.
            let open = |to| Desk::model_barred(st, to, RunsOn::default()).is_none();
            let takes_some = |to| {
                let on = Desk::moving_off(st, Engine::Claude, Some(*id));
                on.iter()
                    .any(|s| Desk::held_from(st, *s, Engine::Claude, to).is_none())
            };
            let using = Desk::first_with_room(st, Some(*id), open)
                .or_else(|| Desk::first_with_room(st, Some(*id), takes_some))
                .and_then(|to| st.accounts.iter().find(|a| a.id == to))
                .map(|a| accounts::Side {
                    id: Some(a.id),
                    name: a.name.clone(),
                });
            let who = st.links.get(id).and_then(|l| {
                st.profiles
                    .get(&l.identity.key)
                    .and_then(crate::engine::ClaudeProfile::who)
                    .or_else(|| l.identity.email.clone())
            });
            Some(accounts::AccountNeed::Refused {
                id: format!("refused:{}:{}", id.simple(), refused.at.timestamp()),
                engine: Engine::Claude,
                account: accounts::Side {
                    id: Some(*id),
                    name: account.name.clone(),
                },
                who,
                reason: refused.reason.clone(),
                using,
            })
        })
        .collect();
    out.sort_by(|a, b| a.id().cmp(b.id()));
    out
}

/// Which sessions on a login a move of them all takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taking {
    /// Every one: the person's Switch all.
    All,
    /// Those Desk moves by itself ([`Desk::moving_off`]): not one the person
    /// chose to leave there, nor one already on its way elsewhere.
    MovingOff,
}

/// What moving every session off an account did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchedAll {
    /// Restarted on the new account now.
    pub now: Vec<Uuid>,
    /// Restarted once their turn ends.
    pub after_turn: Vec<Uuid>,
    /// Not running: on the new account at their next start.
    pub next_start: Vec<Uuid>,
    /// Running in a terminal of their own: to be started again there.
    pub in_terminals: Vec<Uuid>,
}

impl Desk {
    /// The account needs the Floor shows, less those the person put off.
    pub fn account_needs(&self) -> Vec<accounts::AccountNeed> {
        self.needs_with(false)
    }

    /// The needs, those the person put off too when `put_off`: read in one
    /// go, never by emptying what they put off for a while.
    fn needs_with(&self, put_off: bool) -> Vec<accounts::AccountNeed> {
        let own_on_plan = self.sign_ins().of(Engine::Claude).on_plan();
        let st = self.0.state.lock();
        // The CLI's own sign-in, known to be one of the accounts, is that
        // account: never one more side.
        let own_signed_in = own_on_plan && Self::own_account(&st).is_none();
        let standing = Self::effective_standing(&st);
        let moved_off = Self::effective_moves(&st);
        let mut on: std::collections::HashMap<Option<Uuid>, Vec<Uuid>> = Default::default();
        for r in st
            .records
            .values()
            .filter(|r| r.engine == Engine::Claude && st.live.contains_key(&r.id))
        {
            // A session still on a sign-in the CLI no longer has counts for
            // nobody now.
            if let Some(side) = Self::side_of_session(&st, r.id) {
                on.entry(side).or_default().push(r.id);
            }
        }
        let now = Utc::now();
        let used = Self::plans_used(&standing, now);
        let held = |side: Option<Uuid>| {
            standing
                .get(&side)
                .is_some_and(|s| s.model_bars(now).next().is_some())
        };
        // What moves may go to: the logins held for a model too, or not.
        let needs_of = |held_too: bool| {
            accounts::needs(
                Engine::Claude,
                &st.accounts,
                &standing,
                &on,
                &moved_off,
                own_signed_in,
                // A move goes to the CLI's own sign-in unless its probe
                // didn't answer lately; what runs on it is moved off all the
                // same.
                own_signed_in && !Self::unchecked_now(&st, None) && (held_too || !held(None)),
                // Never onto one the provider turns away until it is
                // re-checked.
                &st.signed_in_accounts
                    .iter()
                    .filter(|id| !st.sign_in_problems.contains_key(id))
                    .filter(|id| !Self::refused_now(&st, **id, now))
                    // Nor, for a while, onto one whose probe didn't answer.
                    .filter(|id| !Self::unchecked_now(&st, Some(**id)))
                    .filter(|id| held_too || !held(Some(**id)))
                    .copied()
                    .collect(),
                &used,
                now,
            )
        };
        // One held for no model first: it takes every session. Where only
        // held ones have room, the sessions known to run another model go.
        let needs = needs_of(false);
        let needs = match standing.keys().any(|side| held(*side)) {
            true => Self::with_held(&st, needs, needs_of(true)),
            false => needs,
        };
        // Those the person moved there knowing it is at its limit stay.
        let needs = needs
            .into_iter()
            .filter_map(|mut n| {
                if let accounts::AccountNeed::Limit { sessions, .. } = &mut n {
                    sessions.retain(|id| !Self::kept_at_limit(&st, *id, now));
                    if sessions.is_empty() {
                        return None;
                    }
                }
                Some(n)
            })
            .collect();
        let needs = Self::ask_which_sign_in(&st, own_on_plan, needs);
        let mut seen = std::collections::HashSet::new();
        needs
            .into_iter()
            .chain(Self::in_terminal_needs(&st))
            .chain(sign_in_needs(&st))
            .chain(refused_needs(&st))
            .filter(|n| put_off || !st.put_off.contains(n.id()))
            // One of each, whatever raised it twice.
            .filter(|n| seen.insert(n.id().to_string()))
            .collect()
    }

    /// `needs`, asked with the logins held for a model left out, and what
    /// `loose`, asked with them, adds: a move to one of them, of the sessions
    /// known to run another model alone. With none left to move there, what
    /// `needs` says stands.
    fn with_held(
        st: &super::State,
        needs: Vec<accounts::AccountNeed>,
        loose: Vec<accounts::AccountNeed>,
    ) -> Vec<accounts::AccountNeed> {
        use accounts::AccountNeed as N;
        let moves_off = |n: &N| match n {
            N::Limit { from, .. } => Some(from.id),
            _ => None,
        };
        let known: Vec<String> = needs.iter().map(|n| n.id().to_string()).collect();
        let off: Vec<Option<Uuid>> = needs.iter().filter_map(moves_off).collect();
        let added: Vec<N> = loose
            .into_iter()
            .filter(|n| !known.iter().any(|id| id == n.id()))
            .filter(|n| moves_off(n).is_none_or(|from| !off.contains(&from)))
            .filter_map(|mut n| {
                let (engine, to, sessions) = match &mut n {
                    N::Limit {
                        engine,
                        to,
                        sessions,
                        ..
                    } => (*engine, to.id, sessions),
                    N::Reset {
                        engine,
                        account,
                        sessions,
                        ..
                    } => (*engine, account.id, sessions),
                    _ => return None,
                };
                sessions.retain(|id| Self::held_from(st, *id, engine, to).is_none());
                (!sessions.is_empty()).then_some(n)
            })
            .collect();
        let moves = added.iter().any(|n| moves_off(n).is_some());
        needs
            .into_iter()
            .filter(|n| !(moves && matches!(n, N::AllFull { .. })))
            .chain(added)
            .collect()
    }

    /// While which account this computer's sign-in is isn't known, Desk
    /// asks; a need that would switch to or from it is that question
    /// instead: never a guess behind a switch.
    fn ask_which_sign_in(
        st: &super::State,
        own_on_plan: bool,
        needs: Vec<accounts::AccountNeed>,
    ) -> Vec<accounts::AccountNeed> {
        use accounts::AccountNeed as N;
        let has_accounts = st.accounts.iter().any(|a| a.engine == Engine::Claude);
        let Some(own) = st.own_identity.as_ref() else {
            return needs;
        };
        // Answered already: one of them, or (kept) none of them.
        if !own_on_plan || !has_accounts || Self::own_account(st).is_some() || Self::own_is_none(st)
        {
            return needs;
        }
        let on_own = |n: &N| match n {
            N::Limit { from, to, .. } => from.id.is_none() || to.id.is_none(),
            N::Reset { account, from, .. } => account.id.is_none() || from.id.is_none(),
            _ => false,
        };
        // Asked whenever it isn't known, not only once a switch depends on
        // it: until then its plan is a card of its own, beside the account
        // it is, and no reading can tell them apart (they reset on the hour
        // now).
        let mut kept: Vec<N> = needs.into_iter().filter(|n| !on_own(n)).collect();
        kept.insert(
            0,
            N::WhichSignIn {
                // Per sign-in: "Not now" for this one is never for the next.
                id: format!("which-sign-in:{}", own.key),
                engine: Engine::Claude,
                email: own.email.clone(),
            },
        );
        kept
    }

    /// A Claude Code session in a terminal Desk can't restart (the person's
    /// own, or one of Desk's grids) on a full plan: its own need.
    fn in_terminal_needs(st: &super::State) -> Vec<accounts::AccountNeed> {
        let now = Utc::now();
        let mut out: Vec<accounts::AccountNeed> = st
            .records
            .values()
            .filter(|r| r.engine == Engine::Claude)
            // Running: in the person's own terminal (as last seen), or in one
            // of Desk's grids while its process is.
            .filter(|r| match (r.origin, r.terminal_id) {
                (crate::model::Origin::External, _) => !matches!(
                    r.state,
                    SessionState::Stopped | SessionState::Closed | SessionState::Interrupted
                ),
                (_, Some(_)) => st.live.contains_key(&r.id),
                (_, None) => false,
            })
            .filter_map(|r| {
                let side = Self::side_of_session(st, r.id)?;
                let resets_at = Self::standing_of(st, side).full(now)?;
                Some(accounts::AccountNeed::InTerminal {
                    id: format!("terminal:{}", r.id.simple()),
                    engine: Engine::Claude,
                    session: r.id,
                    name: r.display_name.clone().unwrap_or_else(|| r.name.clone()),
                    account: accounts::Side::of(&st.accounts, side),
                    resets_at,
                })
            })
            .collect();
        out.sort_by(|a, b| a.id().cmp(b.id()));
        out
    }

    /// What the person's other computers know of their accounts' plans
    /// (Desk passes it on): kept where it is newer than this hub's, by the
    /// account of the same identity, else of the same name. A machine with
    /// copied accounts so never starts a session on one known to be full.
    pub async fn learn_standing(
        &self,
        elsewhere: Vec<accounts::StandingElsewhere>,
        sent_at: Option<chrono::DateTime<Utc>>,
    ) -> usize {
        let now = Utc::now();
        // The sender's clock, as far from this one as its sending time is
        // (a few seconds' difference is the trip, not the clock).
        let skew = sent_at
            .map(|sent| now - sent)
            .filter(|d| d.num_seconds().abs() >= 5)
            .unwrap_or_else(chrono::Duration::zero);
        let learnt = {
            let mut st = self.0.state.lock();
            let mut learnt = 0;
            for e in elsewhere {
                let Some(standing) = e.standing.as_seen(skew, now) else {
                    tracing::info!(account = %e.name.trim(), "standing from another computer refused: its times can't be right");
                    continue;
                };
                let mine = |a: &&Account| {
                    a.engine == e.engine && a.name.trim().eq_ignore_ascii_case(e.name.trim())
                };
                let by_identity = e
                    .identity
                    .as_deref()
                    .and_then(|key| Self::account_of_identity(&st, key));
                let by_name = st.accounts.iter().find(mine).map(|a| a.id);
                // By identity when both know it; never onto an account known
                // as another; else by name, as Desk copies them.
                let id = match (by_identity, e.identity.as_deref(), by_name) {
                    (Some(id), _, _) => Some(id),
                    (None, Some(key), Some(id)) => st
                        .links
                        .get(&id)
                        .is_none_or(|l| l.identity.key == key)
                        .then_some(id),
                    (None, None, Some(id)) => Some(id),
                    (None, _, None) => None,
                };
                let Some(id) = id else {
                    continue;
                };
                let s = st.standing.entry(Some(id)).or_default();
                let before = (s.read_at, s.hit_at);
                if s.learn(&standing) {
                    // Another computer's: none of this one's sessions wrote it.
                    let after = (s.read_at, s.hit_at);
                    let raw = super::identities::Raw::Account(id);
                    if after.0 != before.0 {
                        Self::wrote_read(&mut st, &raw, super::identities::Writer::Elsewhere);
                    }
                    if after.1 != before.1 {
                        Self::wrote_hit(&mut st, &raw, super::identities::Writer::Elsewhere);
                    }
                    learnt += 1;
                }
            }
            learnt
        };
        if learnt > 0 {
            tracing::info!(
                learnt,
                "accounts' standing learnt from another of the person's computers"
            );
            self.accounts_moved().await;
        }
        learnt
    }

    /// Whether Desk moves sessions off an account at its limit by itself.
    pub fn auto_switch(&self) -> bool {
        self.0.state.lock().auto_switch
    }

    pub async fn set_auto_switch(&self, on: bool) -> Result<(), DeskError> {
        self.0
            .store
            .put_state(AUTO_SWITCH, &serde_json::json!(on))
            .await
            .map_err(DeskError::Internal)?;
        self.0.state.lock().auto_switch = on;
        self.accounts_moved().await;
        Ok(())
    }

    /// Puts a need off until what it says changes.
    pub fn put_off(&self, need: &str) {
        self.0.state.lock().put_off.insert(need.to_string());
        self.keep_put_off();
        self.announce_accounts();
    }

    /// Writes what the person put off, so "Not now" outlives a restart.
    fn keep_put_off(&self) {
        let ids: Vec<String> = self.0.state.lock().put_off.iter().cloned().collect();
        self.keep_state(PUT_OFF, serde_json::json!(ids));
    }

    /// Writes the refusals the person was told of.
    fn keep_refused_told(&self) {
        let told = serde_json::to_value(&self.0.state.lock().refused_told).unwrap_or_default();
        self.keep_state(REFUSED_TOLD, told);
    }

    /// `account`'s refusal is over (it served, or was signed in again or
    /// removed): another is news again.
    pub(super) fn forget_told(&self, account: Uuid) {
        if self.0.state.lock().refused_told.remove(&account).is_some() {
            self.keep_refused_told();
        }
    }

    /// What a session on `account` reported of its plan's windows.
    pub(super) fn plan_read(
        &self,
        raw: &super::identities::Raw,
        windows: Vec<crate::usage::LimitWindow>,
        at: chrono::DateTime<Utc>,
        by: super::identities::Writer,
    ) {
        if windows.is_empty() {
            return;
        }
        {
            let mut st = self.0.state.lock();
            let s = Self::standing_mut(&mut st, raw);
            s.windows = windows;
            s.read_at = Some(at);
            Self::wrote_read(&mut st, raw, by);
        }
        // Kept here: a Desk with no accounts has no moves to keep it after.
        self.keep_standing();
        let desk = self.clone();
        tokio::spawn(async move { desk.accounts_moved().await });
    }

    /// The accounts' needs may have changed: what was put off and no longer
    /// stands is forgotten, an account at its limit is switched off when the
    /// person said so, and every Desk is told.
    pub(super) async fn accounts_moved(&self) {
        self.held_words_go();
        if self.0.opts.account_keys.is_none() {
            return;
        }
        self.drive_off_removed();
        // One at a time: two reports close together never move the same
        // sessions twice.
        let Ok(_one) = self.0.accounts_moving.try_lock() else {
            // Another is acting on the needs, maybe as they were before this
            // change: it is kept, acted on and told all the same.
            self.keep_standing();
            self.fail_over_soon();
            self.announce_accounts();
            return;
        };
        let needs = self.account_needs_all();
        let forgot = {
            let mut st = self.0.state.lock();
            let before = st.put_off.len();
            // A sign-in's question stands for that sign-in, raised or not
            // (it isn't while the CLI is still being read), until the CLI is
            // signed in as another: then it is forgotten.
            let own = st
                .own_identity
                .as_ref()
                .map(|o| format!("{WHICH_SIGN_IN}{}", o.key));
            st.put_off
                .retain(|id| match id.strip_prefix(WHICH_SIGN_IN) {
                    Some(_) => own.as_ref().is_none_or(|own| own == id),
                    None => needs.iter().any(|n| n.id() == id),
                });
            st.put_off.len() != before
        };
        if forgot {
            self.keep_put_off();
        }
        self.keep_standing();
        // Desk's own moves, as the person set it to: never theirs. Its probes
        // may take a while: never on the asker's time.
        self.fail_over_soon();
        self.announce_accounts();
    }

    /// Every need, those put off too.
    pub(super) fn account_needs_all(&self) -> Vec<accounts::AccountNeed> {
        self.needs_with(true)
    }

    /// Moves every session of `engine` on `from` to `to`, each as
    /// [`Desk::switch_account`] does. Sessions in terminals of their own are
    /// listed, to be started again there.
    pub async fn switch_all(
        &self,
        engine: Engine,
        from: Option<Uuid>,
        to: Option<Uuid>,
        by: By,
    ) -> Result<SwitchedAll, DeskError> {
        self.switch_all_as(engine, from, to, by, MayCost::No).await
    }

    /// [`Self::switch_all`], as [`Self::switch_account_as`] moves each.
    pub(crate) async fn switch_all_as(
        &self,
        engine: Engine,
        from: Option<Uuid>,
        to: Option<Uuid>,
        by: By,
        may: MayCost,
    ) -> Result<SwitchedAll, DeskError> {
        self.switch_those(engine, from, to, by, may, Taking::All)
            .await
    }

    /// [`Self::switch_all`] for Desk's own move off a login that can't
    /// serve: only the sessions that move takes ([`Self::moving_off`]).
    pub(super) async fn move_all_off(
        &self,
        engine: Engine,
        from: Option<Uuid>,
        to: Option<Uuid>,
        by: By,
    ) -> Result<SwitchedAll, DeskError> {
        self.switch_those(engine, from, to, by, MayCost::No, Taking::MovingOff)
            .await
    }

    async fn switch_those(
        &self,
        engine: Engine,
        from: Option<Uuid>,
        to: Option<Uuid>,
        by: By,
        may: MayCost,
        taking: Taking,
    ) -> Result<SwitchedAll, DeskError> {
        if from == to {
            return Err(DeskError::Invalid("they are the same account".into()));
        }
        if let Some(to) = to {
            self.account_for(engine, Some(Some(to)), RunsOn::default())?;
        }
        // It must serve before any session is stopped: probed first.
        self.verify_move(Some(&by), engine, to, may).await?;
        let (ids, full) = {
            let st = self.0.state.lock();
            let ids: Vec<(Uuid, bool, bool)> = st
                .records
                .values()
                .filter(|r| {
                    r.engine == engine
                        && Self::side_of_session(&st, r.id) == Some(from)
                        && r.state != SessionState::Closed
                })
                .map(|r| {
                    (
                        r.id,
                        r.terminal_id.is_some() || r.origin == crate::model::Origin::External,
                        st.live.contains_key(&r.id),
                    )
                })
                .collect();
            let full = Self::standing_of(&st, from).full(Utc::now()).is_some();
            (ids, full)
        };
        let mut done = SwitchedAll::default();
        let mut held = Vec::new();
        for (id, own_terminal, live) in ids {
            if own_terminal {
                done.in_terminals.push(id);
                continue;
            }
            // Asked of each as its turn comes: the person may have moved it
            // while those before it did.
            if taking == Taking::MovingOff
                && !Self::moving_to(&self.0.state.lock(), engine, from, to).contains(&id)
            {
                continue;
            }
            match self.switch_account_as(id, to, Some(by.clone()), may).await {
                Ok(v) if v.switching_to.is_some() => done.after_turn.push(id),
                Ok(_) if live => done.now.push(id),
                Ok(_) => done.next_start.push(id),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "couldn't move a session to another account");
                    held.extend(
                        Self::held_from(&self.0.state.lock(), id, engine, to).zip(Some(id)),
                    );
                }
            }
        }
        if by.party.kind == PartyKind::You {
            self.tell_held_back(to, held);
        }
        {
            let mut st = self.0.state.lock();
            // Moving back settles it; moving off a full account is kept
            // until it resets and the person is asked back.
            let st = &mut *st;
            let settled: Vec<bool> = st
                .moved_off
                .iter()
                .map(|m| {
                    m.engine == engine
                        && (Self::side_of_raw(st, &m.from) == Some(to)
                            || Self::side_of_raw(st, &m.to) == Some(from))
                })
                .collect();
            let mut at = 0;
            st.moved_off.retain(|_| {
                at += 1;
                !settled[at - 1]
            });
            if full {
                let moved = super::identities::RawMove {
                    engine,
                    from: Self::raw_of(st, from),
                    to: Self::raw_of(st, to),
                };
                if !st.moved_off.contains(&moved) {
                    st.moved_off.push(moved);
                }
            }
        }
        self.announce_accounts();
        Ok(done)
    }
}
