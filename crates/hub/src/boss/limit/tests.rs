use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use parking_lot::Mutex;
use uuid::Uuid;
use workforce_common::persistence::SqliteStore;
use workforce_common::settings::BudgetConfig;
use workforce_common::telemetry::TelemetryStore;
use workforce_common::usage::{Window, SEVEN_DAY};
use workforce_common::work_use::{Work, WorkClass, WorkUseRow};
use workforce_core::budget::{Budget, Standing};

use super::*;
use crate::boss::store::{MemoryBossStore, NoticeState};
use crate::boss::BossKey;
use crate::cost_governor::{Ceilings, Verdict};
use crate::hub_core::plan_guard::PlanGuard;

/// The person's settings on Desk: their limit, and whether their bosses
/// keep coordinating past it, when they said.
struct Settings {
    pause_at: f64,
    coordinate_past: Option<bool>,
    budgets: Vec<Budget>,
}

impl Ceilings for Settings {
    fn budgets(&self, _: &str) -> Vec<Budget> {
        self.budgets.clone()
    }
    fn held(&self, _: &str) -> Option<String> {
        None
    }
    fn stand(&self, _: &str, _: Vec<Standing>, _: bool) -> Verdict {
        Verdict::Proceed
    }
    fn plan_pause_at(&self) -> Option<f64> {
        Some(self.pause_at)
    }
    fn plan_coordinate_past(&self) -> Option<bool> {
        self.coordinate_past
    }
}

/// What every replica told the person, together.
#[derive(Default)]
pub(crate) struct Told {
    said: Mutex<Vec<String>>,
    cards: Mutex<Vec<String>>,
    closed: Mutex<usize>,
}

impl Told {
    pub(crate) fn said(&self) -> Vec<String> {
        self.said.lock().clone()
    }
}

/// One hub replica: its own governor and plan guard, on the install's one
/// usage store and boss store.
pub(crate) struct Replica {
    governor: crate::cost_governor::CostGovernor,
    login: Login,
    person: String,
    pub(crate) spent: Mutex<Option<DateTime<Utc>>>,
    /// Whether no reset was said for `spent`.
    unsaid: Mutex<bool>,
    store: Arc<dyn BossStore>,
    told: Arc<Told>,
}

impl Replica {
    fn guard(&self) -> &Arc<PlanGuard> {
        self.governor.plan_guard()
    }
}

#[async_trait]
impl Hub for Replica {
    /// The person's main conversations and their children, as Desk's own
    /// limits read them.
    async fn conversations(&self) -> Vec<Conversation> {
        let mut found = Vec::new();
        for main in self.store.of_person(&self.person).await.unwrap() {
            let children = self.store.children(main.id, false).await.unwrap();
            found.push(main);
            found.extend(children);
        }
        found
    }

    async fn reading(&self, c: &Conversation) -> Option<Reading> {
        Some(reading_of(
            &self.governor,
            c,
            "Desk",
            Some(&self.login),
            self.spent.lock().map(|until| FreesUp {
                until,
                told: !*self.unsaid.lock(),
            }),
            3,
        ))
    }

    async fn say(&self, _: &Conversation, text: String, _: String) {
        self.told.said.lock().push(text);
    }

    async fn ask_go_on(&self, _: &Conversation, key: String, _: String) {
        let mut cards = self.told.cards.lock();
        if !cards.contains(&key) {
            cards.push(key);
        }
    }

    async fn close_go_on(&self, _: &Conversation, _: &str) {
        *self.told.closed.lock() += 1;
    }

    fn release(&self, _: &Conversation, work: &Work) {
        self.guard().release(&work.key);
    }

    fn timezone(&self) -> Tz {
        chrono_tz::UTC
    }
}

/// An install: one usage store, one boss store and one login, the
/// person's settings, and what its replicas told them.
pub(crate) struct Install {
    usage: Arc<dyn TelemetryStore>,
    store: Arc<dyn BossStore>,
    /// Whom its conversations are with: one of their own on a shared store.
    person: String,
    token: String,
    cfg: BudgetConfig,
    settings: Option<(f64, Option<bool>)>,
    /// The person's budgets of the boss.
    budgets: Vec<Budget>,
    pub(crate) told: Arc<Told>,
}

impl Install {
    pub(crate) fn new(store: Arc<dyn BossStore>, settings: Option<(f64, Option<bool>)>) -> Self {
        Self {
            usage: Arc::new(SqliteStore::in_memory().unwrap()),
            store,
            person: format!("person-{}", Uuid::new_v4().simple()),
            token: format!("limit-{}", Uuid::new_v4().simple()),
            cfg: BudgetConfig::default(),
            settings,
            budgets: Vec::new(),
            told: Arc::default(),
        }
    }

    pub(crate) fn replica(&self) -> (Arc<Replica>, Arc<Limits>) {
        self.replica_holding(crate::hub_core::plan_guard::RUNAWAY_HOLD)
    }

    /// [`Self::replica`], its runaways lifting by themselves `hold` after
    /// they paused.
    pub(crate) fn replica_holding(&self, hold: chrono::Duration) -> (Arc<Replica>, Arc<Limits>) {
        let guard = Arc::new(PlanGuard::new());
        guard.keep_in(Arc::clone(&self.usage));
        let governor = crate::cost_governor::CostGovernor::new(
            Arc::clone(&self.usage),
            self.cfg.clone(),
            chrono_tz::UTC,
        )
        .with_plan_guard(guard);
        if let Some((pause_at, coordinate_past)) = self.settings {
            governor.use_ceilings(Arc::new(Settings {
                pause_at,
                coordinate_past,
                budgets: self.budgets.clone(),
            }));
        }
        let replica = Arc::new(Replica {
            governor,
            login: crate::hub_core::logins::test_support::claude_login(&self.token),
            person: self.person.clone(),
            spent: Mutex::new(None),
            unsaid: Mutex::new(false),
            store: Arc::clone(&self.store),
            told: Arc::clone(&self.told),
        });
        let limits = Limits::holding_runaways(Arc::clone(&self.store), replica.clone(), hold);
        (replica, limits)
    }

    pub(crate) fn store(&self) -> Arc<dyn BossStore> {
        Arc::clone(&self.store)
    }

    pub(crate) async fn conversation(&self) -> Conversation {
        self.store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", &self.person))
            .await
            .unwrap()
    }

    async fn now(&self, id: Uuid) -> Conversation {
        self.store.conversation(id).await.unwrap().unwrap()
    }

    async fn limit_notices(&self, id: Uuid) -> Vec<String> {
        self.store
            .pending(id, 100)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.notice.kind == NoticeKind::Limit)
            .map(|n| n.notice.text)
            .collect()
    }
}

fn weekly(used: f64, resets_at: Option<DateTime<Utc>>) -> Window {
    Window {
        used_percent: used,
        resets_at,
        minutes: SEVEN_DAY,
    }
}

/// `replica`'s plan read now at `used` percent, resetting two days from now:
/// a later call's reset is later, so a test reading one window twice says
/// its reset itself ([`read_saying`]).
pub(crate) fn read(replica: &Replica, used: f64) {
    let now = Utc::now();
    read_saying(replica, used, Some(now + chrono::Duration::days(2)), now);
}

/// `replica`'s plan read at `at`, the plan saying it resets at `resets_at`.
fn read_saying(replica: &Replica, used: f64, resets_at: Option<DateTime<Utc>>, at: DateTime<Utc>) {
    replica
        .guard()
        .observe(&replica.login, &[weekly(used, resets_at)], at);
}

pub(crate) fn memory() -> Arc<dyn BossStore> {
    Arc::new(MemoryBossStore::default())
}

#[tokio::test]
async fn coordinating_past_the_limit_is_on_by_default_and_said_once_without_a_model() {
    assert!(workforce_common::settings::PlanGuardConfig::default().coordinate_past);
    let install = Install::new(memory(), None);
    let (a, limits) = install.replica();
    assert!(a.governor.coordinates_past(), "on by default");
    let c = install.conversation().await;
    let reset = Some(Utc::now() + chrono::Duration::days(2));
    read_saying(&a, 96.0, reset, Utc::now());

    let Round::Run(work) = limits.before_round(&c).await.unwrap() else {
        panic!("the boss's turn runs past the limit");
    };
    assert_eq!(work.class, WorkClass::Coordination);
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with("Your weekly Claude plan is at 96% (your limit is 90%)."),
        "{}",
        said[0]
    );
    assert!(said[0].contains("3 sessions, 0 watches"), "{}", said[0]);
    assert!(said[0].contains("won't start new work"), "{}", said[0]);
    assert!(said[0].contains("the plan resets"), "{}", said[0]);
    assert_eq!(install.told.cards.lock().len(), 1, "a go-on card");
    let notices = install.limit_notices(c.id).await;
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].contains("crew.start refuses them"),
        "{}",
        notices[0]
    );

    let refused = limits
        .start_refused(&c)
        .await
        .expect("crew.start is refused");
    assert!(refused.starts_with("Not started: your weekly Claude plan is at 96%, past the person's 90% limit for starting new work. Ask them to say go on, or wait until "), "{refused}");

    let (b, again) = install.replica();
    read_saying(&b, 97.0, reset, Utc::now());
    assert!(matches!(
        again.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    assert!(again.sweep().await.is_empty());
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    assert_eq!(
        install.told.said().len(),
        1,
        "told once across replicas and rounds"
    );
    assert_eq!(install.limit_notices(c.id).await.len(), 1);

    let job = Work::job("desk", "j1", "email check");
    assert!(
        matches!(
            workforce_common::work_use::sync_within_opt(Some(job), || a.governor.preflight_on(
                "desk",
                Some(install.person.as_str()),
                crate::cost_governor::OnPlan {
                    login: Some(&a.login)
                }
            )),
            Admission::Waits(_)
        ),
        "other background work still waits at the limit"
    );
}

/// Each of `readings`, a reset said and when it was read, met in turn by a
/// replica of its own past the limit: how often the person was told, was
/// asked to go on, and the boss was told.
async fn told_of(readings: &[(Option<DateTime<Utc>>, DateTime<Utc>)]) -> (usize, usize, usize) {
    let install = Install::new(memory(), None);
    let c = install.conversation().await;
    for (resets_at, at) in readings {
        let (replica, limits) = install.replica();
        read_saying(&replica, 96.0, *resets_at, *at);
        assert!(matches!(
            limits.before_round(&c).await.unwrap(),
            Round::Run(_)
        ));
    }
    let cards = install.told.cards.lock().len();
    let notices = install.limit_notices(c.id).await.len();
    (install.told.said().len(), cards, notices)
}

#[tokio::test]
async fn a_reset_that_shifts_a_little_between_readings_is_told_once() {
    let now = Utc::now();
    let reset = now + chrono::Duration::days(2);
    let shifted = |seconds| Some(reset + chrono::Duration::seconds(seconds));
    let readings = [shifted(0), shifted(1), shifted(-1), shifted(90)].map(|r| (r, now));
    assert_eq!(told_of(&readings).await, (1, 1, 1));
}

#[tokio::test]
async fn a_plan_that_says_no_reset_is_told_once_however_often_it_is_read() {
    let now = Utc::now();
    let readings = [3_600, 600, 5, 0].map(|ago| (None, now - chrono::Duration::seconds(ago)));
    assert_eq!(told_of(&readings).await, (1, 1, 1));
}

#[tokio::test]
async fn a_reset_said_by_only_some_readings_is_told_once() {
    let now = Utc::now();
    let reset = Some(now + chrono::Duration::days(2));
    assert_eq!(
        told_of(&[(reset, now), (None, now)]).await,
        (1, 1, 1),
        "said, then not"
    );
    assert_eq!(
        told_of(&[(None, now), (reset, now)]).await,
        (1, 1, 1),
        "not said, then said"
    );
}

#[tokio::test]
async fn the_next_limit_period_is_told_again() {
    let now = Utc::now();
    let reset = now + chrono::Duration::days(2);
    let next = reset + chrono::Duration::days(7);
    assert_eq!(
        told_of(&[(Some(reset), now), (Some(next), now)]).await,
        (2, 2, 2)
    );
}

/// The crossing of a weekly window held until `until`, `said` by the plan or
/// not.
fn held_until(until: DateTime<Utc>, said: bool) -> Held {
    Held {
        standing: crate::hub_core::plan_guard::PlanStanding {
            plan: workforce_common::usage::PlanKind::Claude,
            used_percent: 96.0,
            window_minutes: SEVEN_DAY,
            resets_at: said.then_some(until),
        },
        threshold: 90.0,
        until,
    }
}

#[test]
fn a_crossing_told_is_of_the_same_limit_period_only_while_that_can_last() {
    let now = Utc::now();
    let days = chrono::Duration::days;
    let seconds = chrono::Duration::seconds;
    let same = |told: Held, held: Held| {
        let told = crossing(Uuid::new_v4(), &told, now, chrono_tz::UTC);
        same_period(&told.dedupe, &held, now)
    };
    let said = |until| held_until(until, true);
    let unsaid = |until| held_until(until, false);
    let reset = now + days(2);

    assert!(same(said(reset), said(reset + seconds(60))));
    assert!(same(said(reset), said(reset - seconds(60))));
    assert!(!same(said(reset), said(reset + seconds(180))));
    assert!(!same(said(reset), said(reset + days(7))), "the next week");

    assert!(same(unsaid(now + days(6)), unsaid(now + days(7))));
    assert!(!same(unsaid(now - seconds(1)), unsaid(now + days(7))));
    assert!(same(said(reset), unsaid(now + days(7))));
    assert!(!same(said(now - seconds(1)), unsaid(now + days(7))));
    assert!(same(unsaid(now + days(6)), said(reset)));
    assert!(!same(unsaid(now + days(1)), said(reset)), "a later period");

    let mut other = said(reset);
    other.standing.window_minutes = workforce_common::usage::FIVE_HOUR;
    assert!(!same(other, said(reset)), "another window");
}

#[tokio::test]
async fn a_plan_that_says_no_reset_is_told_again_once_the_period_told_is_over() {
    let install = Install::new(memory(), None);
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let now = Utc::now();
    let over = held_until(now - chrono::Duration::seconds(1), false);
    let told = crossing(c.id, &over, now, chrono_tz::UTC);
    assert!(install.store.record(&told).await.unwrap().is_some());
    read_saying(&a, 96.0, None, now);
    limits.before_round(&c).await.unwrap();
    assert_eq!(install.told.said().len(), 1, "the new period is told");
}

#[tokio::test]
async fn going_back_to_a_login_already_told_of_is_not_told_again() {
    let mut install = Install::new(memory(), None);
    let c = install.conversation().await;
    let now = Utc::now();
    let mut logins = Vec::new();
    for days in [2, 4] {
        install.token = format!("limit-{}", Uuid::new_v4().simple());
        let (replica, limits) = install.replica();
        let reset = Some(now + chrono::Duration::days(days));
        read_saying(&replica, 96.0, reset, now);
        logins.push(limits);
    }
    for limits in [&logins[0], &logins[1], &logins[0]] {
        limits.before_round(&c).await.unwrap();
    }
    assert_eq!(install.told.said().len(), 2, "each login's window once");
}

/// Two replicas whose own readings differ by a second meet a crossing at the
/// same moment.
async fn a_crossing_two_replicas_meet_at_once_is_told_once(store: Arc<dyn BossStore>) {
    for resets in [true, false] {
        for _ in 0..8 {
            let mut install = Install::new(Arc::clone(&store), None);
            let c = install.conversation().await;
            let now = Utc::now();
            let reset = |s: i64| resets.then(|| now + chrono::Duration::seconds(172_800 + s));
            let (a, one) = install.replica();
            // A usage store of its own, so each goes by its own reading.
            install.usage = Arc::new(SqliteStore::in_memory().unwrap());
            let (b, two) = install.replica();
            read_saying(&a, 96.0, reset(0), now - chrono::Duration::seconds(1));
            read_saying(&b, 96.0, reset(1), now);
            let (x, y) = tokio::join!(one.before_round(&c), two.before_round(&c));
            assert!(matches!(
                (x.unwrap(), y.unwrap()),
                (Round::Run(_), Round::Run(_))
            ));
            assert_eq!(install.told.said().len(), 1, "reset said: {resets}");
            assert_eq!(install.told.cards.lock().len(), 1);
            assert_eq!(install.limit_notices(c.id).await.len(), 1);
        }
    }
}

#[tokio::test]
async fn a_crossing_two_replicas_meet_at_once_is_told_once_in_memory() {
    a_crossing_two_replicas_meet_at_once_is_told_once(memory()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crossing_two_replicas_meet_at_once_is_told_once_on_postgres() {
    use crate::boss::store::postgres::PostgresBossStore;
    workforce_postgres::test_support::with_test_pool(PostgresBossStore::build_pool, |pool| async {
        let store = PostgresBossStore::with_pool(pool).await.unwrap();
        a_crossing_two_replicas_meet_at_once_is_told_once(Arc::new(store)).await;
    })
    .await;
}

#[tokio::test]
async fn under_the_limit_nothing_is_said_or_refused() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 60.0);
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    assert!(limits.start_refused(&c).await.is_none());
    assert!(install.told.said().is_empty());
    assert!(install.limit_notices(c.id).await.is_empty());
}

#[tokio::test]
async fn with_the_setting_off_it_pauses_as_asked_and_is_back_once_when_under() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let (b, other) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);

    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(other.before_round(&c).await.unwrap(), Round::Held);
    let pause = install.now(c.id).await.pause.expect("paused");
    assert_eq!(pause.why, PauseWhy::Limit);
    assert!(
        pause.until.is_some_and(|u| u > Utc::now()),
        "until the window lapses"
    );
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("Your weekly Claude plan is at 96% (your limit), so I've paused, as you asked. 3 sessions keep running with nobody steering them, and 0 watches keep recording what happens; nothing is lost. I'll pick up when usage is under your limit or at the reset, "), "{}", said[0]);
    assert!(said[0].ends_with(", or say \"go on\"."), "{}", said[0]);
    assert_eq!(install.told.cards.lock().len(), 1);

    let kept = NewNotice {
        conversation: c.id,
        kind: NoticeKind::TurnEnd,
        source: "desk".into(),
        about: None,
        dedupe: "turn-1".into(),
        text: "Ticket 3 finished".into(),
        at: Utc::now(),
        digest: None,
    };
    assert!(install.store.record(&kept).await.unwrap().is_some());
    assert!(limits.sweep().await.is_empty(), "still over");

    read(&b, 40.0);
    let (one, two) = tokio::join!(limits.sweep(), other.sweep());
    assert_eq!(one.len() + two.len(), 1, "lifted by one replica");
    assert!(install.now(c.id).await.pause.is_none());
    let said = install.told.said();
    assert_eq!(said.len(), 2, "{said:?}");
    assert_eq!(
        said[1],
        "Back: your plan is under your limit again. I'm picking up what came in while I was paused."
    );
    assert!(*install.told.closed.lock() >= 1, "its card closed");
    let pending = install.store.pending(c.id, 100).await.unwrap();
    assert!(pending
        .iter()
        .any(|n| n.notice.dedupe == "turn-1" && n.state == NoticeState::Pending));
    assert!(install
        .limit_notices(c.id)
        .await
        .iter()
        .any(|t| t.starts_with("You're running again after a pause (limit)")));
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
}

/// DW-1302 §3.2: Watch, which drives the sessions, hears of a crossing of
/// the person's limit and of their go on as main does, once.
#[tokio::test]
async fn watch_hears_the_limit_crossed_and_the_go_on_beside_main() {
    let install = Install::new(memory(), None);
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let watch = install
        .store()
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    read(&a, 96.0);
    for round in [&c, &watch] {
        assert!(matches!(
            limits.before_round(round).await.unwrap(),
            Round::Run(_)
        ));
    }
    let crossed = install.limit_notices(watch.id).await;
    assert_eq!(crossed.len(), 1, "{crossed:?}");
    assert!(
        crossed[0].contains("crew.start refuses them"),
        "{}",
        crossed[0]
    );

    limits.go_on(c.id).await.unwrap();
    assert!(install
        .limit_notices(watch.id)
        .await
        .iter()
        .any(|t| t.starts_with("The person said go on")));
}

/// Watch's copy of a limit crossed failing keeps nothing from the person:
/// they are told, and asked whether it goes on, all the same.
#[tokio::test]
async fn the_person_hears_the_limit_crossed_though_watch_can_t_be_told() {
    let store = Arc::new(MemoryBossStore::default());
    let install = Install::new(store.clone(), None);
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let watch = install
        .store()
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    read(&a, 96.0);
    store.fail_records(1);
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(install.told.cards.lock().len(), 1, "a go-on card");
    assert_eq!(install.limit_notices(c.id).await.len(), 1);
    assert!(
        install.limit_notices(watch.id).await.is_empty(),
        "Watch's copy was what failed"
    );
}

/// What the limit holds back failing to be read never leaves a crossing
/// kept but untold: the person is told of it without.
#[tokio::test]
async fn a_limit_crossed_is_told_though_what_it_holds_back_can_t_be_read() {
    let store = Arc::new(MemoryBossStore::default());
    let install = Install::new(store.clone(), None);
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);
    store.fail_watch_reads();
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("coordinating what's running (") && !said[0].contains("watch"),
        "{}",
        said[0]
    );
    assert_eq!(install.told.cards.lock().len(), 1, "a go-on card");
}

#[tokio::test]
async fn going_on_lifts_the_start_refusal_and_a_limit_pause() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);

    let card = install.told.cards.lock()[0].clone();
    let options = vec![GO_ON.to_string()];
    assert_eq!(go_on_of(&card, &options, " go on "), Some(c.id));
    assert_eq!(go_on_of(&card, &options, "Keep"), None);
    assert_eq!(go_on_of("ask:none:x", &options, GO_ON), None);

    let said = limits.go_on(c.id).await.unwrap();
    assert!(
        said.starts_with("Going on. New work starts past your limit until "),
        "{said}"
    );
    let c = install.now(c.id).await;
    assert!(c.pause.is_none());
    assert!(c.go_on_until.is_some_and(|u| u > Utc::now()));
    assert!(limits.start_refused(&c).await.is_none());
    let Round::Run(work) = limits.before_round(&c).await.unwrap() else {
        panic!("it runs once the person said go on");
    };
    assert!(work.allowed.past_limit(Utc::now()));
    let told = install.told.said();
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(
        told[1].starts_with("Back: going on past your limit until "),
        "{}",
        told[1]
    );
    assert!(install
        .limit_notices(c.id)
        .await
        .iter()
        .any(|t| t.starts_with("The person said go on")));
}

async fn a_spent_plan_pauses_until_its_reset_and_is_back_once(store: Arc<dyn BossStore>) {
    let install = Install::new(store, Some((95.0, None)));
    let (a, limits) = install.replica();
    let (b, other) = install.replica();
    let c = install.conversation().await;
    let reset = Utc::now() + chrono::Duration::milliseconds(300);
    *a.spent.lock() = Some(reset);
    *b.spent.lock() = Some(reset);

    let (one, two) = tokio::join!(limits.before_round(&c), other.before_round(&c));
    assert_eq!((one.unwrap(), two.unwrap()), (Round::Held, Round::Held));
    let pause = install.now(c.id).await.pause.expect("paused");
    assert_eq!(pause.why, PauseWhy::Plan);
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with(
            "I've hit your plan's limit, and no other login of yours could take my turns. Paused until "
        ),
        "{}",
        said[0]
    );
    assert!(
        install.told.cards.lock().is_empty(),
        "going on can't lift a spent plan"
    );
    assert!(limits.sweep().await.is_empty(), "not reset yet");

    tokio::time::sleep(Duration::from_millis(400)).await;
    *a.spent.lock() = None;
    *b.spent.lock() = None;
    let (one, two) = tokio::join!(limits.sweep(), other.sweep());
    assert_eq!(one.into_iter().chain(two).collect::<Vec<_>>(), vec![c.id]);
    let said = install.told.said();
    assert_eq!(
        said.iter().filter(|s| s.starts_with("Back")).count(),
        1,
        "{said:?}"
    );
    assert_eq!(
        said[1],
        "Back: a login can take my turns again. I'm picking up what came in while I was paused."
    );
    assert!(install.now(c.id).await.pause.is_none());
}

#[tokio::test]
async fn a_spent_plan_pauses_until_its_reset_and_is_back_once_in_memory() {
    a_spent_plan_pauses_until_its_reset_and_is_back_once(memory()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_plan_pauses_until_its_reset_and_is_back_once_on_postgres() {
    use crate::boss::store::postgres::PostgresBossStore;
    workforce_postgres::test_support::with_test_pool(PostgresBossStore::build_pool, |pool| async {
        let store = PostgresBossStore::with_pool(pool).await.unwrap();
        a_spent_plan_pauses_until_its_reset_and_is_back_once(Arc::new(store)).await;
    })
    .await;
}

#[tokio::test]
async fn a_runaway_stops_a_coordinating_boss_until_the_person_says_go_on_on_any_replica() {
    let mut install = Install::new(memory(), Some((95.0, None)));
    install.cfg.plan.runaway_turns_per_hour = 2;
    let (a, limits) = install.replica();
    let (_, other) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);
    let work = Work::coordination("desk", &install.person, "Desk");
    for _ in 0..10 {
        install
            .usage
            .record_work_use(&WorkUseRow::turn(
                &work,
                Some(install.person.as_str()),
                Some("claude"),
                Utc::now(),
            ))
            .unwrap();
    }

    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Runaway),
        "never exempt from the runaway check"
    );
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("I've stopped myself: "), "{}", said[0]);
    assert!(
        said[0].ends_with("Say \"go on\" when you want me back."),
        "{}",
        said[0]
    );
    assert!(
        other.sweep().await.is_empty(),
        "a runaway still running away stays, on any replica"
    );

    other.go_on(c.id).await.unwrap();
    let c = install.now(c.id).await;
    assert!(c.pause.is_none());
    assert!(
        matches!(limits.before_round(&c).await.unwrap(), Round::Run(_)),
        "the replica that stopped it lets it go too"
    );
    assert!(matches!(
        other.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    assert!(
        a.guard().stop_of(&work.key, Utc::now()).is_none(),
        "its stop is let go of where it was made"
    );
    assert_eq!(
        install
            .told
            .said()
            .iter()
            .filter(|s| s.starts_with("Back: going on, as you said."))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_runaway_the_sweep_finds_keeps_its_go_on_card() {
    let mut install = Install::new(memory(), Some((95.0, None)));
    install.cfg.plan.runaway_turns_per_hour = 2;
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 50.0);
    let work = Work::coordination("desk", &install.person, "Desk");
    for _ in 0..10 {
        install
            .usage
            .record_work_use(&WorkUseRow::turn(
                &work,
                Some(install.person.as_str()),
                Some("claude"),
                Utc::now(),
            ))
            .unwrap();
    }
    assert!(limits.sweep().await.is_empty());
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Runaway)
    );
    assert_eq!(install.told.cards.lock().len(), 1);
    assert_eq!(
        *install.told.closed.lock(),
        0,
        "the card it was just asked on stays open, under the limit or not"
    );
}

#[tokio::test]
async fn a_spent_plan_lifts_as_soon_as_any_route_serves_long_before_its_reset() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    *a.spent.lock() = Some(Utc::now() + chrono::Duration::days(3));
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    let pause = install.now(c.id).await.pause.expect("paused");
    assert!(pause
        .until
        .is_some_and(|u| u > Utc::now() + chrono::Duration::days(2)));
    assert!(install.told.said()[0]
        .contains("I'm back by myself as soon as any login or provider can serve me"));
    assert!(limits.sweep().await.is_empty(), "every route still spent");

    *a.spent.lock() = None;
    assert_eq!(
        limits.sweep().await,
        vec![c.id],
        "another login with room, a sign-in or a switch of provider lifts it now"
    );
    assert!(install.now(c.id).await.pause.is_none());
    assert_eq!(
        install.told.said().last().map(String::as_str),
        Some("Back: a login can take my turns again. I'm picking up what came in while I was paused.")
    );
}

/// A model held on every login with no reset said: the boss pauses, never
/// tells the time it is tried again as a reset, and is back all the same.
#[tokio::test]
async fn a_spent_plan_with_no_reset_said_names_no_time() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let key = BossKey::main("desk", &install.person);
    *a.spent.lock() = Some(Utc::now() + chrono::Duration::days(7));
    *a.unsaid.lock() = true;
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(install.now(c.id).await.pause.unwrap().until, None);
    limits.person_wrote(&key, "are you there?").await.unwrap();
    let said = install.told.said();
    assert!(
        said[0].contains("Paused for now: I'm back by myself"),
        "{said:?}"
    );
    assert!(
        said[1].starts_with("I'm paused: every login I can run on is at its limit, so"),
        "{said:?}"
    );

    *a.spent.lock() = None;
    assert_eq!(limits.sweep().await, [c.id], "back once a login serves");
}

#[tokio::test]
async fn writing_to_a_boss_paused_on_a_spent_plan_answers_plainly_or_brings_it_back() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let key = BossKey::main("desk", &install.person);
    *a.spent.lock() = Some(Utc::now() + chrono::Duration::days(3));
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);

    assert_eq!(
        limits.person_wrote(&key, "are you there?").await.unwrap(),
        None,
        "still spent: no turn runs"
    );
    let told = install.told.said();
    let answer = told.last().unwrap();
    assert!(
        answer.starts_with("I'm paused: every login I can run on is at its limit until "),
        "{answer}"
    );
    assert!(
        answer.ends_with("Switch me to another provider, or sign in another account with room, and I'll carry on by myself."),
        "{answer}"
    );
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Plan)
    );

    *a.spent.lock() = None;
    assert_eq!(
        limits
            .person_wrote(&key, "I switched you to ChatGPT")
            .await
            .unwrap(),
        Some(c.id),
        "a route serves now: back at once, and woken for what they wrote"
    );
    assert!(install.now(c.id).await.pause.is_none());
    assert!(install
        .told
        .said()
        .last()
        .is_some_and(|s| s.starts_with("Back: a login can take my turns again.")));
    assert_eq!(limits.person_wrote(&key, "thanks").await.unwrap(), None);
}

#[tokio::test]
async fn going_on_says_what_still_holds_a_spent_plan() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);
    *a.spent.lock() = Some(Utc::now() + chrono::Duration::hours(2));
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    let said = limits.go_on(c.id).await.unwrap();
    assert!(
        said.starts_with("It stays paused: your plan is spent until "),
        "{said}"
    );
    assert!(
        said.contains("New work starts past your limit until "),
        "{said}"
    );
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Plan)
    );
}

#[tokio::test]
async fn turning_the_setting_on_while_paused_lets_it_coordinate_and_says_so_once() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    read(&a, 96.0);
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert!(
        install.limit_notices(c.id).await.is_empty(),
        "a paused boss isn't told to keep coordinating"
    );

    let (_, on) = Install {
        usage: Arc::clone(&install.usage),
        store: Arc::clone(&install.store),
        person: install.person.clone(),
        token: install.token.clone(),
        cfg: install.cfg.clone(),
        settings: Some((95.0, Some(true))),
        budgets: Vec::new(),
        told: Arc::clone(&install.told),
    }
    .replica();
    assert_eq!(on.sweep().await, vec![c.id]);
    let said = install.told.said();
    assert_eq!(
        said.last().map(String::as_str),
        Some("Back: you let me keep coordinating past your limit. I'm picking up what came in while I was paused."),
        "{said:?}"
    );
    let c = install.now(c.id).await;
    assert!(matches!(on.before_round(&c).await.unwrap(), Round::Run(_)));
    assert!(install
        .limit_notices(c.id)
        .await
        .iter()
        .any(|t| t.contains("crew.start refuses them")));
}

#[tokio::test]
async fn a_spent_budget_pauses_and_says_so() {
    let mut install = Install::new(memory(), None);
    install.cfg.enabled = true;
    install.cfg.agent_daily_usd = 0.000_001;
    let (_, limits) = install.replica();
    let c = install.conversation().await;
    install
        .usage
        .record_cost(&workforce_common::persistence::CostRecord {
            agent_id: "desk".into(),
            cost_usd: 1.0,
            ..workforce_common::persistence::CostRecord::default()
        })
        .unwrap();
    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Budget)
    );
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("I've paused: "), "{}", said[0]);
}

#[test]
fn a_cards_key_names_its_conversation() {
    let id = Uuid::new_v4();
    assert_eq!(card_of(&card_key(id, "limit:123")), Some(id));
    assert_eq!(card_of("runaway:boss:x:1"), None);
    assert!(card_key(id, "x").starts_with(&cards_of(id)));
}

#[tokio::test]
async fn the_persons_go_on_in_the_dm_lifts_a_limits_pause_once() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let c = install.conversation().await;
    let key = BossKey::main("desk", &install.person);
    read(&a, 96.0);
    assert_eq!(limits.person_wrote(&key, "Go on.").await.unwrap(), None);

    assert_eq!(limits.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(
        limits
            .person_wrote(&key, "go on with the review")
            .await
            .unwrap(),
        None,
        "only go on itself"
    );
    assert_eq!(
        limits.person_wrote(&key, " Go on! ").await.unwrap(),
        Some(c.id)
    );
    let now = install.now(c.id).await;
    assert!(now.pause.is_none());
    assert!(now.go_on_until.is_some_and(|u| u > Utc::now()));
    assert_eq!(limits.person_wrote(&key, "go on").await.unwrap(), None);
    assert_eq!(
        install
            .told
            .said()
            .iter()
            .filter(|s| s.starts_with("Back"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_budget_past_its_warning_is_told_once_and_the_boss_goes_on() {
    use workforce_core::budget::{BudgetScope, OnExceed, Period, Unit, WARN_AT};
    let mut install = Install::new(memory(), Some((95.0, None)));
    install.budgets = vec![Budget {
        id: Uuid::new_v4(),
        scope: BudgetScope::Agent("desk".into()),
        group: None,
        period: Period::Day,
        unit: Unit::Usd,
        amount: 10.0,
        warn_at: WARN_AT,
        on_exceed: OnExceed::Pause,
        updated_at: Utc::now(),
    }];
    let (_, limits) = install.replica();
    let (_, other) = install.replica();
    let c = install.conversation().await;
    install
        .usage
        .record_cost(&workforce_common::persistence::CostRecord {
            agent_id: "desk".into(),
            cost_usd: 8.5,
            ..workforce_common::persistence::CostRecord::default()
        })
        .unwrap();

    let (one, two) = tokio::join!(limits.before_round(&c), other.before_round(&c));
    assert!(matches!(one.unwrap(), Round::Run(_)));
    assert!(matches!(two.unwrap(), Round::Run(_)));
    let said = install.told.said();
    assert_eq!(said.len(), 1, "told once across replicas: {said:?}");
    assert!(
        said[0].starts_with("I've used 85% of my day budget ($8.50 of $10)."),
        "{}",
        said[0]
    );
    let notices = install.limit_notices(c.id).await;
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].starts_with("You've used 85% of your day budget"),
        "{}",
        notices[0]
    );
    assert!(matches!(
        limits.before_round(&c).await.unwrap(),
        Round::Run(_)
    ));
    assert_eq!(install.told.said().len(), 1);
}

#[tokio::test]
async fn going_on_in_one_conversation_lifts_its_whole_family() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let main = install.conversation().await;
    let channel = install
        .store
        .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-1")
        .await
        .unwrap();
    read(&a, 96.0);
    assert_eq!(limits.before_round(&main).await.unwrap(), Round::Held);
    assert_eq!(limits.before_round(&channel).await.unwrap(), Round::Held);
    assert_eq!(install.told.said().len(), 1, "main speaks for its family");
    assert_eq!(install.told.cards.lock().len(), 1);

    limits.go_on(channel.id).await.unwrap();
    for c in [main.id, channel.id] {
        let c = install.now(c).await;
        assert!(c.pause.is_none(), "{:?}", c.pause);
        assert!(c.go_on_until.is_some_and(|u| u > Utc::now()));
    }
    assert_eq!(install.told.said().len(), 2, "{:?}", install.told.said());
}

#[tokio::test]
async fn a_channel_running_alone_past_the_limit_holds_its_family_and_main_says_so_once() {
    let install = Install::new(memory(), Some((95.0, Some(false))));
    let (a, limits) = install.replica();
    let main = install.conversation().await;
    let child = |row: &'static str| {
        let (store, main) = (Arc::clone(&install.store), main.clone());
        async move {
            store
                .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), row)
                .await
                .unwrap()
        }
    };
    let (billing, invoices) = (child("row-1").await, child("row-2").await);
    read(&a, 96.0);

    assert_eq!(limits.before_round(&billing).await.unwrap(), Round::Held);
    assert_eq!(limits.before_round(&invoices).await.unwrap(), Round::Held);
    for c in [main.id, billing.id, invoices.id] {
        assert_eq!(
            install.now(c).await.pause.map(|p| p.why),
            Some(PauseWhy::Limit),
            "the family is held"
        );
    }
    assert_eq!(install.told.said().len(), 1, "{:?}", install.told.said());
    assert_eq!(install.told.cards.lock().len(), 1, "one card, main's");
}

/// DW-979: a runaway the governor no longer stops (its hold lapsed, or the
/// replica that held it is gone) lifts on the sweep, main and its channels
/// together, said once by main; lifted together they don't trip it again.
#[tokio::test]
async fn a_runaway_no_longer_stopped_lifts_on_the_sweep_children_included() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (_, held) = install.replica();
    let (_, limits) = install.replica_holding(chrono::Duration::zero());
    let main = install.conversation().await;
    let mut family = vec![main.clone()];
    for row in ["row-1", "row-2"] {
        family.push(
            install
                .store
                .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), row)
                .await
                .unwrap(),
        );
    }
    for c in &family {
        install
            .store
            .pause(c.id, PauseWhy::Runaway, None)
            .await
            .unwrap();
    }

    assert!(
        held.sweep().await.is_empty(),
        "within the hour another replica may still hold the stop: it stays"
    );
    let mut lifted = limits.sweep().await;
    lifted.sort();
    let mut ids: Vec<Uuid> = family.iter().map(|c| c.id).collect();
    ids.sort();
    assert_eq!(lifted, ids, "every one of the family, to be woken");
    assert_eq!(
        install.told.said(),
        ["Back: my turns are back to their usual rate. I'm picking up what came in while I was paused."],
        "main speaks for its family, never as the person's go on"
    );
    for c in &family {
        let c = install.now(c.id).await;
        assert!(c.pause.is_none(), "{:?}", c.pause);
        assert!(
            matches!(limits.before_round(&c).await.unwrap(), Round::Run(_)),
            "lifting them together trips nothing"
        );
    }
}

/// DW-979: the person's Resume reads a spent plan's pause again now: back
/// when a route serves, else told why it stays.
#[tokio::test]
async fn rechecking_a_spent_plan_lifts_it_or_says_why_it_stays() {
    let install = Install::new(memory(), Some((95.0, None)));
    let (replica, limits) = install.replica();
    let c = install.conversation().await;
    let reset = Utc::now() + chrono::Duration::days(2);
    install
        .store
        .pause(c.id, PauseWhy::Plan, Some(reset))
        .await
        .unwrap();
    *replica.spent.lock() = Some(reset);
    let said = limits.recheck(&install.now(c.id).await).await.unwrap();
    assert!(
        said.as_deref()
            .is_some_and(|s| s.starts_with("I'm paused: every login I can run on is at its limit")),
        "{said:?}"
    );
    assert!(install.now(c.id).await.pause.is_some());

    *replica.spent.lock() = None;
    assert_eq!(
        limits.recheck(&install.now(c.id).await).await.unwrap(),
        None
    );
    assert!(install.now(c.id).await.pause.is_none());
}

/// DW-979, 2+ replicas: a runaway tripped on one replica isn't lifted by
/// another's sweep while the first may still hold its stop, even with the
/// rate back down, so it never flaps between paused and back.
#[tokio::test]
async fn a_runaway_one_replica_holds_is_not_lifted_by_anothers_sweep_within_its_hold() {
    let mut install = Install::new(memory(), Some((95.0, None)));
    install.cfg.plan.runaway_turns_per_hour = 2;
    let (a, tripping) = install.replica();
    let (_, other) = install.replica();
    let c = install.conversation().await;
    read(&a, 50.0);
    let work = Work::coordination("desk", &install.person, "Desk");
    for _ in 0..10 {
        install
            .usage
            .record_work_use(&WorkUseRow::turn(
                &work,
                Some(install.person.as_str()),
                Some("claude"),
                Utc::now() - chrono::Duration::minutes(59),
            ))
            .unwrap();
    }
    assert_eq!(tripping.before_round(&c).await.unwrap(), Round::Held);
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Runaway)
    );
    assert!(other.sweep().await.is_empty(), "it stays within the hold");
    assert_eq!(
        install.now(c.id).await.pause.map(|p| p.why),
        Some(PauseWhy::Runaway)
    );
}
