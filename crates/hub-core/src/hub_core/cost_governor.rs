//! Mandatory LLM spend enforcement (`[budget]`).
//!
//! One admission check runs before every LLM turn — `process_message` and
//! `run_isolated` both funnel through [`CostGovernor::admit_turn`] — so chat,
//! scheduler jobs, heartbeats, monitors, workflows and curation are all
//! covered at a single choke point. Base ceilings live only in config files
//! (`[budget]` is outside `OVERLAYABLE_PREFIXES`, so no runtime writer can
//! touch it); TOML per-agent entries can only tighten the hub-wide values.
//! SysAdmin-granted runtime overrides ([`crate::budget_overrides`]) REPLACE
//! a scope's ceiling — in either direction — and are consulted live.
//! Budgets count money: only metered spend. A subscription call's estimated
//! value stays in the ledger but never consumes a budget, `[budget]`'s or a
//! dollar budget the person set on Desk (a token budget counts every
//! token). On a subscription the plan guard is the budget instead
//! ([`crate::hub_core::plan_guard`]): background work waits while its plan
//! is nearly full, and a runaway is stopped.
//!
//! The governor fails OPEN on telemetry-store errors: a broken store must
//! never take down chat, and the failure is logged.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use std::sync::Arc;
use tracing::warn;
use workforce_common::persistence::MeteredSpend;
use workforce_common::settings::BudgetConfig;
use workforce_common::telemetry::TelemetryStore;
use workforce_core::budget::{self, Budget, Period, Standing, Unit};

use crate::hub_core::budget_overrides::{BudgetOverride, BudgetOverrideStore, OverrideScope};
use crate::hub_core::logins::resolve::Login;
use crate::hub_core::plan_guard::{plan_of, Held, PlanGuard};

const SPEND_CACHE_TTL: Duration = Duration::from_secs(30);

/// Limits on agents that another part of the hub sets: the person's budgets
/// on Desk. Installed by `[desk]` alone, so a hub without Desk admits turns
/// exactly as its `[budget]` says.
pub trait Ceilings: Send + Sync {
    /// The budgets that apply to `agent_id`.
    fn budgets(&self, agent_id: &str) -> Vec<Budget>;
    /// Why the agent's turns are held now, while they are.
    fn held(&self, agent_id: &str) -> Option<String>;
    /// Where it stands against its budgets: whether its next turn runs.
    /// `preflight`: asked before a scheduled run, which says no warning.
    fn stand(&self, agent_id: &str, standings: Vec<Standing>, preflight: bool) -> Verdict;
    /// The person's own threshold for background work on their plans, in
    /// place of `[budget.plan] pause_at_percent`, when they set one.
    fn plan_pause_at(&self) -> Option<f64> {
        None
    }
    /// The person's own "Keep coordinating past my background limit", in
    /// place of `[budget.plan] coordinate_past`, when they set it.
    fn plan_coordinate_past(&self) -> Option<bool> {
        None
    }
}

/// What [`Ceilings::stand`] decides.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Proceed,
    Warn(String),
    Held(String),
}

/// An agent's use: dollars and tokens.
type Use = (f64, u64);

static CEILINGS: std::sync::OnceLock<Arc<dyn Ceilings>> = std::sync::OnceLock::new();

/// Makes `ceilings` the hub's; whether it was the first.
pub fn install_ceilings(ceilings: Arc<dyn Ceilings>) -> bool {
    CEILINGS.set(ceilings).is_ok()
}

/// How long a fetched override set is trusted before re-reading the store —
/// the ceiling on how stale a freshly granted boost can be.
const OVERRIDE_CACHE_TTL: Duration = Duration::from_secs(5);

/// Verdict for one prospective LLM turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Admission {
    Proceed,
    /// Over the soft-warn ratio for a scope; emitted once per scope per day.
    Warn(String),
    /// A ceiling is reached; the turn must not run.
    Deny(String),
    /// Background work waits: the person's plan is nearly full. Not a
    /// failure of the work, which goes on once the plan has room.
    Waits(String),
    /// Background work using far more of the person's plan than it usually
    /// does: stopped, and what runs it turns it off and tells its owner.
    /// `first`: this admission stopped it (tell them now); else it was
    /// stopped before.
    Stopped {
        why: String,
        first: bool,
    },
    /// The person's budget on Desk holds the agent until they say Continue
    /// (or the period ends): not a failure of the work, which waits.
    Held(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Scope {
    Hub,
    Agent(String),
    Identity(String),
}

impl Scope {
    fn describe(&self) -> String {
        match self {
            Scope::Hub => "this workspace".to_string(),
            Scope::Agent(id) => format!("agent `{id}`"),
            Scope::Identity(_) => "your account".to_string(),
        }
    }

    fn config_key(&self) -> &'static str {
        match self {
            Scope::Hub => "hub_daily_usd",
            Scope::Agent(_) => "agent_daily_usd",
            Scope::Identity(_) => "identity_daily_usd",
        }
    }

    /// The part of `spend` this scope's ceiling counts.
    fn spent_in(&self, spend: &[MeteredSpend]) -> f64 {
        spend
            .iter()
            .filter(|s| match self {
                Scope::Hub => true,
                Scope::Agent(id) => s.agent_id == *id,
                Scope::Identity(id) => s.identity_id.as_deref() == Some(id.as_str()),
            })
            .map(|s| s.cost_usd)
            .sum()
    }
}

/// How status reports spend recorded under no identity.
const UNKNOWN_IDENTITY: &str = "unknown";

/// `spend` totalled per `key`.
fn total_by(spend: &[MeteredSpend], key: impl Fn(&MeteredSpend) -> String) -> HashMap<String, f64> {
    spend.iter().fold(HashMap::new(), |mut totals, s| {
        *totals.entry(key(s)).or_default() += s.cost_usd;
        totals
    })
}

pub struct CostGovernor {
    store: Arc<dyn TelemetryStore>,
    cfg: BudgetConfig,
    tz: Tz,
    overrides: Option<Arc<dyn BudgetOverrideStore>>,
    override_cache: Mutex<Option<(Instant, Vec<BudgetOverride>)>>,
    spend: Mutex<HashMap<Scope, (Instant, f64)>>,
    warned: Mutex<HashSet<(Scope, NaiveDate)>>,
    /// The ceilings this governor alone reads (tests); else the hub's.
    ceilings: std::sync::RwLock<Option<Arc<dyn Ceilings>>>,
    /// Each agent's use since a period began: (metered usd, every token).
    used: Mutex<HashMap<(String, Period), (Instant, Use)>>,
    plan_guard: Arc<PlanGuard>,
}

/// What the plan guard reads of one prospective turn: the login it would
/// run on (none: not on a plan, or none to tell).
#[derive(Default, Clone, Copy)]
pub struct OnPlan<'a> {
    pub login: Option<&'a Login>,
}

impl CostGovernor {
    /// Standard construction: picks up the process-wide override store
    /// installed at boot (None in most tests → base config only).
    pub fn new(store: Arc<dyn TelemetryStore>, cfg: BudgetConfig, tz: Tz) -> Self {
        Self::with_override_store(
            store,
            cfg,
            tz,
            crate::hub_core::budget_overrides::global_store(),
        )
    }

    pub fn with_override_store(
        store: Arc<dyn TelemetryStore>,
        cfg: BudgetConfig,
        tz: Tz,
        overrides: Option<Arc<dyn BudgetOverrideStore>>,
    ) -> Self {
        // Once per process, not once per agent service.
        static DEAD_OVERRIDE_WARNING: std::sync::Once = std::sync::Once::new();
        DEAD_OVERRIDE_WARNING.call_once(|| warn_dead_toml_overrides(&cfg));
        Self {
            store,
            cfg,
            tz,
            overrides,
            override_cache: Mutex::new(None),
            spend: Mutex::new(HashMap::new()),
            warned: Mutex::new(HashSet::new()),
            ceilings: std::sync::RwLock::new(None),
            used: Mutex::new(HashMap::new()),
            plan_guard: PlanGuard::global(),
        }
    }

    /// This governor with `guard` in place of the hub's plan guard (tests).
    pub fn with_plan_guard(mut self, guard: Arc<PlanGuard>) -> Self {
        self.plan_guard = guard;
        self
    }

    pub fn plan_guard(&self) -> &Arc<PlanGuard> {
        &self.plan_guard
    }

    /// The share of a window background work on a plan pauses from: the
    /// person's own when they set one, else `[budget.plan]`'s.
    fn plan_pause_at(&self) -> f64 {
        self.ceilings()
            .and_then(|c| c.plan_pause_at())
            .unwrap_or_else(|| self.cfg.plan.pause_at())
    }

    /// Whether a boss's coordination goes on past the plan threshold: the
    /// person's own setting when they set one, else `[budget.plan]`'s.
    pub fn coordinates_past(&self) -> bool {
        self.ceilings()
            .and_then(|c| c.plan_coordinate_past())
            .unwrap_or(self.cfg.plan.coordinate_past)
    }

    /// [`Self::plan_pause_at`], while the plan guard is on.
    pub fn plan_threshold(&self) -> Option<f64> {
        self.cfg.plan.enabled.then(|| self.plan_pause_at())
    }

    /// Whether the plan threshold holds background work on `login` at `now`.
    pub fn plan_holds(&self, login: &Login, now: DateTime<Utc>) -> Option<Held> {
        self.plan_threshold()
            .and_then(|threshold| self.plan_guard.holds(threshold, login, now))
    }

    /// This governor with `ceilings` in place of the hub's.
    pub fn with_ceilings(self, ceilings: Arc<dyn Ceilings>) -> Self {
        self.use_ceilings(ceilings);
        self
    }

    /// Reads `ceilings` from now on, in place of the hub's.
    pub fn use_ceilings(&self, ceilings: Arc<dyn Ceilings>) {
        *self.ceilings.write().expect("ceilings lock") = Some(ceilings);
    }

    fn ceilings(&self) -> Option<Arc<dyn Ceilings>> {
        self.ceilings
            .read()
            .expect("ceilings lock")
            .clone()
            .or_else(|| CEILINGS.get().cloned())
    }

    /// What `agent_id` used since `period` began: the money it spent (a
    /// plan's calls are no money) and every token; cached as long as spend
    /// is.
    fn used_since(
        &self,
        agent_id: &str,
        period: Period,
        now: DateTime<Utc>,
    ) -> eyre::Result<(f64, u64)> {
        let key = (agent_id.to_string(), period);
        if let Some((at, used)) = self.used.lock().expect("used lock").get(&key) {
            if at.elapsed() < SPEND_CACHE_TTL {
                return Ok(*used);
            }
        }
        let from = budget::window_start(period, now, self.tz);
        let used = self
            .store
            .agent_use(from, now)?
            .into_iter()
            .find(|u| u.agent_id == agent_id)
            .map_or((0.0, 0), |u| (u.metered_usd, u.tokens));
        self.used
            .lock()
            .expect("used lock")
            .insert(key, (Instant::now(), used));
        Ok(used)
    }

    /// The person's budgets for `agent_id`, through the installed
    /// ceilings: a hold refuses the turn; nothing installed, nothing said.
    fn ceiling_admission(&self, agent_id: &str, preflight: bool) -> Admission {
        let Some(ceilings) = self.ceilings() else {
            return Admission::Proceed;
        };
        let held = ceilings.held(agent_id);
        let budgets = ceilings.budgets(agent_id);
        if budgets.is_empty() && held.is_none() {
            return Admission::Proceed;
        }
        let standings = match self.standings(agent_id, &budgets) {
            Ok(standings) => standings,
            Err(e) => {
                warn!(error = %e, agent = %agent_id, "Agent use lookup failed — admitting turn");
                // What already holds it still does.
                return held.map_or(Admission::Proceed, Admission::Held);
            }
        };
        // Stood every time, held or not: a hold lapses when its period ends.
        match ceilings.stand(agent_id, standings, preflight) {
            Verdict::Proceed => Admission::Proceed,
            Verdict::Warn(w) => Admission::Warn(w),
            Verdict::Held(why) => Admission::Held(why),
        }
    }

    /// Where `agent_id` stands on each of `budgets` now.
    fn standings(&self, agent_id: &str, budgets: &[Budget]) -> eyre::Result<Vec<Standing>> {
        let now = Utc::now();
        budgets
            .iter()
            .map(|b| {
                let (usd, tokens) = self.used_since(agent_id, b.period, now)?;
                let used = match b.unit {
                    Unit::Usd => usd,
                    Unit::Tokens => tokens as f64,
                };
                Ok(budget::standing_of(
                    b,
                    used,
                    budget::window_start(b.period, now, self.tz),
                    budget::window_end(b.period, now, self.tz),
                ))
            })
            .collect()
    }

    /// The person's budget of `agent_id`'s that is past its warning now,
    /// the tightest when more are: read alone, nothing is stood on it.
    pub fn budget_warning(&self, agent_id: &str) -> Option<Standing> {
        let budgets = self.ceilings()?.budgets(agent_id);
        let standings = self.standings(agent_id, &budgets).ok()?;
        budget::tightest(standings).filter(|s| s.status != budget::Status::Under)
    }

    pub fn config(&self) -> &BudgetConfig {
        &self.cfg
    }

    /// The overrides currently in force, refreshed from the store at most
    /// every [`OVERRIDE_CACHE_TTL`]. The store read happens OUTSIDE the cache
    /// lock (it can be a network round-trip; holding the lock would park
    /// every concurrent turn behind it), and an error re-stamps the cache so
    /// a dead store is retried at TTL cadence — fail-open to the last known
    /// set, never a per-turn stall.
    fn active_overrides(&self) -> Vec<BudgetOverride> {
        let Some(ref store) = self.overrides else {
            return Vec::new();
        };
        {
            let cache = self.override_cache.lock().expect("override cache lock");
            if let Some((at, ref cached)) = *cache {
                if at.elapsed() < OVERRIDE_CACHE_TTL {
                    return cached.clone();
                }
            }
        }
        let result = store.list_active(Utc::now());
        let mut cache = self.override_cache.lock().expect("override cache lock");
        match result {
            Ok(fresh) => {
                *cache = Some((Instant::now(), fresh.clone()));
                fresh
            }
            Err(e) => {
                warn!(error = %e, "Budget override lookup failed — using last known set");
                let stale = cache.as_ref().map(|(_, c)| c.clone()).unwrap_or_default();
                *cache = Some((Instant::now(), stale.clone()));
                stale
            }
        }
    }

    /// The runtime override in force for a scope, if any.
    fn find_override<'a>(
        scope: &Scope,
        active: &'a [BudgetOverride],
    ) -> Option<&'a BudgetOverride> {
        active.iter().find(|o| match (o.scope, scope) {
            (OverrideScope::Hub, Scope::Hub) => true,
            (OverrideScope::Agent, Scope::Agent(id)) => o.key == *id,
            (OverrideScope::Identity, Scope::Identity(id)) => o.key == *id,
            _ => false,
        })
    }

    /// Whether `identity`'s spend is exempt from the per-identity ceiling.
    pub fn is_exempt(&self, identity: &str) -> bool {
        self.cfg.exempt_identities.iter().any(|e| e == identity)
    }

    /// Admit or refuse one LLM turn for `agent_id`, attributed to `identity`.
    /// The first breached ceiling wins; warnings are collected only when
    /// nothing denies.
    pub fn admit_turn(&self, agent_id: &str, identity: Option<&str>) -> Admission {
        self.admit_turn_on(agent_id, identity, OnPlan::default())
    }

    /// [`Self::admit_turn`] for a turn that would run `on` a plan: background
    /// work there is held by the plan guard as by any budget, and a turn it
    /// admits is counted toward its work.
    pub fn admit_turn_on(
        &self,
        agent_id: &str,
        identity: Option<&str>,
        on: OnPlan<'_>,
    ) -> Admission {
        let admitted = self.admit(agent_id, identity, false, on);
        if matches!(admitted, Admission::Proceed | Admission::Warn(_)) {
            if let Some(work) = workforce_common::work_use::current() {
                workforce_common::work_use::mark_underway();
                self.plan_guard
                    .began(&work, identity, on.login.map(|l| plan_of(l.kind)));
            }
        }
        admitted
    }

    /// What [`Self::admit_turn`] would decide, asked before a scheduled run:
    /// holds and refuses as the turn would, but says no warning (the turn
    /// says it, once).
    pub fn preflight(&self, agent_id: &str, identity: Option<&str>) -> Admission {
        self.preflight_on(agent_id, identity, OnPlan::default())
    }

    /// [`Self::preflight`] for a turn that would run `on` a plan.
    pub fn preflight_on(
        &self,
        agent_id: &str,
        identity: Option<&str>,
        on: OnPlan<'_>,
    ) -> Admission {
        self.admit(agent_id, identity, true, on)
    }

    fn admit(
        &self,
        agent_id: &str,
        identity: Option<&str>,
        preflight: bool,
        on: OnPlan<'_>,
    ) -> Admission {
        // The person's budgets on Desk hold whatever `[budget]` says.
        let ceiling = self.ceiling_admission(agent_id, preflight);
        if let Admission::Held(_) = ceiling {
            return ceiling;
        }
        // Background work on a plan: the plan's own budget. Never the
        // person's own turns, which run outside any background work.
        if let Some(work) = workforce_common::work_use::current() {
            use crate::hub_core::plan_guard::Verdict as Plan;
            // The threshold only holds work from starting: a run with a turn
            // already admitted goes on, and so does a boss's coordination
            // while the person lets it (a runaway is still judged).
            let coordinating = work.class == workforce_common::work_use::WorkClass::Coordination
                && self.coordinates_past();
            let threshold =
                if coordinating || (!preflight && workforce_common::work_use::underway()) {
                    crate::hub_core::plan_guard::NEVER_PAUSES
                } else {
                    self.plan_pause_at()
                };
            match self
                .plan_guard
                .check(&self.cfg.plan, threshold, &work, on.login, Utc::now())
            {
                Plan::Proceed => {}
                Plan::Waits(why) => return Admission::Waits(why),
                Plan::Stopped { why, first } => {
                    if first {
                        warn!(work = %work.key, agent = %agent_id, %why, "Background work stopped as a runaway");
                    }
                    return Admission::Stopped { why, first };
                }
            }
        }
        // Each warning is said once a period: both are kept.
        match (
            ceiling,
            self.admit_by_config(agent_id, identity, !preflight),
        ) {
            (_, Admission::Deny(why)) => Admission::Deny(why),
            (_, Admission::Held(why)) => Admission::Held(why),
            (_, stopped @ Admission::Stopped { .. }) => stopped,
            (_, Admission::Waits(why)) => Admission::Waits(why),
            (Admission::Warn(a), Admission::Warn(b)) => Admission::Warn(format!("{a} {b}")),
            (Admission::Warn(a), Admission::Proceed) => Admission::Warn(a),
            (
                Admission::Proceed
                | Admission::Deny(_)
                | Admission::Held(_)
                | Admission::Waits(_)
                | Admission::Stopped { .. },
                decided,
            ) => decided,
        }
    }

    /// `[budget]`'s rules, unchanged; `warn` false says no warning (and
    /// keeps today's for later).
    fn admit_by_config(&self, agent_id: &str, identity: Option<&str>, warn: bool) -> Admission {
        if !self.cfg.enabled {
            return Admission::Proceed;
        }
        let (day, from, to) = self.today_window();
        let mut warning = None;
        for (scope, limit) in self.daily_limits(agent_id, identity) {
            let spent = match self.spent_today(&scope, from, to) {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, scope = ?scope, "Budget spend lookup failed — admitting turn");
                    continue;
                }
            };
            if spent >= limit {
                return Admission::Deny(deny_message(&scope, spent, limit));
            }
            if warn
                && spent >= limit * self.cfg.soft_warn_ratio
                && self.first_warning_today(&scope, day)
            {
                warning.get_or_insert_with(|| warn_message(&scope, spent, limit));
            }
        }
        warning.map_or(Admission::Proceed, Admission::Warn)
    }

    /// `[budget]`'s daily ceilings a turn of `agent_id` for `identity`
    /// counts against, each as a runtime override replaces it: none for an
    /// exempt identity, nor where a ceiling is off.
    fn daily_limits(&self, agent_id: &str, identity: Option<&str>) -> Vec<(Scope, f64)> {
        let active = self.active_overrides();
        [
            Some((Scope::Hub, self.cfg.hub_daily_usd)),
            Some((
                Scope::Agent(agent_id.to_string()),
                self.cfg.for_agent(agent_id).agent_daily_usd,
            )),
            identity
                .filter(|id| !self.is_exempt(id))
                .map(|id| (Scope::Identity(id.to_string()), self.cfg.identity_daily_usd)),
        ]
        .into_iter()
        .flatten()
        .map(|(scope, limit)| {
            let limit = Self::find_override(&scope, &active).map_or(limit, |o| o.daily_usd);
            (scope, limit)
        })
        .filter(|(_, limit)| *limit > 0.0)
        .collect()
    }

    /// What is left today of the tightest daily dollar budget a turn of
    /// `agent_id` for `identity` counts against: `[budget]`'s, and the
    /// person's day budgets on Desk. None where no such budget applies; a
    /// spend that can't be read leaves its budget out, as admission does.
    pub fn left_today(&self, agent_id: &str, identity: Option<&str>) -> Option<f64> {
        let (_, from, to) = self.today_window();
        let limits = if self.cfg.enabled {
            self.daily_limits(agent_id, identity)
        } else {
            Vec::new()
        };
        let configured = limits.into_iter().filter_map(|(scope, limit)| {
            self.spent_today(&scope, from, to)
                .ok()
                .map(|spent| limit - spent)
        });
        let on_desk = self
            .ceilings()
            .map(|ceilings| ceilings.budgets(agent_id))
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.unit == Unit::Usd && b.period == Period::Day)
            .filter_map(|b| {
                self.used_since(agent_id, Period::Day, to)
                    .ok()
                    .map(|(usd, _)| b.amount - usd)
            });
        configured
            .chain(on_desk)
            .reduce(f64::min)
            .map(|left| left.max(0.0))
    }

    /// (local calendar day, UTC window start, UTC now).
    fn today_window(&self) -> (NaiveDate, DateTime<Utc>, DateTime<Utc>) {
        let now = Utc::now();
        let local = now.with_timezone(&self.tz);
        let day = local.date_naive();
        let midnight = day.and_hms_opt(0, 0, 0).expect("midnight exists");
        let from = self
            .tz
            .from_local_datetime(&midnight)
            .earliest()
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|| now - chrono::Duration::days(1));
        (day, from, now)
    }

    fn spent_today(
        &self,
        scope: &Scope,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> eyre::Result<f64> {
        if let Some((at, cached)) = self.spend.lock().expect("spend lock").get(scope) {
            if at.elapsed() < SPEND_CACHE_TTL {
                return Ok(*cached);
            }
        }
        let spent = scope.spent_in(&self.store.metered_spend(from, to)?);
        self.spend
            .lock()
            .expect("spend lock")
            .insert(scope.clone(), (Instant::now(), spent));
        Ok(spent)
    }

    fn first_warning_today(&self, scope: &Scope, day: NaiveDate) -> bool {
        let mut warned = self.warned.lock().expect("warned lock");
        warned.retain(|(_, d)| *d == day);
        warned.insert((scope.clone(), day))
    }

    /// A live snapshot of spend vs. effective ceilings. `agent_ids` names the
    /// agents to report (the registry's list); identity coverage is either
    /// one identity (the caller's own) or — for admins — every identity with
    /// spend today. Spend figures are direct store reads (no per-scope
    /// cache), so this reflects "now" to within telemetry-write latency.
    pub fn status(
        &self,
        agent_ids: &[String],
        identity: Option<&str>,
        all_identities: bool,
    ) -> eyre::Result<BudgetStatus> {
        let (day, from, to) = self.today_window();
        let active = self.active_overrides();
        let spend = self.store.metered_spend(from, to)?;
        let by_agent = total_by(&spend, |s| s.agent_id.clone());
        let by_identity: Vec<(String, f64)> = total_by(&spend, |s| {
            s.identity_id
                .clone()
                .unwrap_or_else(|| UNKNOWN_IDENTITY.to_string())
        })
        .into_iter()
        .collect();

        let scope_status = |scope: Scope, base_limit: f64, spent: f64| {
            let ov = Self::find_override(&scope, &active);
            // An exempt identity has no ceiling at all — reporting the base
            // limit would show a false red bar for the busiest system users.
            let exempt = matches!(&scope, Scope::Identity(id) if self.is_exempt(id));
            let limit = if exempt {
                0.0
            } else {
                ov.map(|o| o.daily_usd).unwrap_or(base_limit)
            };
            ScopeStatus {
                key: match &scope {
                    Scope::Hub => String::new(),
                    Scope::Agent(id) | Scope::Identity(id) => id.clone(),
                },
                spent_usd: spent,
                limit_usd: limit,
                unlimited: limit <= 0.0,
                overridden: !exempt && ov.is_some(),
                override_expires_at: ov.filter(|_| !exempt).and_then(|o| o.expires_at),
            }
        };

        let hub = scope_status(
            Scope::Hub,
            self.cfg.hub_daily_usd,
            Scope::Hub.spent_in(&spend),
        );

        // Agents: the registry's list, plus any agent-scoped override target
        // not in it (a departed agent's override must stay visible/clearable).
        let mut agent_keys: Vec<String> = agent_ids.to_vec();
        for o in active.iter().filter(|o| o.scope == OverrideScope::Agent) {
            if !agent_keys.contains(&o.key) {
                agent_keys.push(o.key.clone());
            }
        }
        let mut agents: Vec<ScopeStatus> = agent_keys
            .iter()
            .map(|id| {
                scope_status(
                    Scope::Agent(id.clone()),
                    self.cfg.for_agent(id).agent_daily_usd,
                    by_agent.get(id).copied().unwrap_or(0.0),
                )
            })
            .collect();
        agents.sort_by(|a, b| b.spent_usd.total_cmp(&a.spent_usd));

        let mut identities: Vec<ScopeStatus> = if all_identities {
            // Everyone with spend today, plus override targets with no spend
            // yet — a proactively granted boost must be visible before its
            // first turn.
            let mut keys: Vec<(String, f64)> = by_identity.clone();
            for o in active.iter().filter(|o| o.scope == OverrideScope::Identity) {
                if !keys.iter().any(|(id, _)| *id == o.key) {
                    keys.push((o.key.clone(), 0.0));
                }
            }
            keys.into_iter()
                .map(|(id, spent)| {
                    scope_status(Scope::Identity(id), self.cfg.identity_daily_usd, spent)
                })
                .collect()
        } else {
            identity
                .map(|id| {
                    let spent = by_identity
                        .iter()
                        .find(|(i, _)| i == id)
                        .map_or(0.0, |(_, c)| *c);
                    vec![scope_status(
                        Scope::Identity(id.to_string()),
                        self.cfg.identity_daily_usd,
                        spent,
                    )]
                })
                .unwrap_or_default()
        };
        identities.sort_by(|a, b| b.spent_usd.total_cmp(&a.spent_usd));

        Ok(BudgetStatus {
            enabled: self.cfg.enabled,
            day,
            hub,
            agents,
            identities,
            overrides: active,
        })
    }
}

/// Spend vs. effective ceiling for one scope. `limit_usd <= 0` (mirrored by
/// `unlimited`) means no ceiling.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScopeStatus {
    pub key: String,
    pub spent_usd: f64,
    pub limit_usd: f64,
    pub unlimited: bool,
    pub overridden: bool,
    pub override_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BudgetStatus {
    pub enabled: bool,
    pub day: NaiveDate,
    pub hub: ScopeStatus,
    pub agents: Vec<ScopeStatus>,
    pub identities: Vec<ScopeStatus>,
    pub overrides: Vec<BudgetOverride>,
}

/// TOML `[budget.agents.*]` entries can only tighten (min-merge). An entry
/// above its hub-wide value is dead config — the mistake that silently kept
/// an agent capped in production; say so at boot.
fn warn_dead_toml_overrides(cfg: &BudgetConfig) {
    for (agent, o) in &cfg.agents {
        if let Some(v) = o.agent_daily_usd {
            if cfg.agent_daily_usd > 0.0 && v > cfg.agent_daily_usd {
                warn!(
                    agent = %agent,
                    override_usd = v,
                    global_usd = cfg.agent_daily_usd,
                    "[budget.agents] entries only tighten — this one exceeds the global and has no effect"
                );
            }
        }
    }
}

/// The trust-free backstop behind the estimate-confirm flow: a `confirmed:
/// true` scheduler call — the only shape that creates over-threshold
/// recurring work — produces a real user-facing Ask via the existing
/// self-serve approval prompt, so the model cannot approve on the user's
/// behalf. Below-threshold creates never set `confirmed` and never prompt.
/// Mirrors `crate::aws::default_policies`, with the same trade-off:
/// constitutional-first, first-match evaluation means an operator YAML rule
/// naming `scheduler` is shadowed by this rule's outer Allow — operator
/// tightening for the scheduler belongs in the permissions cascade (which
/// runs after this engine) or `[budget]`.
pub fn default_policies(budget: &BudgetConfig) -> Vec<workforce_policy::rules::PolicyRule> {
    use workforce_policy::rules::{
        ConditionOperator, PolicyRule, PolicyScope, RuleAction, RuleCondition,
    };
    // The plan guard asks the same way: raising a job's plan limit or
    // turning back on one it stopped is the person's click.
    if !budget.enabled && !budget.plan.enabled {
        return Vec::new();
    }
    vec![PolicyRule {
        name: "scheduler-confirmed-create-ask".to_string(),
        scope: PolicyScope::Global,
        tool: "scheduler".to_string(),
        action: RuleAction::Allow,
        conditions: vec![RuleCondition {
            field: "confirmed".to_string(),
            operator: ConditionOperator::Equals,
            value: serde_json::Value::Bool(true),
            action: RuleAction::Ask,
        }],
        priority: 10,
        constitutional: true,
    }]
}

fn deny_message(scope: &Scope, spent: f64, limit: f64) -> String {
    format!(
        "Daily LLM budget reached for {}: ${:.2} of ${:.2} spent today. \
         New requests are paused until tomorrow. A SysAdmin can raise it \
         immediately with a runtime override (ask an agent via the `budget` \
         tool, or use the admin UI's Budget page), or permanently via \
         `[budget] {}` in the workforce config file.",
        scope.describe(),
        spent,
        limit,
        scope.config_key()
    )
}

fn warn_message(scope: &Scope, spent: f64, limit: f64) -> String {
    format!(
        "Heads up: {} has spent ${:.2} of its ${:.2} daily LLM budget.",
        scope.describe(),
        spent,
        limit
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::persistence::{CostRecord, SqliteStore};
    use workforce_common::settings::AgentBudgetOverride;

    fn record(agent: &str, identity: Option<&str>, cost: f64) -> CostRecord {
        CostRecord {
            agent_id: agent.to_string(),
            model: "m".to_string(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            cost_usd: cost,
            team_id: None,
            task_id: None,
            task_type: None,
            ticket_id: None,
            identity_id: identity.map(str::to_string),
            description: None,
            ..Default::default()
        }
    }

    fn governor(cfg: BudgetConfig, records: &[CostRecord]) -> CostGovernor {
        let store = Arc::new(SqliteStore::in_memory().unwrap());
        for r in records {
            store.record_cost(r).unwrap();
        }
        CostGovernor::new(store, cfg, chrono_tz::UTC)
    }

    fn cfg() -> BudgetConfig {
        BudgetConfig {
            hub_daily_usd: 100.0,
            agent_daily_usd: 50.0,
            identity_daily_usd: 10.0,
            ..BudgetConfig::default()
        }
    }

    /// The person's budgets on Desk, as a stand-in: held while any is over.
    struct Budgets {
        budgets: Vec<Budget>,
        stood: Mutex<Vec<Standing>>,
    }

    impl Ceilings for Budgets {
        fn budgets(&self, _: &str) -> Vec<Budget> {
            self.budgets.clone()
        }
        fn held(&self, _: &str) -> Option<String> {
            None
        }
        fn stand(&self, _: &str, standings: Vec<Standing>, _: bool) -> Verdict {
            let over = standings.iter().any(|s| s.status == budget::Status::Over);
            *self.stood.lock().unwrap() = standings;
            match over {
                true => Verdict::Held("Atlas is over its day budget.".into()),
                false => Verdict::Proceed,
            }
        }
    }

    fn day_budget(unit: Unit, amount: f64) -> Budget {
        Budget {
            id: uuid::Uuid::new_v4(),
            scope: budget::BudgetScope::Agent("a".into()),
            group: None,
            period: Period::Day,
            unit,
            amount,
            warn_at: budget::WARN_AT,
            on_exceed: budget::OnExceed::Pause,
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn with_no_ceilings_installed_admission_is_the_configs_alone() {
        let off = BudgetConfig {
            enabled: false,
            ..cfg()
        };
        let g = governor(off, &[record("a", Some("u"), 500.0)]);
        assert!(g.ceilings().is_none());
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
        let g = governor(cfg(), &[record("a", Some("u"), 1.0)]);
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn whats_left_today_is_the_tightest_daily_dollar_budget_less_its_money_spent() {
        let close = |left: Option<f64>, expected: f64| {
            assert!(
                left.is_some_and(|l| (l - expected).abs() < 1e-9),
                "{left:?} for {expected}"
            )
        };
        let spend = [record("a", Some("u"), 4.0), record("b", Some("v"), 30.0)];
        close(governor(cfg(), &spend).left_today("a", Some("u")), 6.0);
        close(governor(cfg(), &spend).left_today("a", None), 46.0);
        close(governor(cfg(), &spend).left_today("b", Some("v")), 0.0);

        let mut exempt = cfg();
        exempt.exempt_identities = vec!["u".into()];
        close(governor(exempt, &spend).left_today("a", Some("u")), 46.0);

        let off = BudgetConfig {
            enabled: false,
            ..cfg()
        };
        assert_eq!(
            governor(off.clone(), &spend).left_today("a", Some("u")),
            None
        );

        let mut plan = record("a", Some("u"), 400.0);
        plan.billing = workforce_common::subscription::Billing::Subscription;
        let on_desk = |budgets| {
            governor(off.clone(), &[plan.clone(), record("a", Some("u"), 0.5)]).with_ceilings(
                Arc::new(Budgets {
                    budgets,
                    stood: Mutex::new(Vec::new()),
                }),
            )
        };
        close(
            on_desk(vec![day_budget(Unit::Usd, 3.0), day_budget(Unit::Usd, 2.0)])
                .left_today("a", Some("u")),
            1.5,
        );
        let weekly = Budget {
            period: Period::Week,
            ..day_budget(Unit::Usd, 1.0)
        };
        assert_eq!(
            on_desk(vec![day_budget(Unit::Tokens, 5.0), weekly]).left_today("a", Some("u")),
            None,
            "a token budget or another period's is no dollars left today"
        );
    }

    #[test]
    fn a_plans_calls_never_hold_a_dollar_budget_but_their_tokens_count() {
        let mut plan = record("a", Some("u"), 400.0);
        plan.billing = workforce_common::subscription::Billing::Subscription;
        let paid = record("a", Some("u"), 0.5);
        // A dollar budget the person set on Desk counts only money.
        let dollars = Arc::new(Budgets {
            budgets: vec![day_budget(Unit::Usd, 1.0)],
            stood: Mutex::new(Vec::new()),
        });
        let g = governor(cfg(), &[plan.clone(), paid.clone()]).with_ceilings(dollars.clone());
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
        let stood = dollars.stood.lock().unwrap().clone();
        assert!(
            (stood[0].used - 0.5).abs() < 1e-9,
            "the paid call alone: {stood:?}"
        );
        // `[budget]`'s ceilings likewise: $400 of plan use is under $10.
        assert_eq!(
            governor(cfg(), &[plan.clone()]).admit_turn("a", Some("u")),
            Admission::Proceed
        );
        // A token budget counts every token, a plan's too, even with
        // `[budget]` off.
        let off = BudgetConfig {
            enabled: false,
            ..cfg()
        };
        let tokens = Arc::new(Budgets {
            budgets: vec![day_budget(Unit::Tokens, 3.0)],
            stood: Mutex::new(Vec::new()),
        });
        let g = governor(off, &[plan, paid]).with_ceilings(tokens.clone());
        assert_eq!(
            g.admit_turn("a", None),
            Admission::Held("Atlas is over its day budget.".into())
        );
        assert_eq!(tokens.stood.lock().unwrap()[0].used, 4.0, "four tokens");
        // Another agent's use is its own.
        assert_eq!(g.admit_turn("b", None), Admission::Proceed);
        assert_eq!(tokens.stood.lock().unwrap()[0].used, 0.0);
    }

    fn plan_login() -> crate::hub_core::logins::resolve::Login {
        crate::hub_core::logins::test_support::claude_login("governor-plan")
    }

    fn weekly(used: f64) -> workforce_common::usage::Window {
        workforce_common::usage::Window {
            used_percent: used,
            resets_at: Some(Utc::now() + chrono::Duration::days(3)),
            minutes: workforce_common::usage::SEVEN_DAY,
        }
    }

    #[tokio::test]
    async fn background_work_waits_on_a_nearly_full_plan_and_the_persons_own_turns_never_do() {
        let guard = Arc::new(PlanGuard::new());
        let g = governor(cfg(), &[]).with_plan_guard(Arc::clone(&guard));
        let login = plan_login();
        let on = OnPlan {
            login: Some(&login),
        };
        guard.observe(&login, &[weekly(99.0)], Utc::now());
        // The person typing to their agent: never held, even at 99%.
        assert_eq!(g.admit_turn_on("a", Some("u"), on), Admission::Proceed);
        let job = workforce_common::work_use::Work::job("a", "j1", "email check");
        let held = workforce_common::work_use::within(job.clone(), async {
            (
                g.preflight_on("a", Some("u"), on),
                g.admit_turn_on("a", Some("u"), on),
            )
        })
        .await;
        match held {
            (Admission::Waits(a), Admission::Waits(b)) => {
                assert_eq!(a, b);
                assert!(a.contains("your weekly Claude plan is at 99%"), "{a}");
            }
            other => panic!("{other:?}"),
        }
        // Usage drops (a newer reading): it goes on by itself.
        guard.observe(
            &login,
            &[weekly(20.0)],
            Utc::now() + chrono::Duration::seconds(1),
        );
        let admitted =
            workforce_common::work_use::within(job, async { g.admit_turn_on("a", Some("u"), on) })
                .await;
        assert_eq!(admitted, Admission::Proceed);
    }

    /// The person's own threshold, as Desk keeps it.
    struct PausesAt(f64);

    impl Ceilings for PausesAt {
        fn budgets(&self, _: &str) -> Vec<Budget> {
            Vec::new()
        }
        fn held(&self, _: &str) -> Option<String> {
            None
        }
        fn stand(&self, _: &str, _: Vec<Standing>, _: bool) -> Verdict {
            Verdict::Proceed
        }
        fn plan_pause_at(&self) -> Option<f64> {
            Some(self.0)
        }
    }

    /// The person's "Keep coordinating past my background limit", as Desk
    /// keeps it.
    struct Coordinates(bool);

    impl Ceilings for Coordinates {
        fn budgets(&self, _: &str) -> Vec<Budget> {
            Vec::new()
        }
        fn held(&self, _: &str) -> Option<String> {
            None
        }
        fn stand(&self, _: &str, _: Vec<Standing>, _: bool) -> Verdict {
            Verdict::Proceed
        }
        fn plan_coordinate_past(&self) -> Option<bool> {
            Some(self.0)
        }
    }

    #[tokio::test]
    async fn a_bosss_coordination_goes_past_the_threshold_while_the_person_lets_it() {
        let guard = Arc::new(PlanGuard::new());
        let g = governor(cfg(), &[]).with_plan_guard(Arc::clone(&guard));
        let login = plan_login();
        let on = OnPlan {
            login: Some(&login),
        };
        guard.observe(&login, &[weekly(96.0)], Utc::now());
        let admitted = |work: workforce_common::work_use::Work| {
            workforce_common::work_use::sync_within_opt(Some(work), || {
                g.preflight_on("a", None, on)
            })
        };
        let coordinating = workforce_common::work_use::Work::coordination("a", "p", "Atlas");
        let own_turns = workforce_common::work_use::Work::boss("a", "p", "Atlas");
        assert!(g.coordinates_past(), "on by default");
        assert_eq!(admitted(coordinating.clone()), Admission::Proceed);
        assert!(matches!(admitted(own_turns.clone()), Admission::Waits(_)));
        g.use_ceilings(Arc::new(Coordinates(false)));
        assert!(!g.coordinates_past());
        assert!(matches!(
            admitted(coordinating.clone()),
            Admission::Waits(_)
        ));
        g.use_ceilings(Arc::new(Coordinates(true)));
        assert_eq!(admitted(coordinating), Admission::Proceed);
        assert!(matches!(admitted(own_turns), Admission::Waits(_)));
    }

    #[tokio::test]
    async fn the_persons_own_threshold_replaces_the_configs_for_every_check() {
        let guard = Arc::new(PlanGuard::new());
        let g = governor(cfg(), &[]).with_plan_guard(Arc::clone(&guard));
        let login = plan_login();
        let on = OnPlan {
            login: Some(&login),
        };
        guard.observe(&login, &[weekly(93.0)], Utc::now());
        let job = workforce_common::work_use::Work::job("a", "j1", "email check");
        let admitted = || {
            workforce_common::work_use::within(job.clone(), async { g.preflight_on("a", None, on) })
        };
        assert!(matches!(admitted().await, Admission::Waits(_)));
        assert_eq!(
            g.plan_holds(&login, Utc::now()).map(|h| h.threshold),
            Some(90.0)
        );
        assert_eq!(g.plan_threshold(), Some(90.0));
        g.use_ceilings(Arc::new(PausesAt(95.0)));
        assert_eq!(g.plan_threshold(), Some(95.0));
        assert_eq!(admitted().await, Admission::Proceed);
        assert_eq!(g.plan_holds(&login, Utc::now()), None);
        g.use_ceilings(Arc::new(PausesAt(85.0)));
        assert!(
            matches!(admitted().await, Admission::Waits(why) if why.contains("pauses from 85%"))
        );
        assert_eq!(
            g.plan_holds(&login, Utc::now()).map(|h| h.threshold),
            Some(85.0)
        );
        let mut off = cfg();
        off.plan.enabled = false;
        let off = governor(off, &[]).with_plan_guard(Arc::clone(&guard));
        off.use_ceilings(Arc::new(PausesAt(85.0)));
        assert_eq!(off.plan_threshold(), None, "the guard turned off");
        assert_eq!(off.plan_holds(&login, Utc::now()), None);
    }

    #[tokio::test]
    async fn the_threshold_defaults_to_90_and_pauses_new_work_while_running_work_goes_on() {
        let guard = Arc::new(PlanGuard::new());
        let g = governor(cfg(), &[]).with_plan_guard(Arc::clone(&guard));
        assert_eq!(g.plan_threshold(), Some(90.0), "the default");
        let login = plan_login();
        let on = OnPlan {
            login: Some(&login),
        };
        let job = workforce_common::work_use::Work::job("a", "j1", "email check");
        let (just_under, over) = workforce_common::work_use::within(job.clone(), async {
            guard.observe(&login, &[weekly(89.0)], Utc::now());
            let under = g.admit_turn_on("a", Some("u"), on);
            guard.observe(
                &login,
                &[weekly(91.0)],
                Utc::now() + chrono::Duration::seconds(1),
            );
            // The run began under the threshold: its next turns go on.
            let next = (
                g.admit_turn_on("a", Some("u"), on),
                g.admit_turn_on("a", Some("u"), on),
            );
            (under, next)
        })
        .await;
        assert_eq!(just_under, Admission::Proceed);
        assert_eq!(over, (Admission::Proceed, Admission::Proceed));
        // New work, started at 91%, waits; so does a new run of the same job.
        let new_run = workforce_common::work_use::within(job, async {
            (
                g.preflight_on("a", Some("u"), on),
                g.admit_turn_on("a", Some("u"), on),
            )
        })
        .await;
        assert!(matches!(
            new_run,
            (Admission::Waits(_), Admission::Waits(_))
        ));
    }

    #[tokio::test]
    async fn a_looping_background_job_is_stopped_once_and_the_dollar_ceilings_still_come_after() {
        let store = Arc::new(SqliteStore::in_memory().unwrap());
        let guard = Arc::new(PlanGuard::new());
        guard.keep_in(store.clone());
        let g = CostGovernor::new(store, cfg(), chrono_tz::UTC).with_plan_guard(Arc::clone(&guard));
        let job = workforce_common::work_use::Work::job("a", "j1", "email check");
        let verdicts = workforce_common::work_use::within(job, async {
            let mut seen = Vec::new();
            for _ in 0..500 {
                match g.admit_turn("a", Some("u")) {
                    Admission::Proceed => {}
                    other => seen.push(other),
                }
            }
            seen
        })
        .await;
        let firsts = verdicts
            .iter()
            .filter(|v| matches!(v, Admission::Stopped { first: true, .. }))
            .count();
        assert_eq!(firsts, 1, "told once: {verdicts:?}");
        assert!(
            matches!(&verdicts[0], Admission::Stopped { why, .. } if why.starts_with("Your 'email check' job began 360 turns in the last hour")),
            "{verdicts:?}"
        );
        assert!(verdicts[1..]
            .iter()
            .all(|v| matches!(v, Admission::Stopped { first: false, .. })));
        // Other work and the person's own are not stopped with it.
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn a_ceiling_under_its_budget_leaves_the_configs_answer() {
        let ceilings = Arc::new(Budgets {
            budgets: vec![day_budget(Unit::Usd, 100.0)],
            stood: Mutex::new(Vec::new()),
        });
        let g = governor(cfg(), &[record("a", Some("u"), 12.0)]).with_ceilings(ceilings);
        assert!(
            matches!(g.admit_turn("a", Some("u")), Admission::Deny(m) if m.contains("identity_daily_usd"))
        );
    }

    #[test]
    fn under_all_limits_proceeds() {
        let g = governor(cfg(), &[record("a", Some("u"), 1.0)]);
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn identity_over_limit_denies() {
        let g = governor(cfg(), &[record("a", Some("u"), 12.0)]);
        match g.admit_turn("a", Some("u")) {
            Admission::Deny(msg) => {
                assert!(msg.contains("identity_daily_usd"), "{msg}");
                assert!(msg.contains("$12.00"), "{msg}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn agent_over_limit_denies_regardless_of_identity() {
        let g = governor(cfg(), &[record("a", None, 55.0)]);
        assert!(matches!(g.admit_turn("a", Some("u")), Admission::Deny(_)));
        assert_eq!(g.admit_turn("other", Some("u")), Admission::Proceed);
    }

    #[test]
    fn hub_limit_covers_all_agents() {
        let g = governor(
            cfg(),
            &[
                record("a", None, 49.0),
                record("b", None, 49.0),
                record("c", None, 30.0),
            ],
        );
        assert!(matches!(
            g.admit_turn("fresh-agent", None),
            Admission::Deny(_)
        ));
    }

    #[test]
    fn exempt_identity_skips_identity_cap_but_not_hub() {
        let mut c = cfg();
        c.exempt_identities = vec!["system:consolidation".to_string()];
        let g = governor(c, &[record("a", Some("system:consolidation"), 20.0)]);
        assert_eq!(
            g.admit_turn("a", Some("system:consolidation")),
            Admission::Proceed
        );
    }

    #[test]
    fn zero_limit_means_unlimited() {
        let c = BudgetConfig {
            hub_daily_usd: 0.0,
            agent_daily_usd: 0.0,
            identity_daily_usd: 0.0,
            ..BudgetConfig::default()
        };
        let g = governor(c, &[record("a", Some("u"), 99999.0)]);
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn disabled_config_admits_everything() {
        let c = BudgetConfig {
            enabled: false,
            ..cfg()
        };
        let g = governor(c, &[record("a", Some("u"), 99999.0)]);
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn soft_warning_fires_once_per_day() {
        let g = governor(cfg(), &[record("a", Some("u"), 9.0)]);
        assert!(matches!(g.admit_turn("a", Some("u")), Admission::Warn(_)));
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn per_agent_override_tightens() {
        let mut c = cfg();
        c.agents.insert(
            "cheap-agent".to_string(),
            AgentBudgetOverride {
                agent_daily_usd: Some(2.0),
                ..AgentBudgetOverride::default()
            },
        );
        let g = governor(c, &[record("cheap-agent", None, 3.0)]);
        assert!(matches!(
            g.admit_turn("cheap-agent", None),
            Admission::Deny(_)
        ));
    }

    #[test]
    fn tighten_only_semantics() {
        let base = cfg();
        let mut c = base.clone();
        c.agents.insert(
            "a".to_string(),
            AgentBudgetOverride {
                agent_daily_usd: Some(500.0),
                ..AgentBudgetOverride::default()
            },
        );
        assert_eq!(c.for_agent("a").agent_daily_usd, 50.0);
        assert_eq!(c.for_agent("unlisted").agent_daily_usd, 50.0);
    }

    #[test]
    fn subscription_spend_never_consumes_a_budget() {
        let served = |r: CostRecord| CostRecord {
            billing: workforce_common::subscription::Billing::Subscription,
            ..r
        };
        let g = governor(cfg(), &[served(record("a1", Some("alice"), 500.0))]);
        assert_eq!(g.admit_turn("a1", Some("alice")), Admission::Proceed);
        let status = g.status(&["a1".to_string()], Some("alice"), false).unwrap();
        assert_eq!(status.hub.spent_usd, 0.0);
        assert_eq!(status.identities[0].spent_usd, 0.0);

        let g = governor(cfg(), &[record("a1", Some("alice"), 500.0)]);
        assert!(matches!(
            g.admit_turn("a1", Some("alice")),
            Admission::Deny(_)
        ));
    }

    #[test]
    fn empty_store_admits() {
        let g = governor(cfg(), &[]);
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    fn governor_with_overrides(
        cfg: BudgetConfig,
        records: &[CostRecord],
        overrides: &[crate::hub_core::budget_overrides::BudgetOverride],
    ) -> CostGovernor {
        let store = Arc::new(SqliteStore::in_memory().unwrap());
        for r in records {
            store.record_cost(r).unwrap();
        }
        let ov = Arc::new(
            crate::hub_core::budget_overrides::sqlite::SqliteBudgetOverrideStore::in_memory()
                .unwrap(),
        );
        for o in overrides {
            use crate::hub_core::budget_overrides::BudgetOverrideStore;
            ov.upsert(o).unwrap();
        }
        CostGovernor::with_override_store(store, cfg, chrono_tz::UTC, Some(ov))
    }

    fn ov(
        scope: crate::hub_core::budget_overrides::OverrideScope,
        key: &str,
        usd: f64,
        expires_at: Option<DateTime<Utc>>,
    ) -> crate::hub_core::budget_overrides::BudgetOverride {
        crate::hub_core::budget_overrides::BudgetOverride {
            scope,
            key: key.to_string(),
            daily_usd: usd,
            expires_at,
            note: None,
            created_by: "admin".to_string(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn identity_override_raises_the_ceiling() {
        use crate::hub_core::budget_overrides::OverrideScope;
        // $12 spent, base identity cap $10 → denied; override to $100 → admitted.
        let g = governor_with_overrides(
            cfg(),
            &[record("a", Some("u"), 12.0)],
            &[ov(OverrideScope::Identity, "u", 100.0, None)],
        );
        assert_eq!(g.admit_turn("a", Some("u")), Admission::Proceed);
    }

    #[test]
    fn agent_override_replaces_rather_than_tightens() {
        use crate::hub_core::budget_overrides::OverrideScope;
        // Base agent cap $50, spent $55 → denied without; runtime override
        // REPLACES (unlike the TOML min-merge) so $500 admits.
        let g = governor_with_overrides(
            cfg(),
            &[record("a", None, 55.0)],
            &[ov(OverrideScope::Agent, "a", 500.0, None)],
        );
        assert_eq!(g.admit_turn("a", None), Admission::Proceed);
    }

    #[test]
    fn hub_override_applies_and_can_lower() {
        use crate::hub_core::budget_overrides::OverrideScope;
        let g = governor_with_overrides(
            cfg(),
            &[record("a", None, 30.0)],
            &[ov(OverrideScope::Hub, "", 20.0, None)],
        );
        assert!(matches!(g.admit_turn("b", None), Admission::Deny(_)));
    }

    #[test]
    fn expired_override_falls_back_to_base() {
        use crate::hub_core::budget_overrides::OverrideScope;
        let g = governor_with_overrides(
            cfg(),
            &[record("a", Some("u"), 12.0)],
            &[ov(
                OverrideScope::Identity,
                "u",
                100.0,
                Some(Utc::now() - chrono::Duration::minutes(1)),
            )],
        );
        assert!(matches!(g.admit_turn("a", Some("u")), Admission::Deny(_)));
    }

    #[test]
    fn status_reports_spend_limits_and_overrides() {
        use crate::hub_core::budget_overrides::OverrideScope;
        let g = governor_with_overrides(
            cfg(),
            &[record("a", Some("u"), 5.0), record("b", Some("v"), 2.0)],
            &[ov(OverrideScope::Identity, "u", 100.0, None)],
        );
        let s = g
            .status(&["a".to_string(), "b".to_string()], None, true)
            .unwrap();
        assert!(s.enabled);
        assert_eq!(s.hub.spent_usd, 7.0);
        assert_eq!(s.hub.limit_usd, 100.0);
        assert_eq!(s.agents.len(), 2);
        assert_eq!(s.agents[0].key, "a", "sorted by spend");
        let u = s.identities.iter().find(|i| i.key == "u").unwrap();
        assert!(u.overridden);
        assert_eq!(u.limit_usd, 100.0);
        let v = s.identities.iter().find(|i| i.key == "v").unwrap();
        assert!(!v.overridden);
        assert_eq!(v.limit_usd, 10.0);
        assert_eq!(s.overrides.len(), 1);

        let own = g.status(&["a".to_string()], Some("v"), false).unwrap();
        assert_eq!(own.identities.len(), 1);
        assert_eq!(own.identities[0].key, "v");
        assert_eq!(own.identities[0].spent_usd, 2.0);
    }

    #[test]
    fn today_window_is_local_midnight_in_the_configured_tz() {
        for tz in [
            chrono_tz::UTC,
            chrono_tz::Asia::Tokyo,
            chrono_tz::US::Hawaii,
        ] {
            let g = CostGovernor::new(Arc::new(SqliteStore::in_memory().unwrap()), cfg(), tz);
            let (day, from, to) = g.today_window();
            assert_eq!(from.with_timezone(&tz).date_naive(), day);
            assert_eq!(
                from.with_timezone(&tz).time(),
                chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
            );
            assert!(from <= to);
            assert!(to - from <= chrono::Duration::hours(24) + chrono::Duration::minutes(1));
            assert_eq!(to.with_timezone(&tz).date_naive(), day);
        }
    }

    #[test]
    fn spend_recorded_now_counts_in_every_tz_window() {
        // A record stamped "now" must land inside today's window regardless
        // of the governor's timezone — the incident scope check depends on it.
        for tz in [
            chrono_tz::UTC,
            chrono_tz::Asia::Tokyo,
            chrono_tz::US::Hawaii,
        ] {
            let store = Arc::new(SqliteStore::in_memory().unwrap());
            store.record_cost(&record("a", Some("u"), 12.0)).unwrap();
            let g = CostGovernor::new(store, cfg(), tz);
            assert!(
                matches!(g.admit_turn("a", Some("u")), Admission::Deny(_)),
                "spend must be visible in tz {tz:?}"
            );
        }
    }
}
