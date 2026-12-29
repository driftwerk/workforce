//! The hub's ChatGPT logins, read on a timer: a login's plan is read from
//! the backend when nothing has said how full it is for a while, or when a
//! window it was waiting on has reset, so a plan that resets early shows,
//! and frees its login, without waiting on a call.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use workforce_agent::llm::responses::ResponsesError;
use workforce_common::subscription::LoginOwner;
use workforce_common::usage::{self, LoginRef, PlanKind, Reading, Window, SEVEN_DAY};
use workforce_desk::usage::{CheckState, LimitWindow, UsageCheck};

use super::plans::login_ref;
use super::postgres::PgFloorStore;
use crate::hub_core::leader_gate::LeaderGate;
use crate::hub_core::logins::chatgpt_auth::RefreshError;
use crate::hub_core::logins::chatgpt_backend::{ChatGptBackend, UsageError};
use crate::hub_core::logins::cooldown::CooldownStore;
use crate::hub_core::logins::limits::chatgpt_usage;
use crate::hub_core::logins::resolve::{Login, LoginKey};
use crate::hub_core::plan_guard::has_room;

/// How often the leader looks for logins due a read.
const TICK: Duration = Duration::from_secs(60);
/// How recent a reading Check now reports instead of reading again.
const RECENT: TimeDelta = TimeDelta::minutes(1);
/// How many logins are read at once.
const AT_ONCE: usize = 8;

/// Why a login wasn't read, in plain words, and how it stands for it.
type Unread = (CheckState, &'static str);

const REFUSED: Unread = (
    CheckState::Refused,
    "ChatGPT no longer accepts its sign-in: sign it in again",
);
const SWITCHED_OFF: Unread = (
    CheckState::Unread,
    "the hub's direct calls to ChatGPT are turned off",
);
const SAID_NOTHING: Unread = (
    CheckState::Unread,
    "ChatGPT said nothing of the plan's windows just now",
);

/// Where the logins' readings are kept, shared by every replica.
#[async_trait]
pub trait Readings: Send + Sync {
    async fn readings(&self) -> eyre::Result<Vec<Reading>>;
}

#[async_trait]
impl Readings for PgFloorStore {
    async fn readings(&self) -> eyre::Result<Vec<Reading>> {
        PgFloorStore::readings(self).await
    }
}

/// The ChatGPT logins the hub holds now.
pub type Logins = Arc<dyn Fn() -> Vec<Login> + Send + Sync>;

/// A login held back from reads: how many failed in a row, and until when.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Wait {
    failures: u32,
    until: DateTime<Utc>,
}

/// Reads the hub's ChatGPT logins' plans: on the leader, each login when
/// it is due; on any replica, every login at once when the person asks.
pub struct PlanReads {
    backend: ChatGptBackend,
    gate: Arc<LeaderGate>,
    kept: Arc<dyn Readings>,
    logins: Logins,
    waits: Mutex<HashMap<LoginKey, Wait>>,
    round: tokio::sync::Mutex<()>,
}

/// Whether a login whose kept reading is `kept`, cooling until `cooling`
/// and held back until `waits_until`, is due a read at `now`
/// ([`usage::read_due`]).
fn due(
    kept: Option<&Reading>,
    cooling: Option<DateTime<Utc>>,
    waits_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    waits_until.is_none_or(|until| until <= now)
        && usage::read_due(
            usage::Heard::reading(kept.map(|r| r.observed_at)),
            kept.map_or(&[], |r| &r.windows),
            cooling,
            now,
        )
        .is_some()
}

/// "ChatGPT plan · agents": a login as the person knows it.
fn name_of(login: &Login) -> String {
    let whose = match &login.owner {
        LoginOwner::Install => "the hub".to_string(),
        LoginOwner::Agent(_) => "agents".to_string(),
        LoginOwner::Person(_) => login
            .auth()
            .and_then(|auth| auth.account().email)
            .unwrap_or_else(|| "a person's own".to_string()),
    };
    format!("ChatGPT plan · {whose}")
}

/// "5-hour 12%, weekly 40%", as Desk says its own logins' windows.
fn windows_said(windows: &[Window]) -> String {
    let windows: Vec<LimitWindow> = windows.iter().cloned().map(LimitWindow::from).collect();
    workforce_desk::engine_accounts::windows_said(&windows)
}

/// Why a read that failed didn't read the login. A sign-in refused for
/// good was marked so by the read.
fn unread(error: &UsageError) -> Unread {
    match error {
        UsageError::Refresh(RefreshError::Transient(_)) => (
            CheckState::Unread,
            "its sign-in couldn't be refreshed just now",
        ),
        UsageError::Refresh(_) | UsageError::Backend(ResponsesError::Unauthorized(_)) => REFUSED,
        UsageError::Unusable(_) => (
            CheckState::Unread,
            "its sign-in carries nothing to read the plan with",
        ),
        UsageError::Backend(_) => (
            CheckState::Unread,
            "ChatGPT didn't give a usable answer just now",
        ),
    }
}

/// What reading the login named `name` found, as Check now says it at
/// `now`: a window whose reset passed [`usage::RESET_GRACE`] ago as begun
/// again, as reads wait for the provider.
fn check(name: String, read: Result<Vec<Window>, Unread>, now: DateTime<Utc>) -> UsageCheck {
    let read = read.map(|windows| usage::as_of(&windows, now - usage::RESET_GRACE));
    let (state, said, until) = match &read {
        Err((state, why)) => (*state, format!("{name} couldn't be read: {why}"), None),
        Ok(windows) if has_room(windows) => (
            CheckState::Room,
            format!("{name} has room: {}", windows_said(windows)),
            None,
        ),
        Ok(windows) => (
            CheckState::Full,
            format!("{name} is full: {}", windows_said(windows)),
            windows
                .iter()
                .filter(|w| w.minutes <= SEVEN_DAY && w.used_percent >= 100.0)
                .filter_map(|w| w.resets_at)
                .max(),
        ),
    };
    UsageCheck {
        kind: PlanKind::Chatgpt,
        name,
        state,
        said,
        windows: read
            .unwrap_or_default()
            .into_iter()
            .map(LimitWindow::from)
            .collect(),
        until,
    }
}

/// Whether `login` may be read at `now`: not refused for good.
fn signed_in(login: &Login, now: DateTime<Utc>) -> bool {
    CooldownStore::global()
        .dead_at(&login.slot, &login.credential.fingerprint(), now)
        .is_none()
}

/// The reading kept for the login kept as `key`.
fn kept_for<'a>(kept: &'a [Reading], key: &LoginRef) -> Option<&'a Reading> {
    kept.iter().find(|r| r.login == *key)
}

impl PlanReads {
    pub fn new(
        backend: ChatGptBackend,
        gate: Arc<LeaderGate>,
        kept: Arc<dyn Readings>,
        logins: Logins,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            gate,
            kept,
            logins,
            waits: Mutex::new(HashMap::new()),
            round: tokio::sync::Mutex::new(()),
        })
    }

    /// Reads the logins due a read every [`TICK`], until `cancel`.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = self.gate.wait_boot_singleton() => {}
        }
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => self.round(Utc::now()).await,
            }
        }
    }

    /// The logins the hub holds now, each with the key its readings are
    /// kept under.
    fn keyed(&self) -> Vec<(Login, LoginRef)> {
        (self.logins)()
            .into_iter()
            .filter_map(|login| login_ref(&login).map(|key| (login, key)))
            .collect()
    }

    /// On the leader, reads every login due a read at `now`. A replica that
    /// isn't the leader keeps no waits: it starts afresh when it becomes it.
    /// Nothing is read while the hub's direct ChatGPT calls are turned off.
    pub async fn round(&self, now: DateTime<Utc>) {
        if !self.gate.is_leader() || !self.backend.enabled() {
            self.waits.lock().clear();
            return;
        }
        let _round = self.round.lock().await;
        let kept = match self.kept.readings().await {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!(target: "floor", error = %format!("{e:#}"), "the plan readings couldn't be read; no login is read this round");
                return;
            }
        };
        let logins = self.keyed();
        let due: Vec<Login> = {
            let waits = self.waits.lock();
            logins
                .into_iter()
                .filter(|(login, key)| {
                    signed_in(login, now)
                        && due(
                            kept_for(&kept, key),
                            CooldownStore::global()
                                .cooling_at(&login.key, now)
                                .map(|(until, _)| until),
                            waits.get(&login.key).map(|w| w.until),
                            now,
                        )
                })
                .map(|(login, _)| login)
                .collect()
        };
        futures::stream::iter(due)
            .for_each_concurrent(AT_ONCE, |login| async move {
                let _ = self.read(&login, now).await;
            })
            .await;
    }

    /// Every login `mine` admits, read now whatever it waits on: one read in
    /// the last minute is reported as it was read, not read again. Waits on
    /// a round under way first, then reads only what is still stale.
    pub async fn check_now(&self, mine: impl Fn(&LoginRef) -> bool) -> Vec<UsageCheck> {
        let _round = self.round.lock().await;
        let now = Utc::now();
        let kept = self.kept.readings().await.unwrap_or_else(|e| {
            tracing::warn!(target: "floor", error = %format!("{e:#}"), "the plan readings couldn't be read; every login is read");
            Vec::new()
        });
        let logins: Vec<(Login, LoginRef)> = self
            .keyed()
            .into_iter()
            .filter(|(_, key)| mine(key))
            .collect();
        let kept = &kept;
        futures::stream::iter(logins)
            .map(|(login, key)| async move {
                let read = match kept_for(kept, &key).filter(|r| now - r.observed_at < RECENT) {
                    _ if !signed_in(&login, now) => Err(REFUSED),
                    Some(recent) => Ok(recent.windows.clone()),
                    None if !self.backend.enabled() => Err(SWITCHED_OFF),
                    None => self.read(&login, now).await,
                };
                check(name_of(&login), read, now)
            })
            .buffered(AT_ONCE)
            .collect()
            .await
    }

    /// Reads `login`'s plan and files what it says, as a call's headers are
    /// filed. Room in every plan window ends a cooldown heard before the
    /// read began. A read that fails waits longer each time; one that says
    /// nothing waits [`usage::READ_EVERY`].
    async fn read(&self, login: &Login, now: DateTime<Utc>) -> Result<Vec<Window>, Unread> {
        let began = Utc::now();
        let read = self.backend.usage(login).await.map(|snapshot| {
            let windows = chatgpt_usage(&snapshot);
            (snapshot.plan, windows)
        });
        match read {
            Ok((plan, windows)) if !windows.is_empty() => {
                login.observe_usage(plan.as_deref(), windows.clone());
                if has_room(&windows) {
                    CooldownStore::global().clear_since(&login.key, began);
                }
                self.waits.lock().remove(&login.key);
                Ok(windows)
            }
            Ok(_) => {
                self.waits.lock().insert(
                    login.key.clone(),
                    Wait {
                        failures: 0,
                        until: now + usage::READ_EVERY,
                    },
                );
                Err(SAID_NOTHING)
            }
            Err(e) => {
                let mut waits = self.waits.lock();
                let failures = waits.get(&login.key).map_or(0, |w| w.failures) + 1;
                let until = now + usage::read_backoff(failures);
                waits.insert(login.key.clone(), Wait { failures, until });
                tracing::warn!(target: "floor", kind = login.kind.label(), error = %e, failures, %until, "a ChatGPT login's plan couldn't be read");
                Err(unread(&e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_common::subscription::SubscriptionKind;

    use super::*;
    use crate::hub_core::logins::cooldown::{LimitSignal, LimitStatus};
    use crate::hub_core::logins::resolve::held;
    use crate::hub_core::logins::test_support::login as chatgpt_login;
    use crate::hub_core::plan_guard::PlanGuard;
    use crate::vault::Vault;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    fn reading(observed_at: DateTime<Utc>, resets_at: Option<DateTime<Utc>>) -> Reading {
        Reading {
            kind: PlanKind::Chatgpt,
            login: LoginRef::Hub {
                login: "k".into(),
                owner: None,
            },
            account: None,
            plan: None,
            windows: vec![Window {
                used_percent: 100.0,
                resets_at,
                minutes: 300,
            }],
            observed_at,
        }
    }

    #[test]
    fn a_login_is_due_by_its_kept_reading_its_cooldown_and_its_wait() {
        let now = at("2026-12-22T12:00:00Z");
        let mins = TimeDelta::minutes;
        let stale = reading(now - usage::READ_EVERY, Some(now + mins(60)));
        assert!(due(None, None, None, now), "nothing heard");
        assert!(
            due(Some(&stale), None, None, now),
            "full, heard a while ago"
        );
        let roomy = Reading {
            windows: vec![Window {
                used_percent: 30.0,
                ..stale.windows[0].clone()
            }],
            ..stale.clone()
        };
        assert!(
            !due(Some(&roomy), None, None, now),
            "room, a quarter of an hour on"
        );
        let idle = Reading {
            observed_at: now - usage::IDLE_READ_EVERY,
            ..roomy.clone()
        };
        assert!(due(Some(&idle), None, None, now), "room, half an hour on");
        assert!(
            due(Some(&roomy), Some(now + mins(60)), None, now),
            "cooling on a call's refusal"
        );
        assert!(
            !due(Some(&stale), None, Some(now + mins(1)), now),
            "inside its wait"
        );
        assert!(due(Some(&stale), None, Some(now), now), "past its wait");
    }

    #[derive(Default)]
    struct Kept(Mutex<Vec<Reading>>);

    #[async_trait]
    impl Readings for Kept {
        async fn readings(&self) -> eyre::Result<Vec<Reading>> {
            Ok(self.0.lock().clone())
        }
    }

    struct Hub {
        server: MockServer,
        reads: Arc<PlanReads>,
        kept: Arc<Kept>,
        leader: Arc<AtomicBool>,
        roomy: Login,
        broken: Login,
        _dir: tempfile::TempDir,
    }

    const USAGE: &str = r#"{"plan_type":"plus","rate_limit":{
        "primary_window":{"used_percent":12,"limit_window_seconds":18000,"reset_at":4102444800},
        "secondary_window":{"used_percent":40,"limit_window_seconds":604800,"reset_at":4103049600}}}"#;

    impl Hub {
        async fn new(enabled: bool) -> Self {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let vault = Arc::new(Vault::open(&dir.path().join("global.enc"), "test-key").unwrap());
            let (roomy, broken) = (
                format!("acct-{}", uuid::Uuid::new_v4()),
                format!("acct-{}", uuid::Uuid::new_v4()),
            );
            vault
                .set(
                    SubscriptionKind::ChatGpt.vault_key(),
                    &chatgpt_login(&roomy, "a0", "rt-0"),
                )
                .unwrap();
            vault
                .set(
                    &crate::user_config::per_user_key(
                        &uuid::Uuid::new_v4().to_string(),
                        SubscriptionKind::ChatGpt.vault_key(),
                    ),
                    &chatgpt_login(&broken, "b0", "rt-0"),
                )
                .unwrap();
            Mock::given(method("GET"))
                .and(path("/wham/usage"))
                .and(header("chatgpt-account-id", roomy.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_raw(USAGE, "application/json"))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wham/usage"))
                .and(header("chatgpt-account-id", broken.as_str()))
                .respond_with(ResponseTemplate::new(500).set_body_string("down"))
                .mount(&server)
                .await;
            let leader = Arc::new(AtomicBool::new(false));
            let gate = Arc::new(LeaderGate::default());
            gate.set_flag(Arc::clone(&leader));
            let kept = Arc::new(Kept::default());
            let logins: Logins = {
                let vault = Arc::clone(&vault);
                Arc::new(move || {
                    held(
                        SubscriptionKind::ChatGpt,
                        std::slice::from_ref(&vault),
                        Some(&vault),
                    )
                })
            };
            let all = logins();
            let of = |account: &str| {
                all.iter()
                    .find(|l| l.key.fingerprint.starts_with(account))
                    .cloned()
                    .unwrap()
            };
            let (roomy, broken) = (of(&roomy), of(&broken));
            let reads = PlanReads::new(
                ChatGptBackend::at(
                    &server.uri(),
                    format!("{}/oauth/token", server.uri()),
                    enabled,
                ),
                gate,
                Arc::clone(&kept) as Arc<dyn Readings>,
                logins,
            );
            Self {
                server,
                reads,
                kept,
                leader,
                roomy,
                broken,
                _dir: dir,
            }
        }

        async fn asked(&self, login: &Login) -> usize {
            let account = login.auth().unwrap().account_id().unwrap();
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| {
                    r.headers
                        .get("chatgpt-account-id")
                        .is_some_and(|v| v.to_str().unwrap() == account)
                })
                .count()
        }

        fn keep(&self, login: &Login, observed_at: DateTime<Utc>) {
            self.kept.0.lock().push(Reading {
                observed_at,
                login: login_ref(login).unwrap(),
                ..reading(observed_at, None)
            });
        }
    }

    #[tokio::test]
    async fn only_the_leader_reads_and_only_logins_due_filing_them_as_calls_do_and_backing_off() {
        let hub = Hub::new(true).await;
        let now = Utc::now();
        hub.reads.round(now).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (0, 0),
            "a replica that isn't the leader reads nothing"
        );

        CooldownStore::global().note(
            &hub.roomy.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(now + TimeDelta::hours(3)),
                window: Some("primary".into()),
            },
            now - TimeDelta::minutes(1),
        );
        hub.leader.store(true, Ordering::Relaxed);
        hub.reads.round(now).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (1, 1)
        );
        let standing = PlanGuard::global()
            .standing(&hub.roomy, Utc::now())
            .expect("filed as a call's reading is");
        assert_eq!(
            (standing.used_percent, standing.window_minutes),
            (40.0, 10_080)
        );
        assert_eq!(
            CooldownStore::global().until(&hub.roomy.key, Utc::now()),
            None,
            "room in every window ends the cooldown"
        );

        hub.keep(&hub.roomy, now);
        hub.reads.round(now + TimeDelta::minutes(1)).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (1, 1),
            "a fresh reading, and a failed read's wait"
        );
        hub.reads.round(now + TimeDelta::minutes(15)).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (2, 2)
        );
        hub.reads.round(now + TimeDelta::minutes(40)).await;
        assert_eq!(
            hub.asked(&hub.broken).await,
            2,
            "the second failure waits half an hour"
        );
        hub.reads.round(now + TimeDelta::minutes(45)).await;
        assert_eq!(hub.asked(&hub.broken).await, 3);

        hub.leader.store(false, Ordering::Relaxed);
        hub.reads.round(now + TimeDelta::minutes(46)).await;
        assert!(
            hub.reads.waits.lock().is_empty(),
            "a follower keeps no waits"
        );
    }

    #[tokio::test]
    async fn check_now_reads_every_login_it_may_whatever_its_wait_and_reports_a_recent_reading() {
        let hub = Hub::new(true).await;
        hub.leader.store(true, Ordering::Relaxed);
        hub.reads.round(Utc::now()).await;
        hub.keep(&hub.roomy, Utc::now());
        let checks = hub.reads.check_now(|_| true).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (1, 2),
            "the recent reading is reported, the waiting login read again"
        );
        let by = |state| checks.iter().find(|c| c.state == state).unwrap();
        let unread = by(CheckState::Unread);
        assert_eq!(
            unread.said,
            "ChatGPT plan · a person's own couldn't be read: ChatGPT didn't give a usable answer just now"
        );
        assert_eq!(by(CheckState::Full).name, "ChatGPT plan · the hub");
        assert_eq!(checks.len(), 2);

        let roomy = login_ref(&hub.roomy).unwrap();
        let mine = hub.reads.check_now(|key| *key == roomy).await;
        assert_eq!(mine.len(), 1, "only the logins the caller may see");
        assert_eq!(hub.asked(&hub.broken).await, 2);

        CooldownStore::global().note_dead(&hub.broken.slot, &hub.broken.credential.fingerprint());
        let refused = hub.reads.check_now(|key| *key != roomy).await;
        assert_eq!(
            (refused[0].state, hub.asked(&hub.broken).await),
            (CheckState::Refused, 2),
            "a sign-in refused for good is said so, not read"
        );
        hub.reads.round(Utc::now() + TimeDelta::hours(5)).await;
        assert_eq!(hub.asked(&hub.broken).await, 2, "nor read by the leader");
    }

    #[tokio::test]
    async fn nothing_is_read_while_the_hubs_direct_chatgpt_calls_are_off() {
        let hub = Hub::new(false).await;
        hub.leader.store(true, Ordering::Relaxed);
        hub.reads.round(Utc::now()).await;
        let checks = hub.reads.check_now(|_| true).await;
        assert_eq!(
            (hub.asked(&hub.roomy).await, hub.asked(&hub.broken).await),
            (0, 0)
        );
        assert!(
            checks.iter().all(|c| c.state == CheckState::Unread
                && c.said.ends_with(
                    "couldn't be read: the hub's direct calls to ChatGPT are turned off"
                )),
            "{checks:?}"
        );
    }

    #[test]
    fn a_check_says_how_full_each_window_is_in_plain_words() {
        let reset = at("2026-12-22T15:00:00Z");
        let window = |used, minutes, resets_at| Window {
            used_percent: used,
            resets_at,
            minutes,
        };
        let now = at("2026-12-22T12:00:00Z");
        let room = check(
            "ChatGPT plan · agents".into(),
            Ok(vec![window(12.4, 300, None), window(40.0, 10_080, None)]),
            now,
        );
        assert_eq!(room.state, CheckState::Room);
        assert_eq!(
            room.said,
            "ChatGPT plan · agents has room: 5-hour 12%, weekly 40%"
        );
        assert_eq!(room.windows.len(), 2);
        let full = check(
            "ChatGPT plan · agents".into(),
            Ok(vec![
                window(100.0, 300, Some(reset)),
                window(40.0, 10_080, None),
            ]),
            now,
        );
        assert_eq!(
            (full.state, full.until, full.said.as_str()),
            (
                CheckState::Full,
                Some(reset),
                "ChatGPT plan · agents is full: 5-hour 100%, weekly 40%"
            )
        );
        let on_the_reset = check(
            "ChatGPT plan · agents".into(),
            Ok(vec![window(100.0, 300, Some(reset))]),
            reset,
        );
        assert_eq!(
            on_the_reset.state,
            CheckState::Full,
            "a moment for the provider first"
        );
        let reset_since = check(
            "ChatGPT plan · agents".into(),
            Ok(vec![
                window(100.0, 300, Some(reset)),
                window(40.0, 10_080, None),
            ]),
            reset + usage::RESET_GRACE,
        );
        assert_eq!(
            (reset_since.state, reset_since.said.as_str()),
            (
                CheckState::Room,
                "ChatGPT plan · agents has room: 5-hour 0%, weekly 40%"
            )
        );
        assert_eq!(reset_since.windows[0].used_percent, 0.0);
    }
}
