//! How much of this computer's plans its own Claude Code and Codex report
//! used: the readings the desk passes to the hub. Who each CLI is signed in
//! as is read in [`crate::engine`].

use serde::Serialize;
use serde_json::Value;

/// Which of this computer's CLIs a reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalPlan {
    Claude,
    Codex,
}

/// The plan account a CLI on this computer is signed in to: the ids it is
/// known by, raw (the hub keys them), and the plan's name when it says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalAccount {
    pub ids: Vec<String>,
    pub plan: Option<String>,
}

/// Where the desk reports this computer's readings: the hub normalises and
/// keeps them.
pub trait PlanSink: Send + Sync {
    /// `payload` as `plan`'s CLI reported it: Claude Code's `rateLimits`,
    /// Codex's rate-limit snapshot.
    fn local(&self, plan: LocalPlan, payload: Value, account: LocalAccount);

    /// [`Self::local`], for a reading taken at `at` (one held until the
    /// CLI's sign-in was read keeps the time it came).
    fn local_at(
        &self,
        plan: LocalPlan,
        payload: Value,
        account: LocalAccount,
        _at: chrono::DateTime<chrono::Utc>,
    ) {
        self.local(plan, payload, account);
    }

    /// The windows `payload` says: how full each is and when it resets.
    /// Desk reads them to know when an account has hit its limit.
    fn windows(&self, _plan: LocalPlan, _payload: &Value) -> Vec<LimitWindow> {
        Vec::new()
    }

    /// The key readings of the account known by `ids` are kept under, as
    /// the Floor's plan cards group them.
    fn account_key(&self, _plan: LocalPlan, _ids: &[String]) -> Option<String> {
        None
    }

    /// What this computer reported as `account`'s from `taken.0` to
    /// `taken.1` (the last it reported, which may not have been written as
    /// it said nothing new) was another sign-in's: the reading kept from
    /// then is forgotten; a later one, someone else's, stands. `instead` (a reading of the
    /// account's own, as `plan`'s CLI reports one, taken at its time) is
    /// kept as any reading is: only over an older one. In order with every
    /// reading kept before it.
    fn forget_local(
        &self,
        _plan: LocalPlan,
        _account: LocalAccount,
        _taken: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
        _instead: Option<(Value, chrono::DateTime<chrono::Utc>)>,
    ) {
    }
}

/// One of a plan's windows as a CLI reported it.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    pub used_percent: f64,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Its length: 300 for the 5-hour window, 10 080 for the weekly one.
    pub minutes: u32,
}

impl LimitWindow {
    /// The window as it stands at `now`
    /// ([`workforce_common::usage::Window::as_of`]).
    pub fn as_of(&self, now: chrono::DateTime<chrono::Utc>) -> Self {
        workforce_common::usage::Window::from(self)
            .as_of(now)
            .into()
    }
}

impl From<&LimitWindow> for workforce_common::usage::Window {
    fn from(w: &LimitWindow) -> Self {
        Self {
            used_percent: w.used_percent,
            resets_at: w.resets_at,
            minutes: w.minutes,
        }
    }
}

impl From<workforce_common::usage::Window> for LimitWindow {
    fn from(w: workforce_common::usage::Window) -> Self {
        Self {
            used_percent: w.used_percent,
            resets_at: w.resets_at,
            minutes: w.minutes,
        }
    }
}

/// How a login stood when it was just read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    Room,
    Full,
    Refused,
    Unread,
}

/// What reading one login's plan found, as Check now shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCheck {
    pub kind: workforce_common::usage::PlanKind,
    pub name: String,
    pub state: CheckState,
    /// In plain words: "Work has room: 5-hour 12%, weekly 40%".
    pub said: String,
    pub windows: Vec<LimitWindow>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    /// Not read, as it stopped on a limit with no reset said: the person,
    /// warned that it may use extra usage, can have it read all the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_anyway: Option<AskAnyway>,
}

/// The login `POST /api/desk/accounts/check` reads on the person's yes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AskAnyway {
    /// The account; `null`, the CLI's own sign-in.
    pub account: Option<uuid::Uuid>,
}
