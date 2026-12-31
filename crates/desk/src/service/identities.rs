//! Which of the person's Claude accounts each credential is
//! ([`crate::identity`]): this computer's own CLI sign-in is one of them,
//! never one more.
//!
//! What each credential reports is kept as that credential's own
//! ([`Raw`]): an account's by its id, the CLI sign-in's by the identity it
//! was signed in as at the time. Nothing is moved or merged on write.
//! Standing, moves and needs are read through the links as they are now
//! ([`Desk::effective_standing`]), so linking or unlinking loses nothing,
//! and another sign-in's reading never stands for this one's.
//!
//! A session signed in again inside (`/login`, confirmed by Claude Code)
//! runs on the CLI's own sign-in from then on, and what it reports is that
//! sign-in's.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Desk, DeskError, State};
use crate::engine::Engine;
use crate::engine_accounts::{MovedOff, Standing};
use crate::identity::{Identity, Link, LinkedBy, Print, Prints, Verdict};
use workforce_common::model_limit::ModelHold;

/// The credential a reading, a stop on a limit or a move came from, as it
/// is kept: one of the person's accounts, or this computer's own CLI
/// sign-in as the identity it was signed in as then (`""`: Claude Code
/// didn't say).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub(crate) enum Raw {
    Account(Uuid),
    Own(String),
}

/// A move off a full plan, between the credentials as kept.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawMove {
    pub engine: Engine,
    pub from: Raw,
    pub to: Raw,
}

/// Who wrote a credential's standing: a session of this computer's, the
/// hub's own call on the account, another computer, or a report no session
/// made (a terminal's own Claude Code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub(crate) enum Writer {
    Session(Uuid),
    Pool,
    Elsewhere,
    Unattributed,
}

/// Who wrote a standing's last reading and its last stop on the limit
/// (`None`: not known, as kept before this was).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WrittenBy {
    pub read: Option<Writer>,
    pub hit: Option<Writer>,
}

/// What a session reported while its transcript was read for a `/login`
/// inside it: filed once that is known, as it came.
#[derive(Debug, Clone)]
pub(crate) enum Waiting {
    Usage(serde_json::Value, Uuid, DateTime<Utc>),
    Hit(Uuid, Option<crate::limit::LimitHit>, DateTime<Utc>),
}

/// The most a session's waiting readings are kept; its stops on the limit
/// are all kept.
pub(super) const WAITING_MAX: usize = 64;

impl Waiting {
    fn session(&self) -> Uuid {
        match self {
            Waiting::Usage(_, id, _) | Waiting::Hit(id, _, _) => *id,
        }
    }

    /// Waits in `st`: a session's readings beyond [`WAITING_MAX`] drop its
    /// oldest reading, never a stop on the limit, nor another session's.
    pub(super) fn wait(self, st: &mut State) {
        let id = self.session();
        if matches!(self, Waiting::Usage(..)) {
            let readings = st
                .scan_waiting
                .iter()
                .filter(|w| w.session() == id && matches!(w, Waiting::Usage(..)))
                .count();
            if readings >= WAITING_MAX {
                if let Some(oldest) = st
                    .scan_waiting
                    .iter()
                    .position(|w| w.session() == id && matches!(w, Waiting::Usage(..)))
                {
                    st.scan_waiting.remove(oldest);
                }
            }
        }
        st.scan_waiting.push(self);
    }
}

/// Releases a session's scan when dropped, however it ended: what waited
/// on it is filed as it is known now (on its account, unless a sign-in
/// inside was found).
pub(super) struct ScanRelease {
    desk: Desk,
    id: Uuid,
}

impl ScanRelease {
    pub(super) fn new(desk: Desk, id: Uuid) -> Self {
        Self { desk, id }
    }
}

impl Drop for ScanRelease {
    fn drop(&mut self) {
        let waiting = {
            let mut st = self.desk.0.state.lock();
            if !st.scan_pending.contains(&self.id) {
                return;
            }
            Desk::scan_released(&mut st, self.id)
        };
        self.desk.replay(waiting);
    }
}

/// What a session that turned out to run on another sign-in takes back
/// from its account: this computer's plan reading of it taken in `taken`
/// (from the `/login` to its last report),
/// with `instead` (the account's own stop on its limit, as a reading) kept.
struct TakenBack {
    ids: Option<Vec<String>>,
    taken: Option<(DateTime<Utc>, DateTime<Utc>)>,
    instead: Option<(serde_json::Value, DateTime<Utc>)>,
}

/// Where the person's answers and the prints are kept, across restarts.
pub(super) const OWN_NONE: &str = "accounts.ownNone";
pub(super) const RELOGGED: &str = "accounts.relogged";
pub(super) const OWN_KEYS: &str = "accounts.ownKeys";
pub(super) const LOGINS_AT: &str = "accounts.loginsAt";
pub(super) const PRINTS: &str = "accounts.prints";
pub(super) const PROFILES: &str = "accounts.profiles";

/// How much later than Claude Code's own notice of a `/login` its transcript
/// may date the same one.
const SAME_LOGIN: chrono::Duration = chrono::Duration::seconds(5);

/// Where, among what the CLI's own sign-ins reported, a hold heard while it
/// wasn't known who that is waits for its name: no identity's key.
pub(super) const NOT_KNOWN: &str = "not-known";

/// What a turn runs on, as far as is known, to tell whether a hold keeps it
/// back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum On {
    /// A login as it counts now ([`Desk::canonical`]).
    Side(Option<Uuid>),
    /// The CLI's own sign-in, before it is known who that is; or, of a
    /// session, one it had before another was made, and never known.
    Unread,
    /// The sign-in of this key, which the CLI had when the session started
    /// and has no longer, and no account is known as.
    Before(String),
}

impl On {
    /// How a hold on it is said: none is sure before the sign-in is read.
    pub(super) fn is(&self) -> &'static str {
        match self {
            On::Unread => "may be",
            On::Side(_) | On::Before(_) => "is",
        }
    }
}

impl Desk {
    /// This computer's CLI sign-in was read: who it is signed in as. `None`
    /// when the read said nothing (it is kept as it was). Its readings held
    /// until now are filed.
    pub(super) fn own_identity_read(&self, own: Option<Option<Identity>>) {
        self.own_identity_read_since(own, std::time::Instant::now());
    }

    /// [`Self::own_identity_read`], of a read begun at `began`: false, and
    /// nothing kept, for one begun before the last sign-in heard of
    /// ([`Self::login_heard`]), which may say who it was before.
    pub(super) fn own_identity_read_since(
        &self,
        own: Option<Option<Identity>>,
        began: std::time::Instant,
    ) -> bool {
        // Read, whatever it said: what was held is filed now, under the
        // identity said, or (it said nothing) under none, as before.
        let (changed, moved, pinned, holds, waiting) = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            if st.own_login_heard.is_some_and(|heard| began < heard) {
                return false;
            }
            st.own_login_unread = false;
            let changed = own.as_ref().is_some_and(|o| st.own_identity != *o);
            let was_known = st.own_known;
            // What has run on it so far runs on it as it was until now.
            let mut pinned = Self::pin_own_keys(st);
            st.own_known = own.is_some();
            let moved = changed || st.own_known != was_known;
            if let Some(own) = own {
                st.own_identity = own;
            }
            st.own_read = true;
            pinned |= Self::pin_own_keys(st);
            let holds = Self::named_now(st);
            let waiting = std::mem::take(&mut st.own_waiting);
            (changed, moved, pinned, holds, waiting)
        };
        if pinned {
            self.keep_own_keys();
        }
        if holds {
            self.keep_standing();
            self.models_changed();
        }
        for (limits, session, at) in waiting {
            self.report_usage_at(limits, session, at);
        }
        if changed {
            self.announce_accounts();
        }
        // What a hold keeps back on this sign-in goes by who it is; of what
        // still waits, the person is told now that its login is known.
        if moved {
            self.held_words_go();
            if !self.0.state.lock().held_waits.is_empty() {
                self.fail_over_soon();
            }
        }
        true
    }

    /// The CLI's own sign-in changed at `at`, in session `id` where it was a
    /// `/login` inside one, and is about to be read: who it is isn't known
    /// until then, so any hold counts on what isn't known to run on another.
    /// The other sessions stay on the one there was. Whether session `id` ran
    /// on an account until now.
    fn login_heard(st: &mut State, id: Option<Uuid>, at: DateTime<Utc>) -> bool {
        if st.own_known {
            Self::pin_own_keys(st);
        } else {
            Self::never_named(st, id);
        }
        let moved = id.is_some_and(|id| Self::signed_in_there(st, id));
        st.own_known = false;
        st.own_login_at = st.own_login_at.max(Some(at));
        st.own_login_heard = Some(std::time::Instant::now());
        st.own_login_unread = true;
        // Given for whoever it was: it might be another by now.
        st.kept_at_limit.retain(|_, yes| yes.of.is_some());
        moved
    }

    /// The sign-in there was before one made in session `by` was never known,
    /// and no read will say now: the holds that waited for its name, and the
    /// other sessions on it, get a key of its own, which the next one named
    /// can't take.
    fn never_named(st: &mut State, by: Option<Uuid>) {
        let key = format!("{NOT_KNOWN}-{}", Uuid::new_v4());
        for id in Self::own_keyless(st).into_iter().filter(|s| Some(*s) != by) {
            Self::runs_on_own(st, id, Some(key.clone()));
        }
        if let Some(waited) = st.own_standing.remove(NOT_KNOWN) {
            let marks = st.limit_marks.values_mut();
            for mark in marks.filter(|m| m.side == Raw::Own(NOT_KNOWN.into())) {
                mark.side = Raw::Own(key.clone());
            }
            st.own_standing.insert(key, waited);
        }
    }

    /// Whether `key` is one that stands for a sign-in no read named.
    fn is_nameless(key: &str) -> bool {
        key.starts_with(NOT_KNOWN)
    }

    /// Session `id` was signed in again inside: it runs on the CLI's own
    /// sign-in, as who isn't read yet. Whether it ran on an account until now.
    fn signed_in_there(st: &mut State, id: Uuid) -> bool {
        let on_account = st.records.get(&id).is_some_and(|r| r.account.is_some());
        let moved = on_account && st.relogged.insert(id);
        Self::runs_on_own(st, id, None);
        moved
    }

    /// The CLI's own sign-in was made anew through Desk at `at`, in no
    /// session: it is to be read again ([`Self::login_heard`]).
    pub(super) fn own_login_made(&self, at: DateTime<Utc>) {
        Self::login_heard(&mut self.0.state.lock(), None, at);
        self.keep_own_keys();
    }

    /// The identity key a session that starts on the CLI's own sign-in now
    /// runs on: none while that isn't known.
    fn own_key_known(st: &State) -> Option<String> {
        st.own_known.then(|| Self::own_key(st))
    }

    /// Session `id` runs on the CLI's own sign-in as `key`, where it is on
    /// that at all. Whether what is kept of it changed.
    fn runs_on_own(st: &mut State, id: Uuid, key: Option<String>) -> bool {
        if let Some(l) = st.live.get_mut(&id) {
            l.own_key = key.clone();
        }
        let claude = st.records.get(&id).map(|r| r.engine) == Some(Engine::Claude);
        let own = claude && Self::running_on(st, id).is_none();
        match key.filter(|_| own) {
            Some(key) => st.own_keys.insert(id, key.clone()) != Some(key),
            None => st.own_keys.remove(&id).is_some(),
        }
    }

    /// The sessions that started, or were taken back, on the CLI's own
    /// sign-in before it was known run on it as it is now known. Whether that
    /// changed what is kept.
    fn pin_own_keys(st: &mut State) -> bool {
        let Some(key) = Self::own_key_known(st) else {
            return false;
        };
        let mut changed = false;
        for id in Self::own_keyless(st) {
            changed |= Self::runs_on_own(st, id, Some(key.clone()));
        }
        changed
    }

    /// The running sessions on the CLI's own sign-in with none kept as theirs.
    fn own_keyless(st: &State) -> Vec<Uuid> {
        let live = st.live.iter();
        live.filter(|(id, l)| l.own_key.is_none() && Self::running_on(st, **id).is_none())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Session `id` runs on the sign-in made inside it, as it is read now:
    /// not where another was made since, or a read said who it is already.
    fn runs_on_read(st: &mut State, id: Uuid) {
        if st.live.get(&id).is_some_and(|l| l.own_key.is_some()) {
            return;
        }
        let key = Self::own_key_known(st);
        Self::runs_on_own(st, id, key);
    }

    /// What waited to know who the CLI is signed in as, now that a read said:
    /// the holds heard meanwhile are that sign-in's, and those from before a
    /// `/login` heard meanwhile are over, as is a yes given meanwhile. Whether
    /// any hold changed.
    fn named_now(st: &mut State) -> bool {
        let Some(key) = Self::own_key_known(st) else {
            return false;
        };
        // Given for whoever it was: it might be another.
        st.kept_at_limit.retain(|_, yes| yes.of.is_some());
        let mut changed = false;
        if let Some(waited) = st.own_standing.remove(NOT_KNOWN) {
            let named = st.own_standing.remove(&key).unwrap_or_default();
            let marks = st.limit_marks.values_mut();
            for mark in marks.filter(|m| m.side == Raw::Own(NOT_KNOWN.into())) {
                mark.side = Raw::Own(key.clone());
                // Taken back, what that sign-in was held for before stands.
                if let Some((made, was)) = &mut mark.model {
                    let before = named.model_holds.iter().find(|h| h.model == made.model);
                    *was = was.take().or_else(|| before.cloned());
                }
            }
            st.own_standing.insert(key, named.merged(&waited));
            changed = true;
        }
        if let Some(at) = st.own_login_at.take() {
            Self::own_holds_end(st, at);
            changed = true;
        }
        changed
    }

    /// Where a stop session `id` is told of now is kept: as
    /// [`Self::raw_running`], but [`NOT_KNOWN`] on the CLI's own sign-in while
    /// it isn't known who that is.
    pub(super) fn raw_stopped(st: &State, id: Uuid) -> Raw {
        match Self::runs_as(st, id) {
            Some(raw) => raw,
            None => Raw::Own(NOT_KNOWN.into()),
        }
    }

    /// The credentials a stop of session `id` on `raw` is kept on: its plan's,
    /// and one model's. They differ only while it isn't known who the CLI is
    /// signed in as: a hold waits for the name, never filed on the last one
    /// known. One known since is that one, for a stop told of late.
    pub(super) fn stopped_on(st: &State, id: Uuid, raw: &Raw) -> (Raw, Raw) {
        if *raw != Raw::Own(NOT_KNOWN.into()) {
            return (raw.clone(), raw.clone());
        }
        let key = st.live.get(&id).and_then(|l| l.own_key.clone());
        match key.or_else(|| Self::own_key_known(st)) {
            Some(key) => (Raw::Own(key.clone()), Raw::Own(key)),
            None => (Self::raw_of(st, None), raw.clone()),
        }
    }

    /// Whether session `id`, running, runs on another credential than it would
    /// if it were started again on its login.
    pub(super) fn runs_elsewhere(st: &State, id: Uuid) -> bool {
        let login = st.records.get(&id).and_then(|r| r.account);
        st.live.contains_key(&id) && Self::runs_as(st, id) != Self::login_as(st, login)
    }

    /// The credential a session started on login `side` now runs on. `None`
    /// for the CLI's own sign-in while it isn't known who that is.
    pub(super) fn login_as(st: &State, side: Option<Uuid>) -> Option<Raw> {
        match side {
            Some(account) => Some(Raw::Account(account)),
            None => Self::own_key_known(st).map(Raw::Own),
        }
    }

    /// The credential session `id` runs on, or would once started. `None` as
    /// for [`Self::login_as`].
    pub(super) fn runs_as(st: &State, id: Uuid) -> Option<Raw> {
        let Some(live) = st.live.get(&id) else {
            return Self::login_as(st, st.records.get(&id).and_then(|r| r.account));
        };
        match (Self::running_on(st, id), &live.own_key) {
            (None, Some(key)) => Some(Raw::Own(key.clone())),
            (side, _) => Self::login_as(st, side),
        }
    }

    /// Keeps which sign-in each session runs on, and when a `/login` in it
    /// was last handled, one write at a time. May be called under the state's
    /// lock.
    pub(super) fn keep_own_keys(&self) {
        let desk = self.clone();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            let _one = desk.0.standing_writes.lock().await;
            // As they are by now, whichever change asked for this write.
            let (keys, logins) = {
                let st = desk.0.state.lock();
                (
                    serde_json::json!(st.own_keys),
                    serde_json::json!(st.logins_at),
                )
            };
            for (name, value) in [(OWN_KEYS, keys), (LOGINS_AT, logins)] {
                if let Err(e) = desk.0.store.put_state(name, &value).await {
                    tracing::warn!(error = %format!("{e:#}"), "couldn't keep which sign-in sessions run on");
                }
            }
        });
    }

    /// This computer's Claude Code said who `identity` is (`profile`): kept
    /// by its key, so an account linked to it shows its email, organisation
    /// and plan, the one saved before this filled in at this check.
    pub(super) fn profile_read(&self, identity: &Identity, profile: crate::engine::ClaudeProfile) {
        let all = {
            let mut st = self.0.state.lock();
            if st.profiles.get(&identity.key) == Some(&profile) {
                return;
            }
            st.profiles.insert(identity.key.clone(), profile);
            st.profiles.clone()
        };
        self.keep_state(PROFILES, serde_json::json!(all));
        self.announce_accounts();
    }

    /// Who account `id` is, as the person knows it: "kim@example.com,
    /// Acme", when its identity is known.
    pub fn account_who(&self, id: Uuid) -> Option<String> {
        let st = self.0.state.lock();
        let identity = &st.links.get(&id)?.identity;
        st.profiles
            .get(&identity.key)
            .and_then(crate::engine::ClaudeProfile::who)
            .or_else(|| identity.email.clone())
    }

    /// The identity key this computer's CLI sign-in has now (`""`: unknown).
    pub(super) fn own_key(st: &State) -> String {
        st.own_identity
            .as_ref()
            .map_or_else(String::new, |i| i.key.clone())
    }

    /// The account the identity `key` is known as: a manual link first.
    fn account_of(st: &State, key: &str) -> Option<Uuid> {
        if key.is_empty() {
            return None;
        }
        let mut found: Vec<(&Uuid, &Link)> = st
            .links
            .iter()
            .filter(|(id, l)| {
                l.identity.key == key
                    && st
                        .accounts
                        .iter()
                        .any(|a| a.id == **id && a.engine == Engine::Claude)
            })
            .collect();
        found.sort_by_key(|(_, l)| l.by != LinkedBy::Manual);
        found.first().map(|(id, _)| **id)
    }

    /// The account known as the identity `key`.
    pub(super) fn account_of_identity(st: &State, key: &str) -> Option<Uuid> {
        Self::account_of(st, key)
    }

    /// The account this computer's own CLI sign-in is, when that is known.
    pub(super) fn own_account(st: &State) -> Option<Uuid> {
        Self::account_of(st, &Self::own_key(st))
    }

    /// The side a need counts the CLI sign-in on now: the account it is
    /// known to be.
    pub(super) fn canonical(st: &State, side: Option<Uuid>) -> Option<Uuid> {
        side.or_else(|| Self::own_account(st))
    }

    /// Whether the person said this computer's sign-in is none of their
    /// accounts.
    pub(super) fn own_is_none(st: &State) -> bool {
        st.own_identity
            .as_ref()
            .is_some_and(|o| st.own_none.contains(&o.key))
    }

    /// The credential `side` is as kept: an account, or the CLI sign-in as
    /// it is signed in now.
    pub(super) fn raw_of(st: &State, side: Option<Uuid>) -> Raw {
        match side {
            Some(account) => Raw::Account(account),
            None => Raw::Own(Self::own_key(st)),
        }
    }

    /// The side `raw` counts on now: its account, the CLI sign-in's account
    /// when known, or the CLI sign-in itself. `None` for a sign-in the CLI
    /// no longer has and no account is known as: nobody's side now.
    pub(super) fn side_of_raw(st: &State, raw: &Raw) -> Option<Option<Uuid>> {
        match raw {
            Raw::Account(id) => Some(Some(*id)),
            Raw::Own(key) => match Self::account_of(st, key) {
                Some(account) => Some(Some(account)),
                None if *key == Self::own_key(st) => Some(None),
                None => None,
            },
        }
    }

    /// The credential session `id` runs on now: its account's, unless it
    /// was signed in again inside (`/login`), which runs it on the CLI's
    /// own sign-in.
    pub(super) fn running_on(st: &State, id: Uuid) -> Option<Uuid> {
        let r = st.records.get(&id)?;
        match st.relogged.contains(&id) {
            true => None,
            false => r.account,
        }
    }

    /// The credential session `id` runs on, as kept: on the CLI's own
    /// sign-in, the identity it was signed in as when the session started
    /// (or signed in again) on it, which a `/login` elsewhere since may not
    /// have changed for it.
    pub(super) fn raw_running(st: &State, id: Uuid) -> Raw {
        match Self::running_on(st, id) {
            Some(account) => Raw::Account(account),
            None => Raw::Own(
                st.live
                    .get(&id)
                    .and_then(|l| l.own_key.clone())
                    .unwrap_or_else(|| Self::own_key(st)),
            ),
        }
    }

    /// The side session `id` counts on now: `None` while it runs on a
    /// sign-in the CLI no longer has, which counts for nobody.
    pub(super) fn side_of_session(st: &State, id: Uuid) -> Option<Option<Uuid>> {
        Self::side_of_raw(st, &Self::raw_running(st, id))
    }

    /// What a turn on login `side` started now runs on.
    pub(super) fn on_login(st: &State, side: Option<Uuid>) -> On {
        match side {
            None if !st.own_known => On::Unread,
            side => On::Side(Self::canonical(st, side)),
        }
    }

    /// What a turn in session `id`, running, runs on.
    pub(super) fn on_session(st: &State, id: Uuid) -> On {
        if let Some(account) = Self::running_on(st, id) {
            return On::Side(Some(account));
        }
        match st.live.get(&id).and_then(|l| l.own_key.clone()) {
            Some(key) => match Self::side_of_raw(st, &Raw::Own(key.clone())) {
                Some(side) => On::Side(side),
                // It may be any login: every hold counts there.
                None if Self::is_nameless(&key) => On::Unread,
                None => On::Before(key),
            },
            None => Self::on_login(st, None),
        }
    }

    /// The hold among those `counts` takes that is the last to end on `on`,
    /// and what it is on. While it isn't known who the CLI is signed in as, a
    /// hold on any login may be on it.
    pub(super) fn model_hold_on(
        st: &State,
        on: On,
        now: DateTime<Utc>,
        counts: impl Fn(&ModelHold) -> bool,
    ) -> Option<(On, ModelHold)> {
        // By model too, so two that end together are always said alike.
        let last = |holds: Vec<ModelHold>| {
            let of = |h: &ModelHold| (h.bars_until(), h.model.clone());
            holds.into_iter().filter(&counts).max_by_key(of)
        };
        let on_side = |side| -> Vec<ModelHold> {
            let standing = Self::standing_of(st, side);
            standing.model_bars(now).cloned().collect()
        };
        let hold = match &on {
            On::Side(side) => last(on_side(*side)),
            On::Before(key) => last(
                st.own_standing
                    .get(key)
                    .map(|s| s.model_bars(now).cloned().collect())
                    .unwrap_or_default(),
            ),
            On::Unread => {
                // As it was last known to be, if that is held.
                let side = Self::canonical(st, None);
                if let Some(hold) = last(on_side(side)).filter(|_| !st.own_known) {
                    return Some((On::Side(side), hold));
                }
                let gone = st
                    .own_standing
                    .iter()
                    .filter(|(key, _)| Self::side_of_raw(st, &Raw::Own((*key).clone())).is_none());
                let mut all: Vec<ModelHold> =
                    gone.flat_map(|(_, s)| s.model_bars(now).cloned()).collect();
                for standing in Self::effective_standing(st).values() {
                    all.extend(standing.model_bars(now).cloned());
                }
                last(all)
            }
        }?;
        Some((on, hold))
    }

    /// Whether what a hold keeps back waits to know who this computer's
    /// Claude Code is signed in as: the reads so far didn't say.
    pub(super) fn holds_wait_on_sign_in(&self) -> bool {
        let st = self.0.state.lock();
        let unread = st.own_read && !st.own_known;
        unread && Self::model_hold_on(&st, On::Unread, Utc::now(), |_| true).is_some()
    }

    /// The standing kept for `raw` alone, to write to.
    pub(super) fn standing_mut<'a>(st: &'a mut State, raw: &Raw) -> &'a mut Standing {
        match raw {
            Raw::Account(id) => st.standing.entry(Some(*id)).or_default(),
            Raw::Own(key) => st.own_standing.entry(key.clone()).or_default(),
        }
    }

    /// Each side's standing as it reads now: an account's own, with what
    /// the CLI sign-in reported while it was signed in as that account; the
    /// CLI sign-in's own while it is none of them. A sign-in it no longer
    /// has counts for nobody.
    pub(super) fn effective_standing(st: &State) -> HashMap<Option<Uuid>, Standing> {
        let mut out: HashMap<Option<Uuid>, Standing> = st
            .standing
            .iter()
            .filter(|(side, _)| side.is_some())
            .map(|(side, s)| (*side, s.clone()))
            .collect();
        for (key, s) in &st.own_standing {
            if let Some(side) = Self::side_of_raw(st, &Raw::Own(key.clone())) {
                let merged = out.remove(&side).unwrap_or_default().merged(s);
                out.insert(side, merged);
            }
        }
        if !st.own_known && Self::own_account(st).is_none() {
            if let Some(waits) = st.own_standing.get(NOT_KNOWN) {
                Self::may_be_held(out.entry(None).or_default(), waits);
            }
        }
        out
    }

    /// `own`, the CLI sign-in as last known, held for what `waits` for its
    /// name too: for each model the hold that is the last to end, as either
    /// may be the one that counts.
    fn may_be_held(own: &mut Standing, waits: &Standing) {
        let now = Utc::now();
        let bars: Vec<ModelHold> = own.model_bars(now).cloned().collect();
        for hold in waits.model_bars(now) {
            let longer =
                |h: &ModelHold| h.model == hold.model && h.bars_until() >= hold.bars_until();
            if !bars.iter().any(longer) {
                own.model_holds.retain(|h| h.model != hold.model);
                own.model_holds.push(hold.clone());
            }
        }
    }

    /// One side's standing as it reads now.
    pub(super) fn standing_of(st: &State, side: Option<Uuid>) -> Standing {
        Self::effective_standing(st)
            .remove(&side)
            .unwrap_or_default()
    }

    /// The moves off a full plan as they read now: between sides, each
    /// once, none from a side to itself.
    pub(super) fn effective_moves(st: &State) -> Vec<MovedOff> {
        let mut out: Vec<MovedOff> = Vec::new();
        for m in &st.moved_off {
            let (Some(from), Some(to)) =
                (Self::side_of_raw(st, &m.from), Self::side_of_raw(st, &m.to))
            else {
                continue;
            };
            let moved = MovedOff {
                engine: m.engine,
                from,
                to,
            };
            if from != to && !out.contains(&moved) {
                out.push(moved);
            }
        }
        out
    }

    /// The ids a reading of `raw` is kept by in the hub: its identity's,
    /// whichever credential of it reported it, else the account's own.
    /// `None` for the CLI's own sign-in when its identity isn't known.
    pub(super) fn plan_ids(st: &State, raw: &Raw) -> Option<Vec<String>> {
        match raw {
            Raw::Account(account) => Some(vec![st.links.get(account).map_or_else(
                || super::accounts::plan_id(*account),
                |l| l.identity.plan_id(),
            )]),
            Raw::Own(key) if key.is_empty() || Self::is_nameless(key) => None,
            Raw::Own(key) => Some(vec![format!("identity:{key}")]),
        }
    }

    /// The ids this computer's CLI sign-in's plan readings are kept by, as
    /// the Floor names its card.
    pub(super) fn own_plan_ids(st: &State) -> Option<Vec<String>> {
        Self::plan_ids(st, &Raw::Own(Self::own_key(st)))
    }

    /// A reading from `raw` (the credential it came from): kept to tell, by
    /// usage, which account the CLI's own sign-in is. Two distinct readings
    /// on each side that agree link an unlinked account to it; one that
    /// disagrees unlinks an account linked so. A manual link, or the
    /// person's "none of these", is never changed. A reading of a CLI
    /// sign-in the CLI no longer has says nothing of it.
    pub(super) fn observe_print(
        &self,
        raw: &Raw,
        windows: &[crate::usage::LimitWindow],
        at: DateTime<Utc>,
    ) {
        let Some(print) = Print::of(windows, at) else {
            return;
        };
        let mut changed: Vec<(Uuid, Option<Link>)> = Vec::new();
        {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let Some(own) = st.own_identity.clone() else {
                return;
            };
            if matches!(raw, Raw::Own(key) if *key != own.key) {
                return;
            }
            st.prints.entry(raw.clone()).or_default().keep(print);
            let own_raw = Raw::Own(own.key.clone());
            let own_prints: Vec<Print> = match raw {
                Raw::Own(_) => vec![print],
                Raw::Account(_) => st
                    .prints
                    .get(&own_raw)
                    .map(|p| p.recent.iter().copied().collect())
                    .unwrap_or_default(),
            };
            let compared: Vec<Uuid> = match raw {
                Raw::Own(_) => st
                    .accounts
                    .iter()
                    .filter(|a| a.engine == Engine::Claude)
                    .map(|a| a.id)
                    .collect(),
                Raw::Account(account) => vec![*account],
            };
            let answered = st.own_none.contains(&own.key)
                || st
                    .links
                    .values()
                    .any(|l| l.by == LinkedBy::Manual && l.identity.key == own.key);
            for account in compared {
                let link = st.links.get(&account).cloned();
                if link.as_ref().is_some_and(|l| l.by == LinkedBy::Manual) {
                    continue;
                }
                let prints = st.prints.entry(Raw::Account(account)).or_default();
                let verdicts: Vec<Verdict> = own_prints.iter().map(|p| prints.against(p)).collect();
                let agrees = prints.agrees();
                let differs = verdicts.contains(&Verdict::Different);
                let linked_here = link.as_ref().is_some_and(|l| l.identity.key == own.key);
                if differs {
                    prints.agreed.clear();
                    if linked_here {
                        tracing::info!(%account, "an account's usage no longer matches this computer's sign-in: unlinked");
                        st.links.remove(&account);
                        changed.push((account, None));
                    }
                } else if agrees && link.is_none() && !answered {
                    // Never two accounts as the one sign-in.
                    let taken = st
                        .links
                        .iter()
                        .any(|(id, l)| *id != account && l.identity.key == own.key);
                    if !taken {
                        tracing::info!(%account, "an account's usage matches this computer's sign-in: linked");
                        let link = Link {
                            identity: own.clone(),
                            by: LinkedBy::Usage,
                            at: Utc::now(),
                        };
                        // Seen by the next account in this pass: never two.
                        st.links.insert(account, link.clone());
                        changed.push((account, Some(link)));
                    }
                }
            }
        }
        self.keep_prints();
        if !changed.is_empty() {
            self.keep_links(changed);
        }
    }

    /// Writes the prints, so later evidence can still undo a link made by
    /// usage after a restart.
    pub(super) fn keep_prints(&self) {
        let prints: Vec<(Raw, Prints)> = self
            .0
            .state
            .lock()
            .prints
            .iter()
            .map(|(r, p)| (r.clone(), p.clone()))
            .collect();
        self.keep_state(PRINTS, serde_json::json!(prints));
    }

    /// Writes `value` under `key` in Desk's own state, in the background.
    pub(super) fn keep_state(&self, key: &'static str, value: serde_json::Value) {
        let store = std::sync::Arc::clone(&self.0.store);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(e) = store.put_state(key, &value).await {
                    tracing::warn!(key, error = %format!("{e:#}"), "couldn't keep Desk's accounts state");
                }
            });
        }
    }

    /// Writes changed links, and tells every Desk.
    fn keep_links(&self, changed: Vec<(Uuid, Option<Link>)>) {
        let desk = self.clone();
        tokio::spawn(async move {
            for (account, link) in changed {
                if let Err(e) = desk.0.store.put_account_link(account, link.as_ref()).await {
                    tracing::warn!(%account, error = %format!("{e:#}"), "couldn't keep an account's identity");
                }
            }
            desk.announce_accounts();
            desk.accounts_moved().await;
        });
    }

    /// The person says which of their accounts this computer's Claude Code
    /// is signed in to (`None`: none of them). Kept, and never changed by
    /// usage; what each side reported stays its own, so nothing is lost
    /// either way.
    pub async fn link_own_sign_in(&self, account: Option<Uuid>) -> Result<(), DeskError> {
        if let Some(id) = account {
            let a = self.account(id)?;
            if a.engine != Engine::Claude {
                return Err(DeskError::Invalid(
                    "only a Claude account can be this computer's Claude sign-in".into(),
                ));
            }
        }
        let (changed, none) = {
            let mut st = self.0.state.lock();
            let Some(own) = st.own_identity.clone() else {
                return Err(DeskError::Conflict(
                    "Claude Code doesn't say which account this computer is signed in to: sign in there with /login first"
                        .into(),
                ));
            };
            let mut changed: Vec<(Uuid, Option<Link>)> = st
                .links
                .iter()
                .filter(|(id, l)| l.identity.key == own.key && Some(**id) != account)
                .map(|(id, _)| (*id, None))
                .collect();
            if let Some(id) = account {
                changed.push((
                    id,
                    Some(Link {
                        identity: own.clone(),
                        by: LinkedBy::Manual,
                        at: Utc::now(),
                    }),
                ));
                st.own_none.remove(&own.key);
            } else {
                st.own_none.insert(own.key.clone());
            }
            for (id, link) in &changed {
                match link {
                    Some(l) => st.links.insert(*id, l.clone()),
                    None => st.links.remove(id),
                };
                if let Some(p) = st.prints.get_mut(&Raw::Account(*id)) {
                    p.agreed.clear();
                }
            }
            (changed, st.own_none.iter().cloned().collect::<Vec<_>>())
        };
        self.keep_state(OWN_NONE, serde_json::json!(none));
        for (id, link) in &changed {
            self.0
                .store
                .put_account_link(*id, link.as_ref())
                .await
                .map_err(DeskError::Internal)?;
        }
        self.announce_accounts();
        self.accounts_moved().await;
        Ok(())
    }

    /// Session `id` was signed in again inside, as Claude Code confirmed
    /// (`auth_success`, or "Login successful" after a `/login` in its
    /// transcript): it runs on the CLI's own sign-in now, which has just
    /// changed and is read again. Kept across a restart of the hub.
    pub(super) async fn signed_in_inside(&self, id: Uuid) {
        let at = Utc::now();
        let moved = {
            let mut st = self.0.state.lock();
            Self::login_handled(&mut st, id, at);
            Self::login_heard(&mut st, Some(id), at)
        };
        self.keep_own_keys();
        if moved {
            tracing::info!(session = %id, "a session signed in again inside: it runs on this computer's sign-in now");
            self.keep_relogged();
        }
        self.read_engine_now(Engine::Claude).await;
        self.own_signed_in_again(at);
        {
            // It runs on the sign-in as it is now.
            let mut st = self.0.state.lock();
            Self::runs_on_read(&mut st, id);
        }
        self.keep_own_keys();
        self.announce_accounts();
        // What waited for the one it was on may go in on this one.
        self.held_words_go();
    }

    /// A `/login` in session `id`, as of `at`, is handled: told of again, it
    /// is no new one.
    fn login_handled(st: &mut State, id: Uuid, at: DateTime<Utc>) {
        let last = st.logins_at.entry(id).or_insert(at);
        *last = at.max(*last);
    }

    /// Session `id` started afresh: on its account again, whatever it was
    /// signed in to inside before; on the CLI's own sign-in, as it is now.
    pub(super) fn started_afresh(&self, id: Uuid) {
        let (was, moved) = {
            let mut st = self.0.state.lock();
            let was = st.relogged.remove(&id);
            st.relogged_unsettled.remove(&id);
            let key = Self::own_key_known(&st);
            (was, Self::runs_on_own(&mut st, id, key))
        };
        if was {
            self.keep_relogged();
        }
        if moved {
            self.keep_own_keys();
        }
    }

    fn keep_relogged(&self) {
        let kept = Self::relogged_kept(&self.0.state.lock());
        self.keep_state(RELOGGED, kept);
    }

    /// The sessions signed in again inside, as they are kept for the hub's
    /// next start: only once what each reported since is taken back.
    pub(super) fn relogged_kept(st: &State) -> serde_json::Value {
        let settled = st.relogged.difference(&st.relogged_unsettled);
        serde_json::json!(settled.collect::<Vec<_>>())
    }

    /// What session `id` reported since a `/login` inside it is taken back
    /// from its account: once that is written, the session is kept as signed
    /// in again. Not written, the hub's next start looks for the `/login`
    /// anew.
    async fn login_settled(&self, id: Uuid) {
        self.standing_changed();
        if !self.write_standing().await {
            return;
        }
        let settled = self.0.state.lock().relogged_unsettled.remove(&id);
        if settled {
            self.keep_relogged();
        }
    }

    /// Who wrote `raw`'s last reading.
    pub(super) fn wrote_read(st: &mut State, raw: &Raw, by: Writer) {
        st.written_by.entry(raw.clone()).or_default().read = Some(by);
    }

    /// Who wrote `raw`'s last stop on its limit.
    pub(super) fn wrote_hit(st: &mut State, raw: &Raw, by: Writer) {
        st.written_by.entry(raw.clone()).or_default().hit = Some(by);
    }

    /// What a session's transcript said of its last confirmed `/login`: one
    /// not seen before, since its process started here, is a sign-in inside
    /// it.
    pub(super) async fn login_in_transcript(
        &self,
        id: Uuid,
        last_login: Option<(String, DateTime<Utc>)>,
    ) {
        let Some((login, at)) = last_login else {
            return;
        };
        self.login_seen(id, login, (at, at), None, false).await;
    }

    /// The whole transcript of a session taken back was read for a `/login`
    /// since its process started (`None`: none, or it couldn't be read):
    /// what it reported meanwhile is filed now, on the sign-in it runs on.
    pub(super) async fn login_scan_done(
        &self,
        id: Uuid,
        found: Option<crate::transcript::SignedInAgain>,
    ) {
        match found {
            Some(f) => {
                let at = (f.first_at, f.last_at);
                self.login_seen(id, f.last_id, at, f.hit_before, true).await
            }
            None => {
                let waiting = Self::scan_released(&mut self.0.state.lock(), id);
                self.replay(waiting);
            }
        }
    }

    /// The scan of session `id` is over: what waited on it.
    fn scan_released(st: &mut State, id: Uuid) -> Vec<Waiting> {
        st.scan_pending.remove(&id);
        let (mine, others) = std::mem::take(&mut st.scan_waiting)
            .into_iter()
            .partition(|w| w.session() == id);
        st.scan_waiting = others;
        mine
    }

    /// Files what waited, as it came.
    fn replay(&self, waiting: Vec<Waiting>) {
        let mut hit = false;
        for w in waiting {
            match w {
                Waiting::Usage(limits, id, at) => self.report_usage_at(limits, Some(id), at),
                Waiting::Hit(id, limit, at) => {
                    let mut st = self.0.state.lock();
                    let raw = Self::raw_stopped(&st, id);
                    Self::mark_session_hit_at(&mut st, id, &raw, limit.as_ref(), at);
                    hit = true;
                }
            }
        }
        if hit {
            self.keep_standing();
            // Filed from a release that may come as the runtime stops.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let desk = self.clone();
                rt.spawn(async move { desk.accounts_moved().await });
            }
        }
    }

    /// A `/login` in session `id`, the last `last` at `last_at` and the first
    /// since its process started at `since`: a new one is a sign-in inside it,
    /// not one handled already ([`Self::login_handled`]). From
    /// `since` it ran on the sign-in made there, so what it reported as its
    /// account's since is taken back (unless it signed in to that account
    /// again), and the limit it stopped on before (`hit_before`) is the
    /// account's. `release`: the scan it waited on is over.
    async fn login_seen(
        &self,
        id: Uuid,
        last: String,
        (since, last_at): (DateTime<Utc>, DateTime<Utc>),
        hit_before: Option<(DateTime<Utc>, crate::limit::LimitHit)>,
        release: bool,
    ) {
        let (new, unread) = {
            let mut st = self.0.state.lock();
            let started = st.live.get(&id).map(|l| l.started_at);
            let handled = st.logins_at.get(&id).copied();
            let again = !release && handled.is_some_and(|at| last_at <= at + SAME_LOGIN);
            // Handled before the hub restarted, though maybe not taken back:
            // left for the scan under way to find as new.
            let before = match again && st.scan_pending.contains(&id) {
                true => None,
                false => st.logins_seen.insert(id, last.clone()),
            };
            let new = !again
                && match before {
                    Some(seen) => seen != last,
                    None => started.is_some_and(|s| since >= s),
                };
            if new {
                Self::login_handled(&mut st, id, last_at);
            }
            (new, st.own_login_unread)
        };
        if !new {
            if release {
                let waiting = Self::scan_released(&mut self.0.state.lock(), id);
                self.replay(waiting);
            } else if unread {
                // What its turn said is filed on that sign-in, once read.
                self.read_engine_now(Engine::Claude).await;
            }
            return;
        }
        // It runs on that sign-in from here on, whoever it is.
        let (was_on, moved) = {
            let mut st = self.0.state.lock();
            let was_on = Self::running_on(&st, id);
            let moved = match release {
                true => Self::signed_in_there(&mut st, id),
                false => Self::login_heard(&mut st, Some(id), since),
            };
            if moved {
                st.relogged_unsettled.insert(id);
            }
            (was_on, moved)
        };
        self.keep_own_keys();
        if moved {
            tracing::info!(session = %id, "a session signed in again inside: it runs on this computer's sign-in now");
        }
        // Which account it signed in to there, as the CLI says now. One
        // found as the hub took it back was before this hub started: the
        // read the hub starts with (or one since) says it.
        if release {
            self.read_engine_since(Engine::Claude, self.read_asked(), super::Since::Ended)
                .await;
        } else {
            self.read_engine_now(Engine::Claude).await;
            self.own_signed_in_again(since);
        }
        // Taken back, and what waited filed, in one go.
        let (taken, waiting) = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            Self::runs_on_read(st, id);
            let taken = was_on
                .filter(|account| Self::own_account(st) != Some(*account))
                .map(|account| Self::take_back_locked(st, id, account, since, hit_before));
            let waiting = if release {
                Self::scan_released(st, id)
            } else {
                Vec::new()
            };
            (taken.map(|t| (was_on, t)), waiting)
        };
        self.keep_own_keys();
        if let Some((Some(account), t)) = taken {
            tracing::info!(session = %id, %account, forgot = t.taken.is_some(), "a session ran on this computer's sign-in since a /login inside it: what it reported since is no longer its account's");
            if let (Some(plans), Some(ids)) = (&self.0.plans, t.ids) {
                if t.taken.is_some() || t.instead.is_some() {
                    plans.forget_local(
                        crate::usage::LocalPlan::Claude,
                        crate::usage::LocalAccount { ids, plan: None },
                        t.taken,
                        t.instead,
                    );
                }
            }
            self.keep_standing();
            self.keep_prints();
        }
        self.replay(waiting);
        self.announce_accounts();
        self.held_words_go();
        let desk = self.clone();
        tokio::spawn(async move { desk.accounts_moved().await });
        if moved {
            self.login_settled(id).await;
        }
    }

    /// Session `id` ran on another sign-in from `since`, though it was filed
    /// on `account`: what it wrote of the account since is taken back (its
    /// last reading, its last stop, its prints), never what another session,
    /// the hub's own call or another computer wrote. Kept from before this
    /// was known, an unknown writer is taken for it only while no other
    /// session runs on the account. The limit it stopped on before `since`
    /// is the account's.
    fn take_back_locked(
        st: &mut State,
        id: Uuid,
        account: Uuid,
        since: DateTime<Utc>,
        hit_before: Option<(DateTime<Utc>, crate::limit::LimitHit)>,
    ) -> TakenBack {
        let raw = Raw::Account(account);
        let others = st.records.values().any(|r| {
            r.id != id && st.live.contains_key(&r.id) && Self::running_on(st, r.id) == Some(account)
        });
        let by = st.written_by.get(&raw).cloned().unwrap_or_default();
        let its = |w: Option<Writer>| match w {
            Some(Writer::Session(s)) => s == id,
            None => !others,
            Some(_) => false,
        };
        // Only the plan's own limit: a model's, or extra usage, fills nothing.
        let hit_before = hit_before
            .filter(|(at, _)| *at < since)
            .filter(|(_, hit)| hit.reach() == crate::limit::Reach::Plan);
        let s = st.standing.entry(Some(account)).or_default();
        let mut exact = None;
        if s.read_at.is_some_and(|r| r >= since) && its(by.read) {
            exact = s.read_at.take();
            s.windows.clear();
        }
        let mut hit_by = by.hit;
        if s.hit_at.is_some_and(|h| h >= since) && its(by.hit) {
            s.hit_at = None;
            s.hit_until = None;
            s.hit_window = None;
            hit_by = None;
        }
        // A limit from before the account was last signed in, or before a
        // call on it last succeeded, is over.
        let hit_before = hit_before.filter(|(at, _)| s.counts(*at));
        if let Some((at, hit)) = &hit_before {
            if s.hit_at.is_none_or(|h| h < *at) {
                s.hit_at = Some(*at);
                s.hit_until = hit.resets_at;
                s.hit_window = hit.minutes();
                hit_by = Some(Writer::Session(id));
            }
        }
        // The limit it stopped on, as a reading of the account's own: the
        // window full until it resets. Said by the scan, else by the stop
        // the account's standing keeps from before; never from a model's
        // own limit, which isn't the plan's window.
        let instead = match &hit_before {
            Some((at, hit)) => hit.minutes().zip(hit.resets_at).map(|w| (w, *at)),
            None => s
                .hit_window
                .zip(s.hit_until)
                .zip(s.hit_at)
                .filter(|&((_, until), at)| at < since && until > since && s.counts(at)),
        }
        .and_then(|((minutes, resets), at)| {
            let kind = match minutes {
                300 => "five_hour",
                10_080 => "seven_day",
                _ => return None,
            };
            Some((
                serde_json::json!([{ "kind": kind, "percentUsed": 100, "resetsAt": resets.to_rfc3339() }]),
                at,
            ))
        });
        let read_by = if exact.is_some() { None } else { by.read };
        st.written_by.insert(
            raw.clone(),
            WrittenBy {
                read: read_by,
                hit: hit_by,
            },
        );
        if exact.is_some() {
            if let Some(p) = st.prints.get_mut(&raw) {
                p.recent.retain(|p| p.at < since);
                p.agreed.retain(|(_, mine)| *mine < since);
            }
        }
        TakenBack {
            ids: Self::plan_ids(st, &raw),
            taken: exact.map(|last| (since, last)),
            instead,
        }
    }
}
