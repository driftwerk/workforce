//! Logins skipped: at their usage limit until their reset, or refused for
//! good until their slot holds another sign-in.
//!
//! In memory and process-wide: a replica or a deploy that has not seen the
//! limit or the refusal spends at most one refused call finding it out, and
//! correctness never depends on the store, because the provider still reports
//! both.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, TimeDelta, Utc};
use parking_lot::RwLock;
use workforce_common::model_limit::{claude_family, end_holds, keep_hold, ModelHold, ModelRoom};

use super::resolve::{LoginKey, VaultSlot};

/// How long a login cools when the limit came without a reset time.
pub(super) const UNKNOWN_RESET_COOLDOWN: TimeDelta = TimeDelta::minutes(15);

/// The window named for a passing throttle, which is no plan's limit.
pub const THROTTLED: &str = "throttled";
/// The window named for a refusal that is no plan's limit either: a seat
/// without the model, a group's cap of nothing, a service turned off.
pub const OFF_PLAN: &str = "off_plan";

/// Which model a login is asked for, as one may be held for one model alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// None in particular: how the login itself stands. Never for a call.
    Any,
    /// A call on a model of this family.
    Model(&'static str),
    /// A call whose model isn't known: any the login is held for may be it.
    Unsaid,
}

impl Asks {
    /// A call on `model`, as its caller names it.
    pub fn of(model: Option<&str>) -> Self {
        model
            .and_then(claude_family)
            .map_or(Self::Unsaid, Self::Model)
    }

    /// The hold among `holds` that keeps such a call off a login at `now`:
    /// the last to end.
    pub fn held(self, holds: &[ModelHold], now: DateTime<Utc>) -> Option<&ModelHold> {
        holds
            .iter()
            .filter(|h| {
                h.live(now)
                    && match self {
                        Self::Any => false,
                        Self::Model(family) => h.model == family,
                        Self::Unsaid => true,
                    }
            })
            .max_by_key(|h| h.until)
    }
}

/// What a login's cooldown ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoolsTo {
    /// Its plan's limit resets.
    Reset,
    /// Nothing known: it is at its plan's limit, no reset said, and a call
    /// here tries it again.
    Unsaid,
    /// Its extra usage is spent, which the plan's own limit comes before:
    /// that one's reset isn't said, and a call here tries it again.
    Credit,
    /// It wasn't at its plan's limit (a passing throttle, a refusal of
    /// another kind): a call here tries it again.
    Passing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LimitStatus {
    /// The call was refused for the limit.
    Rejected,
    /// Still served, close to the limit. `utilization` is a fraction (0–1).
    Warning { utilization: Option<f64> },
}

/// A usage-limit report from a provider or CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSignal {
    pub status: LimitStatus,
    pub resets_at: Option<DateTime<Utc>>,
    /// The limit's window as the provider names it (`five_hour`, `seven_day`,
    /// `primary`, …).
    pub window: Option<String>,
}

/// How long a login whose account the provider refused is skipped before a
/// call tries it again: the refusal (an organisation's switch, a bill) can
/// be put right without a new sign-in, and a refused call costs a second.
pub const REFUSED_RECHECK: TimeDelta = TimeDelta::hours(1);

/// How long a login whose sign-in couldn't be read is passed over before a
/// call reads it again: a keychain swapped out under a running update, or
/// one locked for a moment, reads again shortly.
pub const UNREADABLE_RETRY: TimeDelta = TimeDelta::minutes(1);

/// A slot refused for good: the value it held then and, for an account the
/// provider turned away, why and when it is tried again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dead {
    value: String,
    refusal: Option<Refusal>,
    /// When it was refused: a sign-in after this clears the mark.
    noted: DateTime<Utc>,
}

/// Why the provider turned a login's account away, and when a call tries
/// it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// In plain words: "its organisation has turned off Claude Code access".
    pub reason: String,
    /// Whose account it is, when known: "kim@example.com, Acme".
    pub who: Option<String>,
    pub recheck_at: DateTime<Utc>,
}

/// A login's cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cooldown {
    until: DateTime<Utc>,
    /// When the refusal that cooled it was last heard.
    noted: DateTime<Utc>,
    to: CoolsTo,
}

#[derive(Default)]
pub struct CooldownStore {
    /// Each cooling login.
    cooling: RwLock<HashMap<LoginKey, Cooldown>>,
    /// What each slot held when it was refused for good.
    dead: RwLock<HashMap<String, Dead>>,
    /// Each slot and value whose account refusal was news, until the value
    /// serves again: a re-check refused again is not news.
    told: RwLock<HashSet<(String, String)>>,
    /// Each login whose sign-in couldn't be read, until it is read again.
    unreadable: RwLock<HashMap<LoginKey, DateTime<Utc>>>,
    /// The models each login is held for, where Desk doesn't keep them. A
    /// call that served ends none: extra usage may have paid for it.
    models: RwLock<HashMap<LoginKey, Vec<ModelHold>>>,
}

impl CooldownStore {
    pub fn global() -> &'static Self {
        static GLOBAL: LazyLock<CooldownStore> = LazyLock::new(CooldownStore::default);
        &GLOBAL
    }

    /// Cool `key` until the signal's reset (or a default window when it
    /// names none). Only a refusal cools; a warning is served as usual.
    pub fn note(&self, key: &LoginKey, signal: &LimitSignal, now: DateTime<Utc>) {
        if signal.status != LimitStatus::Rejected {
            return;
        }
        use workforce_common::usage::{window_reach, Reach};
        let (until, to) = match window_reach(signal.window.as_deref()) {
            // One model's weekly window spent: the login serves the others.
            Reach::Model(_) => {
                tracing::info!(
                    kind = key.kind.label(),
                    window = signal.window.as_deref().unwrap_or("unknown"),
                    "one model's weekly limit is spent; the login stays in use"
                );
                return;
            }
            // Extra usage spent: never until the credit's own reset (the
            // month's). A report that finds a plan window spent is
            // re-read as that window's stop ([`super::limits`]); any other
            // cools the login briefly.
            Reach::Credit => (now + UNKNOWN_RESET_COOLDOWN, CoolsTo::Credit),
            Reach::Plan => {
                let off_plan = matches!(signal.window.as_deref(), Some(THROTTLED | OFF_PLAN));
                match signal.resets_at.filter(|reset| *reset > now) {
                    Some(at) if off_plan => (at, CoolsTo::Passing),
                    None if off_plan => (now + UNKNOWN_RESET_COOLDOWN, CoolsTo::Passing),
                    Some(reset) => (reset, CoolsTo::Reset),
                    None => (now + UNKNOWN_RESET_COOLDOWN, CoolsTo::Unsaid),
                }
            }
        };
        let mut cooling = self.cooling.write();
        let entry = cooling.entry(key.clone()).or_insert(Cooldown {
            until,
            noted: now,
            to,
        });
        // A limit with no reset said, still cooling, isn't over for a
        // throttle since; a reset said since is its. Nor does a throttle
        // still cooling say when a limit heard since resets.
        let unsaid = entry.until > now && matches!(entry.to, CoolsTo::Unsaid | CoolsTo::Credit);
        let passing = entry.until > now && entry.to == CoolsTo::Passing;
        if (passing && to != CoolsTo::Passing) || (unsaid && to == CoolsTo::Reset) {
            (entry.until, entry.to) = (until, to);
        } else if until > entry.until && !(unsaid && to == CoolsTo::Passing) {
            entry.to = to;
        }
        entry.until = entry.until.max(until);
        entry.noted = entry.noted.max(now);
        tracing::warn!(
            kind = key.kind.label(),
            fingerprint = %key.fingerprint,
            window = signal.window.as_deref().unwrap_or("unknown"),
            %until,
            "subscription login at its usage limit"
        );
    }

    /// Hold `key` for one model alone.
    pub fn note_model(&self, key: &LoginKey, hold: ModelHold, now: DateTime<Utc>) {
        let (model, until) = (hold.model.clone(), hold.until);
        let mut models = self.models.write();
        if keep_hold(models.entry(key.clone()).or_default(), hold, now) {
            tracing::warn!(
                kind = key.kind.label(),
                fingerprint = %key.fingerprint,
                %model,
                %until,
                "subscription login at its limit for one model"
            );
        }
    }

    /// What keeps a call asking for `asks` off `key` at `now`.
    pub fn held_for(&self, key: &LoginKey, asks: Asks, now: DateTime<Utc>) -> Option<ModelHold> {
        asks.held(self.models.read().get(key)?, now).cloned()
    }

    /// A call on `key`, begun at `began`, was reported with `room`.
    pub fn note_room(&self, key: &LoginKey, room: &[ModelRoom], began: DateTime<Utc>) {
        if room.is_empty() || !self.models.read().contains_key(key) {
            return;
        }
        if let Some(holds) = self.models.write().get_mut(key) {
            end_holds(holds, room, began);
        }
    }

    /// When `key` stops cooling, if it is cooling at `now`.
    pub fn until(&self, key: &LoginKey, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.cooling_at(key, now).map(|(until, _)| until)
    }

    /// When `key` stops cooling, and when the refusal that cooled it was
    /// heard, if it is cooling at `now`.
    pub fn cooling_at(
        &self,
        key: &LoginKey,
        now: DateTime<Utc>,
    ) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let kept = self.cooling.read().get(key).copied()?;
        if kept.until > now {
            return Some((kept.until, kept.noted));
        }
        self.cooling.write().retain(|_, c| c.until > now);
        None
    }

    /// What `key`'s cooldown ends with: none while it doesn't cool.
    pub fn cools_to(&self, key: &LoginKey) -> Option<CoolsTo> {
        self.cooling.read().get(key).map(|c| c.to)
    }

    /// `key` was signed in again, or a call on it succeeded, at `since`: a
    /// refusal heard by then is over, so it no longer cools.
    pub fn clear_since(&self, key: &LoginKey, since: DateTime<Utc>) {
        let stale = self
            .cooling
            .read()
            .get(key)
            .is_some_and(|c| c.noted <= since);
        if stale {
            self.cooling.write().remove(key);
            tracing::info!(
                kind = key.kind.label(),
                fingerprint = %key.fingerprint,
                "subscription login has room again: signed in again, or a call succeeded since its limit"
            );
        }
    }

    /// `key`'s sign-in couldn't be read at `now`: passed over until
    /// [`UNREADABLE_RETRY`] has gone by, when a call reads it again.
    pub fn note_unreadable(&self, key: &LoginKey, now: DateTime<Utc>) -> DateTime<Utc> {
        let until = now + UNREADABLE_RETRY;
        self.unreadable.write().insert(key.clone(), until);
        tracing::warn!(
            kind = key.kind.label(),
            fingerprint = %key.fingerprint,
            %until,
            "subscription login's sign-in couldn't be read; the next login serves meanwhile"
        );
        until
    }

    /// Until when `key` is passed over at `now` for a sign-in that couldn't
    /// be read.
    pub fn unreadable_until(&self, key: &LoginKey, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let until = self.unreadable.read().get(key).copied()?;
        if until > now {
            return Some(until);
        }
        self.unreadable.write().retain(|_, until| *until > now);
        None
    }

    /// `key`'s sign-in was read: it is no longer passed over.
    pub fn note_readable(&self, key: &LoginKey) {
        if self.unreadable.read().contains_key(key) {
            self.unreadable.write().remove(key);
        }
    }

    /// Skip `slot` while it holds the value fingerprinted `value`: the
    /// provider refused that login for good.
    pub fn note_dead(&self, slot: &VaultSlot, value: &str) {
        tracing::warn!(slot = %slot.key, "subscription login refused; skipped until it is signed in again");
        self.dead.write().insert(
            slot.location(),
            Dead {
                value: value.to_string(),
                refusal: None,
                noted: Utc::now(),
            },
        );
    }

    /// Skip `slot` while it holds the value fingerprinted `value`, until
    /// `recheck_at`: the provider refused the login's account (`reason`),
    /// which can be put right without a new sign-in. Whether it is news —
    /// not already heard of this value since it last served — so the
    /// person is told once, not at every re-check.
    pub fn note_refused(
        &self,
        slot: &VaultSlot,
        value: &str,
        reason: &str,
        who: Option<String>,
        recheck_at: DateTime<Utc>,
    ) -> bool {
        tracing::warn!(
            slot = %slot.key,
            reason,
            %recheck_at,
            "subscription login's account refused; skipped until it is signed in again or re-checked"
        );
        let location = slot.location();
        let news = self
            .told
            .write()
            .insert((location.clone(), value.to_string()));
        self.dead.write().insert(
            location,
            Dead {
                value: value.to_string(),
                refusal: Some(Refusal {
                    reason: reason.to_string(),
                    who,
                    recheck_at,
                }),
                noted: Utc::now(),
            },
        );
        news
    }

    /// `slot`, whose value never changes (a Desk account's), was signed in
    /// again or served at `since`: a refusal heard by then is over, so it
    /// is no longer skipped, and a new one is news again.
    pub fn clear_dead_since(&self, slot: &VaultSlot, since: DateTime<Utc>) {
        let location = slot.location();
        let stale = self
            .dead
            .read()
            .get(&location)
            .is_some_and(|dead| dead.noted <= since);
        if stale {
            if let Some(dead) = self.dead.write().remove(&location) {
                self.told.write().remove(&(location, dead.value));
            }
            tracing::info!(slot = %slot.key, "refused login signed in again; tried again");
        }
    }

    /// `slot` served on the value fingerprinted `value`: should its account
    /// be refused again, that is news again.
    pub fn note_served(&self, slot: &VaultSlot, value: &str) {
        let told = (slot.location(), value.to_string());
        if self.told.read().contains(&told) {
            self.told.write().remove(&told);
        }
    }

    /// Whether `slot` still holds the value it was refused with. A new value
    /// clears the mark, and so does a refused account's re-check coming
    /// due: the next call is the re-check.
    pub fn is_dead(&self, slot: &VaultSlot, value: &str) -> bool {
        self.dead_at(slot, value, Utc::now()).is_some()
    }

    /// Why `slot` is skipped at `now` while it holds `value`: `Some(None)`
    /// refused for good, `Some(Some(refusal))` its account refused until
    /// the re-check, `None` not skipped.
    pub fn dead_at(
        &self,
        slot: &VaultSlot,
        value: &str,
        now: DateTime<Utc>,
    ) -> Option<Option<Refusal>> {
        let location = slot.location();
        let marked = self.dead.read().get(&location).cloned();
        match marked {
            Some(dead) if dead.value == value => match dead.refusal {
                Some(refusal) if refusal.recheck_at <= now => {
                    tracing::info!(slot = %slot.key, "re-checking a login whose account was refused");
                    self.dead.write().remove(&location);
                    None
                }
                refusal => Some(refusal),
            },
            Some(_) => {
                self.dead.write().remove(&location);
                None
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::subscription::SubscriptionKind;

    fn key(fingerprint: &str) -> LoginKey {
        LoginKey {
            kind: SubscriptionKind::ChatGpt,
            fingerprint: fingerprint.into(),
        }
    }

    fn rejected(resets_at: Option<DateTime<Utc>>) -> LimitSignal {
        LimitSignal {
            status: LimitStatus::Rejected,
            resets_at,
            window: None,
        }
    }

    fn slot() -> VaultSlot {
        super::super::test_support::claude_login("sk-ant-oat01-fixture").slot
    }

    #[test]
    fn an_unreadable_login_is_passed_over_for_a_while_or_until_it_is_read() {
        let store = CooldownStore::default();
        let k = key("unreadable");
        let now = Utc::now();
        let until = store.note_unreadable(&k, now);
        assert_eq!(until, now + UNREADABLE_RETRY);
        assert_eq!(store.unreadable_until(&k, now), Some(until));
        assert_eq!(store.until(&k, now), None, "never cooled as at a limit");
        assert_eq!(
            store.unreadable_until(&k, until),
            None,
            "read again once due"
        );
        store.note_unreadable(&k, now);
        store.note_readable(&k);
        assert_eq!(store.unreadable_until(&k, now), None);
    }

    #[test]
    fn a_refused_account_is_skipped_until_its_recheck_or_a_new_sign_in_and_told_once() {
        let store = CooldownStore::default();
        let slot = slot();
        let now = Utc::now();
        let recheck = now + REFUSED_RECHECK;
        let reason = "its organisation has turned off Claude Code access";
        assert!(
            store.note_refused(
                &slot,
                "v1",
                reason,
                Some("kim@example.com, Acme".into()),
                recheck
            ),
            "news"
        );
        assert_eq!(
            store.dead_at(&slot, "v1", now),
            Some(Some(Refusal {
                reason: reason.into(),
                who: Some("kim@example.com, Acme".into()),
                recheck_at: recheck
            }))
        );
        // Due: the next call is the re-check, and its refusal is not news.
        assert_eq!(store.dead_at(&slot, "v1", recheck), None);
        assert!(!store.note_refused(&slot, "v1", reason, None, recheck + REFUSED_RECHECK));
        // A new sign-in clears it.
        assert_eq!(store.dead_at(&slot, "v2", now), None);
        assert_eq!(store.dead_at(&slot, "v1", now), None);
        // Once the login served, a later refusal is news again.
        store.note_served(&slot, "v1");
        assert!(store.note_refused(&slot, "v1", reason, None, recheck));
        // A Desk account's value never changes: signing it in again after
        // the refusal clears it at once, and a new refusal is news.
        store.clear_dead_since(&slot, now - TimeDelta::minutes(1));
        assert!(
            store.dead_at(&slot, "v1", now).is_some(),
            "a sign-in before stands"
        );
        store.clear_dead_since(&slot, Utc::now());
        assert_eq!(store.dead_at(&slot, "v1", now), None);
        assert!(store.note_refused(&slot, "v1", reason, None, recheck));
        // A login refused for good has no re-check.
        store.note_dead(&slot, "v3");
        assert_eq!(
            store.dead_at(&slot, "v3", now + TimeDelta::days(30)),
            Some(None)
        );
    }

    #[test]
    fn rejected_signal_cools_until_its_reset_then_expires() {
        let store = CooldownStore::default();
        let now = Utc::now();
        let reset = now + TimeDelta::hours(3);
        store.note(&key("a"), &rejected(Some(reset)), now);
        assert_eq!(store.until(&key("a"), now), Some(reset));
        assert_eq!(store.until(&key("b"), now), None);
        assert_eq!(store.until(&key("a"), reset), None);
        assert!(
            store.cooling.read().is_empty(),
            "expired entries are pruned"
        );
    }

    #[test]
    fn extra_usage_cools_briefly_never_to_its_own_reset_and_one_models_limit_cools_nothing() {
        let store = CooldownStore::default();
        let now = Utc::now();
        let december = now + TimeDelta::days(20);
        let signal = |window: &str| LimitSignal {
            status: LimitStatus::Rejected,
            resets_at: Some(december),
            window: Some(window.into()),
        };
        store.note(&key("model"), &signal("seven_day_opus"), now);
        assert_eq!(store.until(&key("model"), now), None);
        store.note(&key("credit"), &signal("overage"), now);
        assert_eq!(
            store.until(&key("credit"), now),
            Some(now + UNKNOWN_RESET_COOLDOWN),
            "not December"
        );
        assert_eq!(store.cools_to(&key("credit")), Some(CoolsTo::Credit));
        // No plan's limit, and no reset said: briefly too.
        let seat = LimitSignal {
            resets_at: None,
            ..signal(OFF_PLAN)
        };
        store.note(&key("seat"), &seat, now);
        assert_eq!(
            store.until(&key("seat"), now),
            Some(now + UNKNOWN_RESET_COOLDOWN)
        );
        assert_eq!(store.cools_to(&key("seat")), Some(CoolsTo::Passing));
        // Nor does it end what a stop on the credit says of the plan.
        store.note(&key("credit"), &seat, now + TimeDelta::minutes(1));
        assert_eq!(store.cools_to(&key("credit")), Some(CoolsTo::Credit));
        let weekly = LimitSignal {
            status: LimitStatus::Rejected,
            resets_at: Some(now + TimeDelta::days(2)),
            window: Some("seven_day".into()),
        };
        store.note(&key("plan"), &weekly, now);
        assert_eq!(store.until(&key("plan"), now), weekly.resets_at);
    }

    #[test]
    fn a_refusal_heard_before_a_sign_in_or_a_success_no_longer_cools() {
        let store = CooldownStore::default();
        let now = Utc::now();
        let week = now + TimeDelta::days(3);
        store.note(&key("a"), &rejected(Some(week)), now);
        assert_eq!(store.cooling_at(&key("a"), now), Some((week, now)));
        // Signed in again (or a call succeeded) before it: it stands.
        store.clear_since(&key("a"), now - TimeDelta::minutes(1));
        assert_eq!(store.until(&key("a"), now), Some(week));
        // Since it: over.
        store.clear_since(&key("a"), now + TimeDelta::seconds(1));
        assert_eq!(store.until(&key("a"), now), None);
        // A refusal heard again later cools again, from then.
        let later = now + TimeDelta::minutes(5);
        store.note(&key("a"), &rejected(Some(week)), later);
        store.clear_since(&key("a"), now + TimeDelta::seconds(1));
        assert_eq!(store.cooling_at(&key("a"), later), Some((week, later)));
    }

    #[test]
    fn unknown_reset_cools_for_default_window() {
        let store = CooldownStore::default();
        let now = Utc::now();
        store.note(&key("a"), &rejected(None), now);
        assert_eq!(
            store.until(&key("a"), now),
            Some(now + UNKNOWN_RESET_COOLDOWN)
        );
        store.note(&key("b"), &rejected(Some(now - TimeDelta::minutes(1))), now);
        assert_eq!(
            store.until(&key("b"), now),
            Some(now + UNKNOWN_RESET_COOLDOWN),
            "a reset already past is no reset"
        );
        for k in ["a", "b"] {
            assert_eq!(store.cools_to(&key(k)), Some(CoolsTo::Unsaid));
        }
        // A throttle while it cools says nothing of that limit.
        let throttled = LimitSignal {
            window: Some(THROTTLED.into()),
            ..rejected(Some(now + TimeDelta::minutes(20)))
        };
        store.note(&key("b"), &throttled, now);
        assert_eq!(store.cools_to(&key("b")), Some(CoolsTo::Unsaid));
        store.note(&key("c"), &throttled, now);
        assert_eq!(store.cools_to(&key("c")), Some(CoolsTo::Passing));
        // Nor does a throttle still cooling hide a limit heard since.
        store.note(&key("c"), &rejected(None), now);
        assert_eq!(store.cools_to(&key("c")), Some(CoolsTo::Unsaid));
        // The reset, once one is said, is the plan's; and one said stands
        // though a later refusal says none.
        let week = now + TimeDelta::days(3);
        for signal in [rejected(Some(week)), rejected(None)] {
            store.note(&key("a"), &signal, now);
            assert_eq!(store.until(&key("a"), now), Some(week));
            assert_eq!(store.cools_to(&key("a")), Some(CoolsTo::Reset));
        }
    }

    #[test]
    fn a_warning_does_not_cool_and_a_shorter_reset_does_not_shorten() {
        let store = CooldownStore::default();
        let now = Utc::now();
        store.note(
            &key("a"),
            &LimitSignal {
                status: LimitStatus::Warning {
                    utilization: Some(0.95),
                },
                resets_at: Some(now + TimeDelta::hours(1)),
                window: None,
            },
            now,
        );
        assert_eq!(store.until(&key("a"), now), None);

        let weekly = now + TimeDelta::days(3);
        store.note(&key("a"), &rejected(Some(weekly)), now);
        store.note(&key("a"), &rejected(Some(now + TimeDelta::hours(1))), now);
        assert_eq!(store.until(&key("a"), now), Some(weekly));
    }
}
