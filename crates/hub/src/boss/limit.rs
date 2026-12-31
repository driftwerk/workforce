//! The plan limit and the budget as a boss conversation meets them (DW-868
//! §10): never silent.
//!
//! A boss's turns coordinate what already runs, so they run in the
//! [`WorkClass::Coordination`](workforce_common::work_use::WorkClass) class:
//! past the person's plan limit they go on while "Keep coordinating past my
//! background limit" is on, and new sessions are refused. Off, the
//! conversation pauses there. A spent plan, a spent budget and a runaway
//! pause it whatever the setting. Each crossing, pause and return is said to
//! the person by the hub at once, with no model call, and recorded as a
//! `limit` notice for the boss. What is said once across every replica is
//! decided by the store: a notice recorded new, a pause made, a pause lifted.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::work_use::{self, Allowed, Work};
use workforce_core::budget::Standing;

use super::store::{
    BossStore, Conversation, ItemKind, ItemState, NewNotice, NoticeKind, Pause, PauseWhy, Pausing,
};
use super::BossKey;
use crate::cost_governor::{Admission, CostGovernor, OnPlan};
use crate::desk_crew::at_time;
use crate::hub_core::logins::resolve::{FreesUp, Login};
use crate::hub_core::plan_guard::{plan_words, points, Held};

pub mod desk;
#[cfg(test)]
pub(crate) mod tests;

/// The one answer a go-on card offers.
pub const GO_ON: &str = "Go on";

/// Where these notices come from ([`NewNotice::source`]).
const SOURCE: &str = "hub";

/// How near two resets of one window must be to be the same one: as the
/// plan guard tells a window that reset. A plan that says only how long is
/// left dates its reset anew with each reading.
const SAME_RESET: chrono::Duration = chrono::Duration::seconds(120);

/// How the key of a crossing ends whose window's reset the plan didn't say.
const UNSAID: &str = ":unsaid";

/// How a go-on card's key begins, before its conversation.
const CARD_PREFIX: &str = "boss-limit:";

/// Where a conversation's boss stands, as the hub reads it before a round.
#[derive(Debug, Clone)]
pub struct Reading {
    /// What its turns run within: its coordination, with the person's "go
    /// on" in [`Allowed::past_limit_until`](workforce_common::work_use::Allowed).
    pub work: Work,
    /// The cost governor's word on its next turn.
    pub admitted: Admission,
    /// Its plan past the person's limit, whatever the setting.
    pub held: Option<Held>,
    /// Every route it could run on is spent until then.
    pub spent: Option<FreesUp>,
    /// The sessions it runs that are starting or working.
    pub running: usize,
    /// The person's budget of it past its warning, the tightest.
    pub budget: Option<Standing>,
}

/// Where `c`'s boss, called `name`, stands on `governor` for its next turn
/// on `login` (`None`: not on a plan), every route spent as `spent` says,
/// with `running` sessions starting or working.
pub fn reading_of(
    governor: &CostGovernor,
    c: &Conversation,
    name: &str,
    login: Option<&Login>,
    spent: Option<FreesUp>,
    running: usize,
) -> Reading {
    let (agent, person) = (c.key.agent.as_str(), c.key.person.as_str());
    let work = Work::coordination(agent, person, name).allowing(Allowed {
        past_limit_until: c.go_on_until,
        ..Allowed::default()
    });
    let admitted = work_use::sync_within_opt(Some(work.clone()), || {
        governor.preflight_on(agent, Some(person), OnPlan { login })
    });
    Reading {
        work,
        admitted,
        held: login.and_then(|l| governor.plan_holds(l, Utc::now())),
        spent,
        running,
        budget: governor.budget_warning(agent),
    }
}

/// The hub's side of a conversation's limits: who its boss is now, where it
/// stands, and how the person is told.
#[async_trait]
pub trait Hub: Send + Sync {
    /// The conversations whose boss runs as one now.
    async fn conversations(&self) -> Vec<Conversation>;
    /// Where `c`'s boss stands now; `None` once it is gone.
    async fn reading(&self, c: &Conversation) -> Option<Reading>;
    /// Tells `c`'s person `text`, the boss stopping or back, as their
    /// update settings let it: `event` is what it tells of.
    async fn say(&self, c: &Conversation, text: String, event: String);
    /// Asks `c`'s person, once per `key`, whether it goes on.
    async fn ask_go_on(&self, c: &Conversation, key: String, text: String);
    /// Closes `c`'s go-on cards, `why` what they asked about is over.
    async fn close_go_on(&self, c: &Conversation, why: &str);
    /// Lets `work` go on after a runaway stop, on every replica.
    fn release(&self, c: &Conversation, work: &Work);
    fn timezone(&self) -> Tz;
}

/// What the conversation does with its next round.
#[derive(Debug, Clone, PartialEq)]
pub enum Round {
    /// Runs it, within this work.
    Run(Work),
    /// Doesn't: it is paused, and that was said.
    Held,
}

/// A pause a reading calls for.
#[derive(Debug, Clone, PartialEq)]
struct Hold {
    why: PauseWhy,
    until: Option<DateTime<Utc>>,
    /// The person may lift it with a go-on card.
    card: bool,
}

/// The end of a spent plan, where one was said: a pause has no other, and
/// lifts by itself either way.
fn said_end(spent: FreesUp) -> Option<DateTime<Utc>> {
    spent.told.then_some(spent.until)
}

/// The pause `r` calls for, if any: a spent plan first, then a runaway, a
/// spent budget, and the person's limit where the setting holds it there.
fn hold(r: &Reading) -> Option<Hold> {
    let pause = |why, until, card| Some(Hold { why, until, card });
    if let Some(spent) = r.spent {
        return pause(PauseWhy::Plan, said_end(spent), false);
    }
    match &r.admitted {
        Admission::Proceed | Admission::Warn(_) => None,
        Admission::Stopped { .. } => pause(PauseWhy::Runaway, None, true),
        Admission::Deny(_) | Admission::Held(_) => pause(PauseWhy::Budget, None, false),
        Admission::Waits(_) => pause(PauseWhy::Limit, r.held.as_ref().map(|h| h.until), true),
    }
}

/// Whether `pause`, a limit's, is over by `r`: a spent plan once
/// any route can serve again (a reset, another login with room, a sign-in
/// or a switch of provider), whatever reset it waited on; the person's
/// limit once the governor lets the turn run; a budget once it is no longer
/// spent; a runaway once `hold` has passed since it paused, so no replica
/// still holds the governor's stop in memory, and the governor no longer
/// stops it (the rate it reads from the shared store is back down).
fn lifts(pause: &Pause, r: &Reading, hold: chrono::Duration, now: DateTime<Utc>) -> bool {
    match pause.why {
        PauseWhy::Plan => r.spent.is_none(),
        PauseWhy::Limit => !matches!(r.admitted, Admission::Waits(_)),
        PauseWhy::Budget => !matches!(r.admitted, Admission::Deny(_) | Admission::Held(_)),
        PauseWhy::Runaway => {
            now - pause.at >= hold && !matches!(r.admitted, Admission::Stopped { .. })
        }
        _ => false,
    }
}

/// The limits' pauses: those [`Limits::sweep`] lifts once they are over,
/// and the person's word lifts sooner.
pub const PAUSES: [PauseWhy; 4] = [
    PauseWhy::Plan,
    PauseWhy::Limit,
    PauseWhy::Budget,
    PauseWhy::Runaway,
];

/// "Your weekly Claude plan is at 96%".
fn plan_now(held: &Held) -> String {
    let says = held.standing.says();
    let mut chars = says.chars();
    chars
        .next()
        .map_or(says.clone(), |c| c.to_uppercase().chain(chars).collect())
}

/// "3 sessions", "1 watch".
fn count(n: usize, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// What the boss's own work list has next: the first open goal or task.
fn next_up(items: &[super::store::WorkItem]) -> Option<&str> {
    items
        .iter()
        .find(|i| matches!(i.kind, ItemKind::Goal | ItemKind::Task) && i.state == ItemState::Open)
        .map(|i| i.title.as_str())
}

/// What the person is told as the plan crosses their limit and the boss
/// keeps coordinating: its watches counted when they could be read.
fn crossed_words(
    held: &Held,
    running: usize,
    watches: Option<usize>,
    next: Option<&str>,
    now: DateTime<Utc>,
    tz: Tz,
) -> String {
    let next = next.map_or_else(String::new, |n| format!(" Next up: {n}."));
    let sessions = count(running, "session", "sessions");
    let running = match watches {
        Some(watches) => format!("{sessions}, {}", count(watches, "watch", "watches")),
        None => sessions,
    };
    format!(
        "{} (your limit is {}). I'm still coordinating what's running ({running}) but won't start new work.{next} Raise the limit or say \"go on\" to continue; the plan resets {}.",
        plan_now(held),
        points(held.threshold),
        at_time(held.until, now, tz)
    )
}

/// What the person is told as `hold` pauses the conversation.
fn paused_words(hold: &Hold, r: &Reading, watches: usize, now: DateTime<Utc>, tz: Tz) -> String {
    let unsteered = format!(
        "{} keep running with nobody steering them, and {} keep recording what happens; nothing is lost.",
        count(r.running, "session", "sessions"),
        count(watches, "watch", "watches")
    );
    let why = match &r.admitted {
        Admission::Stopped { why, .. }
        | Admission::Deny(why)
        | Admission::Held(why)
        | Admission::Waits(why) => why.as_str(),
        Admission::Proceed | Admission::Warn(_) => "",
    };
    match (hold.why, &r.held) {
        (PauseWhy::Plan, held) => format!(
            "I've hit {} limit, and no other login of yours could take my turns. {} I'm back by myself as soon as any login or provider can serve me (another account with room, a new sign-in, or a switch of provider). {unsteered} I'll act on it when I'm back.",
            held.as_ref().map_or_else(
                || "your plan's".to_string(),
                |h| format!("your {} plan's", plan_words(h.standing.plan))
            ),
            hold.until.map_or_else(
                || "Paused for now:".to_string(),
                |u| format!("Paused until {}, or sooner:", at_time(u, now, tz))
            )
        ),
        (PauseWhy::Runaway, _) => format!(
            "I've stopped myself: {why} {unsteered} Say \"go on\" when you want me back."
        ),
        (PauseWhy::Budget, _) => format!(
            "I've paused: {why} {unsteered} I'll pick up once the budget allows my turns again."
        ),
        (_, Some(held)) => format!(
            "{} (your limit), so I've paused, as you asked. {unsteered} I'll pick up when usage is under your limit or at the reset, {}, or say \"go on\".",
            plan_now(held),
            at_time(held.until, now, tz)
        ),
        (_, None) => format!("I've paused, as you asked: {why} {unsteered}"),
    }
}

/// What lifted a pause: the person's go on, or its being over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftedBy {
    GoOn,
    Over,
}

/// What the person is told as `pause` lifts, `by` the person's go on or
/// its being over, by where the boss stands now.
fn back_words(
    pause: &Pause,
    by: LiftedBy,
    r: Option<&Reading>,
    now: DateTime<Utc>,
    tz: Tz,
) -> String {
    let why = match pause.why {
        PauseWhy::Plan => "a login can take my turns again".to_string(),
        PauseWhy::Budget => "the budget allows my turns again".to_string(),
        PauseWhy::Runaway if by == LiftedBy::GoOn => "going on, as you said".to_string(),
        PauseWhy::Runaway => "my turns are back to their usual rate".to_string(),
        _ => match r.map(|r| (r.work.allowed.past_limit_until, r.held.is_some())) {
            Some((Some(until), _)) if until > now => format!(
                "going on past your limit until {}, as you said",
                at_time(until, now, tz)
            ),
            Some((_, true)) => "you let me keep coordinating past your limit".to_string(),
            _ => "your plan is under your limit again".to_string(),
        },
    };
    format!("Back: {why}. I'm picking up what came in while I was paused.")
}

/// What the person writing to a boss paused on a spent plan is told: why,
/// until when, and what brings it back sooner.
fn spent_words(until: Option<DateTime<Utc>>, now: DateTime<Utc>, tz: Tz) -> String {
    let until = until.map_or_else(String::new, |u| format!(" until {}", at_time(u, now, tz)));
    format!(
        "I'm paused: every login I can run on is at its limit{until}, so I can't take this yet. Switch me to another provider, or sign in another account with room, and I'll carry on by myself."
    )
}

/// What still holds a conversation `pause`d, which "go on" doesn't lift.
fn still_words(pause: &Pause, now: DateTime<Utc>, tz: Tz) -> String {
    let until = pause
        .until
        .map_or_else(String::new, |u| format!(" until {}", at_time(u, now, tz)));
    match pause.why {
        PauseWhy::Plan => format!("your plan is spent{until}"),
        PauseWhy::Budget => format!("the budget is spent{until}"),
        PauseWhy::Stop | PauseWhy::GlobalStop => "you stopped it; Resume lifts it".into(),
        _ => format!("it can't run just now{until}"),
    }
}

/// Why a new session isn't started past the person's limit.
fn refusal_words(held: &Held, now: DateTime<Utc>, tz: Tz) -> String {
    format!(
        "Not started: {}, past the person's {} limit for starting new work. Ask them to say go on, or wait until {}.",
        held.standing.says(),
        points(held.threshold),
        at_time(held.until, now, tz)
    )
}

/// How the key of every crossing of `held`'s plan and window begins.
fn crossings_of(held: &Held) -> String {
    format!(
        "limit:{}:{}:",
        held.standing.plan.as_str(),
        held.standing.window_minutes
    )
}

/// Whether the crossing keyed `told`, one of [`crossings_of`] `held`, is of
/// the limit period `held` is in at `now`. Two resets the plan said are
/// compared. With one not said, all that is known is when a period live as
/// it was read must be over by, so the one told lasts until then: a period
/// begun anew before it is told once that has passed.
fn same_period(told: &str, held: &Held, now: DateTime<Utc>) -> bool {
    let Some(key) = told.strip_prefix(&crossings_of(held)) else {
        return false;
    };
    let (until, said) = match key.strip_suffix(UNSAID) {
        Some(until) => (until, false),
        None => (key, true),
    };
    let until = until.parse().ok();
    let Some(until) = until.and_then(|at| DateTime::from_timestamp(at, 0)) else {
        return false;
    };
    match held.standing.resets_at {
        Some(reset) if said => (reset - until).abs() < SAME_RESET,
        Some(reset) => reset < until + SAME_RESET,
        None => until > now,
    }
}

/// The `limit` notice of the plan crossing the person's limit: one per
/// limit period that crosses it ([`same_period`]).
fn crossing(conversation: Uuid, held: &Held, now: DateTime<Utc>, tz: Tz) -> NewNotice {
    notice(
        conversation,
        format!(
            "{}{}{}",
            crossings_of(held),
            held.until.timestamp(),
            held.standing.resets_at.map_or(UNSAID, |_| "")
        ),
        format!(
            "{}, past the person's {} limit. Keep coordinating what runs: answer, watch, merge, close. Don't start new sessions: crew.start refuses them until {}, unless the person says go on. They've been told.",
            plan_now(held),
            points(held.threshold),
            at_time(held.until, now, tz)
        ),
        now,
    )
}

/// What the person is told as their budget of the boss passes its
/// warning, or its end where it only warns.
fn budget_words(budget: &Standing, now: DateTime<Utc>, tz: Tz) -> String {
    format!(
        "I've used {} of my {} budget ({}). I'm still coordinating; if it runs out I pause until it resets, {}, or you raise it.",
        budget.percent(),
        budget.period.words(),
        budget.amounts(),
        at_time(budget.to, now, tz)
    )
}

/// The `limit` notice of the boss's budget passing its warning: one per
/// budget, period and status.
fn budget_crossing(conversation: Uuid, budget: &Standing, now: DateTime<Utc>, tz: Tz) -> NewNotice {
    notice(
        conversation,
        format!(
            "limit-budget:{}:{}:{:?}",
            budget.budget,
            budget.from.timestamp(),
            budget.status
        ),
        format!(
            "You've used {} of your {} budget ({}); it resets {}. Spend turns on what matters; when it runs out you pause. The person has been told.",
            budget.percent(),
            budget.period.words(),
            budget.amounts(),
            at_time(budget.to, now, tz)
        ),
        now,
    )
}

/// The `limit` notice of `pause` lifting.
fn back(conversation: Uuid, pause: &Pause, now: DateTime<Utc>, tz: Tz) -> NewNotice {
    notice(
        conversation,
        format!("limit-back:{}", pause.at.timestamp_micros()),
        format!(
            "You're running again after a pause ({}) from {}. Sessions ran with nobody steering them meanwhile: look at them with crew.sessions before you act.",
            pause.why.as_str(),
            at_time(pause.at, now, tz)
        ),
        now,
    )
}

fn notice(conversation: Uuid, dedupe: String, text: String, at: DateTime<Utc>) -> NewNotice {
    NewNotice {
        conversation,
        kind: NoticeKind::Limit,
        source: SOURCE.into(),
        about: None,
        dedupe,
        text,
        at,
        digest: None,
    }
}

/// The key of `conversation`'s go-on card about `what`.
fn card_key(conversation: Uuid, what: &str) -> String {
    format!("{CARD_PREFIX}{conversation}:{what}")
}

/// The prefix every go-on card of `conversation` is keyed under.
fn cards_of(conversation: Uuid) -> String {
    format!("{CARD_PREFIX}{conversation}:")
}

/// The conversation a go-on card keyed `key` is about.
pub fn card_of(key: &str) -> Option<Uuid> {
    key.strip_prefix(CARD_PREFIX)?
        .split_once(':')?
        .0
        .parse()
        .ok()
}

/// Whether `answer`, one of `options`, is "go on" to the card keyed `key`:
/// its conversation, when it is.
pub fn go_on_of(key: &str, options: &[String], answer: &str) -> Option<Uuid> {
    let answer = answer.trim();
    options
        .iter()
        .any(|o| o.trim().eq_ignore_ascii_case(answer) && answer.eq_ignore_ascii_case(GO_ON))
        .then(|| card_of(key))
        .flatten()
}

/// Whether the person's `words` to their boss are "go on".
pub fn says_go_on(words: &str) -> bool {
    words
        .trim()
        .trim_end_matches(['.', '!'])
        .eq_ignore_ascii_case(GO_ON)
}

/// A hub's boss conversations' limits.
pub struct Limits {
    store: Arc<dyn BossStore>,
    hub: Arc<dyn Hub>,
    /// How long after it paused a runaway may lift by itself: no replica
    /// holds the governor's stop longer.
    runaway_hold: chrono::Duration,
}

impl Limits {
    /// Tells `c`'s person `text`, as [`Hub::say`]; main speaks for its
    /// family, as their turns are weighed together.
    async fn say(&self, c: &Conversation, text: String, event: String) {
        if c.child.is_none() {
            self.hub.say(c, text, event).await;
        }
    }

    /// Asks `c`'s person whether it goes on, as [`Hub::ask_go_on`]; main's
    /// answer is its family's.
    async fn ask_go_on(&self, c: &Conversation, key: String, text: String) {
        if c.child.is_none() {
            self.hub.ask_go_on(c, key, text).await;
        }
    }

    pub fn new(store: Arc<dyn BossStore>, hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            runaway_hold: crate::hub_core::plan_guard::RUNAWAY_HOLD,
        })
    }

    /// [`Self::new`], a runaway's pause outliving any replica's stop after
    /// `hold`.
    #[cfg(test)]
    pub(crate) fn holding_runaways(
        store: Arc<dyn BossStore>,
        hub: Arc<dyn Hub>,
        hold: chrono::Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            runaway_hold: hold,
        })
    }

    /// Before each round of `c`, unpaused: its turn runs within the work
    /// this returns, else it is paused now and that was said. A crossing of
    /// the person's limit is told to them and to the boss once.
    pub async fn before_round(&self, c: &Conversation) -> Result<Round> {
        match self.hub.reading(c).await {
            Some(r) => self.weigh(c, r).await,
            None => Ok(Round::Held),
        }
    }

    /// Weighs `c`'s round as its family's: what holds a child back holds
    /// its main too, and each crossing is kept and told once, in main.
    async fn weigh(&self, c: &Conversation, r: Reading) -> Result<Round> {
        let (now, tz) = (Utc::now(), self.hub.timezone());
        let main = self.main_of(c).await?;
        if let Some(h) = hold(&r) {
            let own = self.store.pause(c.id, h.why, h.until).await?;
            let family = match c.child {
                None => own,
                Some(_) => self.store.pause(main.id, h.why, h.until).await?,
            };
            if family == Pausing::Paused {
                let watches = self.store.watches(main.id).await?.len();
                let text = paused_words(&h, &r, watches, now, tz);
                let what = format!("{}:{}", h.why.as_str(), now.timestamp_micros());
                if h.card {
                    self.ask_go_on(&main, card_key(main.id, &what), text.clone())
                        .await;
                }
                self.say(&main, text, format!("paused:{what}")).await;
            }
            return Ok(Round::Held);
        }
        if let Some(held) = r.held.as_ref().filter(|_| !r.work.allowed.past_limit(now)) {
            let crossed = crossing(main.id, held, now, tz);
            let told = |key: &str| same_period(key, held, now);
            let recorded = self
                .store
                .record_unless(&crossed, &crossings_of(held), &told)
                .await?;
            if recorded.is_some() {
                let unread = |e: &eyre::Report| {
                    tracing::warn!(conversation = %main.id, error = %format!("{e:#}"), "what the limit holds back couldn't be read: the person is told of it without");
                };
                let watches = self
                    .store
                    .watches(main.id)
                    .await
                    .inspect_err(unread)
                    .ok()
                    .map(|w| w.len());
                let items = super::work::held(self.store.as_ref(), &main)
                    .await
                    .inspect_err(unread)
                    .unwrap_or_default();
                let text = crossed_words(held, r.running, watches, next_up(&items), now, tz);
                let what = held.until.timestamp().to_string();
                self.ask_go_on(&main, card_key(main.id, &what), text.clone())
                    .await;
                self.say(&main, text, crossed.dedupe.clone()).await;
                self.watch_told(main.id, &crossed).await;
            }
        }
        if let Some(budget) = &r.budget {
            let crossed = budget_crossing(main.id, budget, now, tz);
            if self.store.record(&crossed).await?.is_some() {
                self.say(&main, budget_words(budget, now, tz), crossed.dedupe.clone())
                    .await;
                self.watch_told(main.id, &crossed).await;
            }
        }
        Ok(Round::Run(r.work))
    }

    /// Keeps `told`, of the person's limit and recorded for their family,
    /// for `main`'s Watch too, which drives the sessions the limit holds
    /// back (DW-1302 §3.2): once, however often told. After the person is
    /// told, as what Watch misses of it is said rather than kept from them.
    async fn watch_told(&self, main: Uuid, told: &NewNotice) {
        let store = self.store.as_ref();
        let kept = async {
            if let Some(watch) = super::channels::watching(store, main).await? {
                store
                    .record(&NewNotice {
                        conversation: watch.id,
                        ..told.clone()
                    })
                    .await?;
            }
            eyre::Ok(())
        };
        if let Err(e) = kept.await {
            tracing::warn!(conversation = %main, dedupe = %told.dedupe, error = %format!("{e:#}"), "Watch wasn't told of the person's limit, which they were told");
        }
    }

    /// `c`'s main: itself, or the one it runs beside.
    async fn main_of(&self, c: &Conversation) -> Result<Conversation> {
        match c.child {
            None => Ok(c.clone()),
            Some(_) => self
                .store
                .conversation(c.root())
                .await?
                .ok_or_else(|| eyre!("the main conversation {} is gone", c.root())),
        }
    }

    /// Why `c`'s boss may not start a new session now: its plan is past the
    /// person's limit and they didn't say go on.
    pub async fn start_refused(&self, c: &Conversation) -> Option<String> {
        let r = self.hub.reading(c).await?;
        let now = Utc::now();
        r.held
            .filter(|_| !r.work.allowed.past_limit(now))
            .map(|held| refusal_words(&held, now, self.hub.timezone()))
    }

    /// Lifts `c`'s pause when it is for one of `whys`, as over: the person
    /// and the boss are told it is back, by whichever replica lifted it.
    /// Whether it did.
    pub async fn lift(&self, c: &Conversation, whys: &[PauseWhy]) -> Result<bool> {
        self.lift_by(c, whys, LiftedBy::Over).await
    }

    /// Lifts `c`'s pause when it is for one of `whys`, `by` the person's go
    /// on or its being over, as [`Self::lift`].
    async fn lift_by(&self, c: &Conversation, whys: &[PauseWhy], by: LiftedBy) -> Result<bool> {
        let Some(pause) = self.store.resume(c.id, whys).await? else {
            return Ok(false);
        };
        let (now, tz) = (Utc::now(), self.hub.timezone());
        self.hub.close_go_on(c, "It's back.").await;
        let backed = back(c.id, &pause, now, tz);
        self.store.record(&backed).await?;
        let r = self.hub.reading(c).await;
        self.say(
            c,
            back_words(&pause, by, r.as_ref(), now, tz),
            backed.dedupe,
        )
        .await;
        Ok(true)
    }

    /// The person said go on to conversation `id`: it starts new sessions
    /// past their limit until the window holding it lapses, and a pause for
    /// their limit or a runaway lifts, on the rest of its family too, as
    /// their turns are counted together. What they are told.
    pub async fn go_on(&self, id: Uuid) -> Result<String> {
        let c = self
            .store
            .conversation(id)
            .await?
            .ok_or_else(|| eyre!("no boss conversation {id}"))?;
        let r = self
            .hub
            .reading(&c)
            .await
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        let (now, tz) = (Utc::now(), self.hub.timezone());
        let until = r.held.as_ref().map(|h| h.until);
        let told = match until {
            Some(until) => {
                self.store.go_on(id, Some(until)).await?;
                let said = notice(
                    id,
                    format!("limit-go-on:{}", until.timestamp()),
                    format!(
                        "The person said go on: start new sessions past their plan limit until {}.",
                        at_time(until, now, tz)
                    ),
                    now,
                );
                self.store.record(&said).await?;
                Some(said)
            }
            None => None,
        };
        if c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Runaway) {
            self.hub.release(&c, &r.work);
        }
        let c = self.store.conversation(id).await?.unwrap_or(c);
        let going = [PauseWhy::Limit, PauseWhy::Runaway];
        let lifted = self.lift_by(&c, &going, LiftedBy::GoOn).await?;
        for other in self.family_of(&c).await? {
            if let Some(until) = until {
                self.store.go_on(other.id, Some(until)).await?;
            }
            if other
                .pause
                .as_ref()
                .is_some_and(|p| p.why == PauseWhy::Runaway)
            {
                self.hub.release(&other, &r.work);
            }
            self.lift_by(&other, &going, LiftedBy::GoOn).await?;
        }
        if let Some(said) = &told {
            self.watch_told(c.root(), said).await;
        }
        let going = until.map(|u| {
            format!(
                "New work starts past your limit until {}.",
                at_time(u, now, tz)
            )
        });
        let still = c
            .pause
            .as_ref()
            .filter(|_| !lifted)
            .map(|p| format!("It stays paused: {}.", still_words(p, now, tz)));
        Ok(match (going, still) {
            (Some(going), Some(still)) => format!("{still} {going}"),
            (Some(going), None) => format!("Going on. {going}"),
            (None, Some(still)) => still,
            (None, None) if lifted => "Going on.".into(),
            (None, None) => "Nothing holds it now.".into(),
        })
    }

    /// The rest of `c`'s family: its main and the children beside it.
    pub(crate) async fn family_of(&self, c: &Conversation) -> Result<Vec<Conversation>> {
        let root = c.root();
        let main = match root == c.id {
            true => None,
            false => self.store.conversation(root).await?,
        };
        let children = self.store.children(root, false).await?;
        Ok(main
            .into_iter()
            .chain(children)
            .filter(|o| o.id != c.id)
            .collect())
    }

    /// The person wrote `words` to the boss of the conversation keyed
    /// `key`: "go on" while their limit or a runaway pauses it lets it go
    /// on, as its card would; while a spent plan pauses it, it is back at
    /// once if any route can serve it now, else they are told why it stays
    /// paused and what brings it back, with no turn run. The conversation,
    /// when it goes on.
    pub async fn person_wrote(&self, key: &BossKey, words: &str) -> Result<Option<Uuid>> {
        let Some(c) = self.store.find(key).await? else {
            return Ok(None);
        };
        match c.pause.as_ref().map(|p| p.why) {
            Some(PauseWhy::Plan) => self.recheck_spent(&c).await,
            Some(PauseWhy::Limit | PauseWhy::Runaway) if says_go_on(words) => {
                self.go_on(c.id).await?;
                Ok(Some(c.id))
            }
            _ => Ok(None),
        }
    }

    /// `c`, paused on a spent plan, weighed again now: back when any route
    /// can serve it, else its person is told why it stays paused.
    async fn recheck_spent(&self, c: &Conversation) -> Result<Option<Uuid>> {
        let Some(said) = self.recheck(c).await? else {
            return Ok(Some(c.id));
        };
        let now = Utc::now();
        self.say(c, said, format!("still-paused:{}", now.timestamp_micros()))
            .await;
        Ok(None)
    }

    /// `c`'s limit's pause read again now: lifted, or found lifted, when it
    /// is over ([`lifts`]); else what still holds it, in words.
    pub async fn recheck(&self, c: &Conversation) -> Result<Option<String>> {
        let Some(pause) = &c.pause else {
            return Ok(None);
        };
        let r = self.hub.reading(c).await;
        if r.as_ref()
            .is_some_and(|r| lifts(pause, r, self.runaway_hold, Utc::now()))
        {
            self.lift(c, &[pause.why]).await?;
            return Ok(None);
        }
        let (now, tz) = (Utc::now(), self.hub.timezone());
        Ok(Some(match pause.why {
            PauseWhy::Plan => {
                let until = r.and_then(|r| r.spent).map_or(pause.until, said_end);
                spent_words(until, now, tz)
            }
            _ => format!("It stays paused: {}.", still_words(pause, now, tz)),
        }))
    }

    /// Weighs every conversation not paused, so a crossing is told even
    /// while it is idle and the go-on cards of a plan back under the limit
    /// close, and lifts each limit's pause that is over; the conversations
    /// lifted, to be woken.
    pub async fn sweep(&self) -> Vec<Uuid> {
        let mut lifted = Vec::new();
        for c in self.hub.conversations().await {
            let Some(r) = self.hub.reading(&c).await else {
                continue;
            };
            let swept = match &c.pause {
                None => {
                    let under = r.held.is_none();
                    match self.weigh(&c, r).await {
                        Ok(Round::Run(_)) if under => {
                            self.hub
                                .close_go_on(&c, "The plan is under the limit again.")
                                .await;
                            Ok(())
                        }
                        weighed => weighed.map(|_| ()),
                    }
                }
                Some(p) if lifts(p, &r, self.runaway_hold, Utc::now()) => {
                    self.lift(&c, &[p.why]).await.map(|up| {
                        if up {
                            lifted.push(c.id);
                        }
                    })
                }
                Some(_) => Ok(()),
            };
            if let Err(e) = swept {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss conversation's limits couldn't be weighed");
            }
        }
        lifted
    }
}
