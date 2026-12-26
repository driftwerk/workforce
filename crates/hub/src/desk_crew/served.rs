//! The deciding side of a boss's crew call (remote bosses, RB2): a call
//! from a boss served from a grant (a boss on another hub, or the home's
//! own boss of a machine's sessions) is decided here, on the engine that
//! holds the session, by [`CrewHub::serve_crew`], whatever carried it. The
//! carriers come later (the relay, RB3; the uplink, RB5): nothing reaches
//! this yet but its tests.
//!
//! Every call goes through the same steps, in order, each refusal in plain
//! words (design §4.1):
//!
//! 1. it is recorded before anything is done, so one sent again is never
//!    acted on twice;
//! 2. the grant is live (not paused, stopped, expired or unreadable);
//! 3. the caller is the grant's boss, exactly;
//! 4. the tool is one served, and what it names is this engine's session in
//!    the grant (`members` or `born`), or it is "not ours";
//! 5. the never-list, at every level;
//! 6. the level: the grant's, never the caller's word, through the same
//!    gate a local overseer's calls go through, the boss named;
//! 7. what it may see ([`workforce_desk::sees`]), every string redacted
//!    whole and capped.
//!
//! At Act fully in force ([`CrewHub::served_full`]) what its sessions ask
//! doesn't come here: each request is decided by the boss's own decision
//! call, made on its hub ([`super::remote_decide`]), and `crew.approve` is
//! refused here.
//!
//! The boss here is a value the grant gives, `<hub>/<agent>`, never looked
//! up by its scope or as one of this hub's agents, so a local overseer of
//! the same group is never taken for it, nor it for one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::oversight::{Act, Full, Level, Oversight, Scope, TakeOn};
use workforce_desk::charge::Wheel;
use workforce_desk::crew::{By, ItemKind, Party, Turn};
use workforce_desk::grant::{self, BossRef, Grant};
use workforce_desk::grant_store::{Begun, CallRow};
use workforce_desk::model::{Engine, NewSession};
use workforce_desk::sees::{self, Part};

use super::actions::{Action, Gate, Target};
use super::conversing::cards::{self, MadeIn};
use super::watcher::reported;
use super::CrewHub;
use crate::boss::notices::remote::{self, Linked};

/// The reading tools served.
pub const SERVED_READ: [&str; 4] = [
    "crew.overview",
    "crew.activity",
    "crew.history",
    super::inside::NAME,
];
/// The acting tools served.
pub const SERVED_ACT: [&str; 10] = [
    "crew.nudge",
    "crew.escalate",
    "crew.approve",
    "crew.deny",
    "crew.stop",
    "crew.interrupt",
    "crew.resume",
    "crew.restart",
    "crew.start_session",
    "crew.release",
];
/// The acting tools served only to the home's own boss, on its relay: it
/// is the person's own Desk that holds the session's grant, and only the
/// person's own Desk carries their ask to close a session here.
pub const SERVED_RELAYED: [&str; 2] = ["crew.take_on", super::closing::TOOL];
/// The switch a grant and a relayed ceiling turn on for `take_on = "all"`.
pub const TAKE_ON_ALL: &str = "take_on_all";

/// The most sessions a served boss runs at once when its grant doesn't
/// say.
const PARALLEL: u32 = 2;

/// One crew call as its carrier brings it.
#[derive(Debug, Clone)]
pub struct ServedCall {
    pub tool: String,
    pub input: Value,
    /// Who asks: what the carrier proved (the link's boss).
    pub boss: BossRef,
    /// The boss link it came on, and the boss hub's id for the call: one
    /// call is acted on once.
    pub link_id: Option<String>,
    pub call_id: Option<String>,
    /// What the boss may do where it runs, when its carrier says (a local
    /// overseer's own level and switches, relayed): the call is decided at
    /// the lower of it and the grant's, never above either.
    pub ceiling: Option<Ceiling>,
    /// What its boss's word to a session carries in from outside, as its
    /// carrier says: the home's own boss's turn, relayed, says what it had
    /// read (none: nothing); a boss on another hub can't, and carries
    /// [`SERVED_UNSAID`].
    pub outside: Option<String>,
}

/// What a served boss's word is taken to carry in: its turn is on another
/// hub, which doesn't say what it had read.
pub const SERVED_UNSAID: &str = "a boss on another hub, whose turn Desk can't see";

/// The most of what a relayed boss's turn had read kept.
const READ_MOST: usize = 200;

/// How long closing many sessions here waits before it answers, well
/// within what Desk's courier carries a call for: those still closing go
/// on.
pub(super) const CLEANUP_ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(12);
/// What an answer says of the closes still going on once it is given.
const STILL_CLOSING: &str = "still_closing";

/// Runs `close` over `ids`, a few at once, apart from the call so none is
/// cut off with it, nor by the hub stopping while they settle, each
/// keeping what it came to as it ends; waits [`CLEANUP_ANSWERS_WITHIN`] at
/// most (a test's own wait, else), and says whether all ended.
async fn closing_apart<F, Fut>(ids: Vec<Uuid>, within: std::time::Duration, close: F) -> bool
where
    F: Fn(Uuid) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let settling = crate::shutdown::Settling::begin();
    let work = async move {
        let _settling = settling;
        futures::stream::iter(ids)
            .for_each_concurrent(super::conversing::CLOSING_AT_ONCE, close)
            .await;
    };
    match tokio::time::timeout(within, tokio::spawn(work)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "closes carried on apart from their call stopped");
            false
        }
        Err(_) => false,
    }
}

/// What the home's boss's turn had read, as a relayed call says it: one
/// short line, said as the home's.
pub fn relayed_read(read: &str) -> String {
    let read = workforce_desk::crew::one_line(read.trim(), READ_MOST);
    match read.is_empty() {
        true => "the home's boss's turn, which read outside content".into(),
        false => format!("{read}, read by the home's boss's turn"),
    }
}

/// Whether switch `k` of `act` is on: off unless said so.
fn switch_on(act: &Value, k: &str) -> bool {
    act.get(k).and_then(Value::as_bool).unwrap_or(false)
}

/// The switches `act` turns on, each off unless it says so.
pub fn act_of(act: &Value) -> Act {
    let on = |k: &str| switch_on(act, k);
    Act {
        nudge: on("nudge"),
        resume_restart: on("resume_restart"),
        read_only_approvals: on("read_only_approvals"),
        hand_out_work: on("hand_out_work"),
        interrupt: on("interrupt"),
        message_agents: on("message_agents"),
        message_terminal_sessions: on("message_terminal_sessions"),
        answer_sessions: on("answer_sessions"),
        hand_off: on("hand_off"),
        set_mode: on("set_mode"),
    }
}

/// The sessions `act` lets its boss take on itself: every one when it
/// says [`TAKE_ON_ALL`], else only those the person hands it.
pub fn take_on_of(act: &Value) -> TakeOn {
    match switch_on(act, TAKE_ON_ALL) {
        true => TakeOn::All,
        false => TakeOn::Handed,
    }
}

/// A boss's own level and switches, as its home holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    pub level: Level,
    pub act: Act,
    pub take_on: TakeOn,
}

impl Ceiling {
    /// The ceiling a relayed call says it is decided under: its level, and
    /// its switches with [`TAKE_ON_ALL`] among them.
    pub fn of(level: Level, act: &Value) -> Self {
        Self {
            level,
            act: act_of(act),
            take_on: take_on_of(act),
        }
    }

    /// Its switches as a relayed call carries them.
    pub fn relayed_act(&self) -> Value {
        let mut act = serde_json::to_value(self.act).unwrap_or_else(|e| {
            tracing::error!(error = %e, "a ceiling's switches couldn't be said: none go with it");
            json!({})
        });
        act[TAKE_ON_ALL] = json!(self.take_on == TakeOn::All);
        act
    }
}

fn rank(l: Level) -> u8 {
    match l {
        Level::Watch => 0,
        Level::Suggest => 1,
        Level::Act => 2,
        Level::Full => 3,
    }
}

/// `o` no higher than `c`: the lower level, and each switch on only where
/// both have it on.
pub fn narrowed(mut o: Oversight, c: &Ceiling) -> Oversight {
    if rank(c.level) < rank(o.level) {
        o.level = c.level;
    }
    let (a, b) = (&mut o.act, &c.act);
    a.nudge &= b.nudge;
    a.resume_restart &= b.resume_restart;
    a.read_only_approvals &= b.read_only_approvals;
    a.hand_out_work &= b.hand_out_work;
    a.interrupt &= b.interrupt;
    a.answer_sessions &= b.answer_sessions;
    a.message_agents &= b.message_agents;
    a.message_terminal_sessions &= b.message_terminal_sessions;
    a.hand_off &= b.hand_off;
    if c.take_on != TakeOn::All {
        o.work.take_on = TakeOn::Handed;
    }
    o
}

/// What became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServedStatus {
    Ok,
    /// Not done: it is the person's to decide.
    Suggested,
    Refused,
}

impl ServedStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Suggested => "suggested",
            Self::Refused => "refused",
        }
    }
}

/// The answer to a served call: already filtered, redacted and capped.
#[derive(Debug, Clone, Serialize)]
pub struct Served {
    pub status: ServedStatus,
    pub body: Value,
    /// Its row in `boss_calls`.
    pub audit: Option<Uuid>,
}

/// Why a call this engine doesn't serve is refused: what tells the home
/// its Desk here is older ([`super::relay::older`]).
pub(crate) fn not_served(tool: &str) -> String {
    format!("{tool} isn't served to a boss here.")
}

fn refused(why: impl Into<String>) -> (ServedStatus, Value) {
    (ServedStatus::Refused, json!({ "error": why.into() }))
}

/// How long the person's last input keeps a session theirs from its boss,
/// as a grant's `act` says it ([`Oversight::wake`]).
pub const HOLD_MINUTES: &str = "hold_minutes";
/// How long the person's last input keeps a session's questions theirs.
pub const ANSWER_AFTER_MINUTES: &str = "answer_after_minutes";

/// The minutes `act` says for `k`, within what a boss's own settings
/// allow; `default` when it says none it may.
fn minutes_of(act: &Value, k: &str, default: u32) -> u32 {
    let most = workforce_common::oversight::MAX_HOLD_MINUTES.unsigned_abs();
    act.get(k)
        .and_then(Value::as_u64)
        .filter(|m| (1..=most).contains(m))
        .map_or(default, |m| m as u32)
}

/// The daily budget `act` gives (`budget_usd_per_day`), in cents: an
/// amount in dollars above 0 and up to Act fully's most; none for anything
/// else.
pub fn budget_of(act: &Value) -> Option<u64> {
    let usd = act.get("budget_usd_per_day")?.as_f64()?;
    (usd.is_finite() && usd > 0.0 && usd <= workforce_common::oversight::MAX_FULL_BUDGET_USD)
        .then(|| ((usd * 100.0).round() as u64).max(1))
}

/// The oversight a grant gives its boss, and nothing else: its level, its
/// act switches (each one off unless the grant turns it on), sessions only
/// as handed or started, Act fully's repositories, and the daily budget it
/// gives ([`budget_of`]): with none, Act fully isn't in force for its boss
/// ([`super::fully_for`]). There is no field that
/// widens it beyond the grant's group: never Ungrouped for a boss on
/// another hub, never anywhere.
pub fn served_oversight(g: &Grant) -> Oversight {
    let on = |k: &str| switch_on(&g.act, k);
    let parallel = g
        .act
        .get("parallel")
        .and_then(Value::as_u64)
        .map_or(PARALLEL, |p| {
            p.clamp(1, workforce_common::oversight::MAX_PARALLEL as u64) as u32
        });
    let mut o = Oversight {
        enabled: true,
        scope: grant::scope_of_group(&g.group),
        level: match g.level {
            grant::Level::Watch => Level::Watch,
            grant::Level::Suggest => Level::Suggest,
            grant::Level::Act => Level::Act,
            grant::Level::Full => Level::Full,
        },
        act: Act {
            nudge: on("nudge"),
            resume_restart: on("resume_restart"),
            read_only_approvals: on("read_only_approvals"),
            hand_out_work: on("hand_out_work"),
            interrupt: on("interrupt"),
            answer_sessions: on("answer_sessions"),
            // Agents, other terminals' sessions and other engines are this
            // hub's person's own: never a served boss's.
            message_agents: false,
            message_terminal_sessions: false,
            hand_off: false,
            // A session's mode is this hub's person's to loosen.
            set_mode: false,
        },
        full: Full {
            repos: g.repos.clone(),
            // Act fully is in force only with a daily budget the grant
            // gives ([`super::fully_for`]).
            budget_cents_per_day: budget_of(&g.act),
            workflows: Vec::new(),
            // Never anywhere: a served boss ships only where it is granted.
            anywhere: false,
            budget_cleared_at: None,
        },
        ..Oversight::default()
    };
    // Only the home's own boss is let take on every session, by the switch
    // its home's grant carries.
    o.work.take_on = match g.boss {
        Some(BossRef::Local { .. }) => take_on_of(&g.act),
        _ => TakeOn::Handed,
    };
    o.work.parallel = parallel;
    o.work.engine = Engine::Claude.as_str().to_string();
    o.wake.hold_minutes = minutes_of(&g.act, HOLD_MINUTES, o.wake.hold_minutes);
    o.wake.answer_after_minutes =
        minutes_of(&g.act, ANSWER_AFTER_MINUTES, o.wake.answer_after_minutes);
    o
}

/// `i` as a boss served from `g` sees it: what it waits on, and what it
/// did last, said only as far as the grant shows a session's questions.
pub(super) fn seen_item(
    g: &Grant,
    mut i: workforce_desk::crew::Item,
) -> workforce_desk::crew::Item {
    if !sees::shows(g.sees, Part::Question) {
        i.detail = None;
        if let Some(a) = &mut i.approval {
            a.summary.clear();
        }
        if let Some(q) = &mut i.question {
            q.text.clear();
            q.options = None;
        }
    }
    i
}

/// Whether `folder`, said plainly, is inside one of `allowed` on this
/// computer: each read where it really leads, compared part by part, so
/// `/src/acme-evil` is not inside `/src/acme` and a link doesn't lead out.
pub fn folder_inside(folder: &str, allowed: &[String]) -> Option<std::path::PathBuf> {
    if !grant::canonical(folder) {
        return None;
    }
    let real = std::fs::canonicalize(folder).ok()?;
    allowed
        .iter()
        .any(|a| grant::canonical(a) && std::fs::canonicalize(a).is_ok_and(|a| real.starts_with(a)))
        .then_some(real)
}

/// What tells a served boss of `g` that session `view` waits on request
/// `p`: its words only where Sees shows its question, every secret hidden
/// whole before it is cut.
pub(crate) fn request_line(
    g: &Grant,
    view: &workforce_desk::model::SessionView,
    p: &workforce_desk::model::PendingApproval,
) -> String {
    let what = match (sees::shows(g.sees, Part::Question), p.detail.trim()) {
        (false, _) => String::new(),
        (true, "") => format!(": {}", p.tool),
        (true, detail) => format!(
            ": {}: {}",
            p.tool,
            workforce_desk::crew::clip(&crate::redact::hide_secrets(detail), 300)
        ),
    };
    let line = format!(
        "{} ({}) waits on a request{what} (approval_id {})",
        view.label(),
        view.id,
        p.id
    );
    sees::capped(&line, 2_000)
}

/// The `event` frame that says [`request_line`].
pub(super) fn request_frame(
    g: &Grant,
    view: &workforce_desk::model::SessionView,
    p: &workforce_desk::model::PendingApproval,
) -> Value {
    json!({
        "kind": "needs_you",
        "subject": view.id,
        "line": request_line(g, view, p),
        "at": chrono::Utc::now(),
        "hop": 0,
    })
}

/// The group rows of `g`'s sessions are stamped with: none for Ungrouped.
fn stamped_as(g: &Grant) -> Option<&str> {
    (g.group != workforce_desk::UNGROUPED).then_some(g.group.as_str())
}

/// Every string of `v`, secrets hidden whole and each capped: how many
/// were changed.
pub(super) fn cleaned(v: &mut Value) -> usize {
    match v {
        Value::String(s) => {
            let hidden = crate::redact::hide_secrets(s);
            let capped = sees::capped_result(&hidden);
            let changed = capped != *s;
            *s = capped;
            usize::from(changed)
        }
        Value::Array(a) => a.iter_mut().map(cleaned).sum(),
        Value::Object(o) => o.values_mut().map(cleaned).sum(),
        _ => 0,
    }
}

impl CrewHub {
    /// Decides `call` for `group`'s grant on this engine, as the module
    /// says, and records what came of it.
    pub async fn serve_crew(self: &Arc<Self>, call: ServedCall, group: &str) -> Served {
        let relayed = call.link_id.as_deref() == Some(super::relay::RELAY_LINK);
        let tool = SERVED_READ
            .iter()
            .chain(SERVED_ACT.iter())
            .chain(SERVED_RELAYED.iter().filter(|_| relayed))
            .find(|t| **t == call.tool)
            .copied();
        let row = CallRow {
            caller: format!("boss:{}", call.boss.party_id()),
            boss: Some(call.boss.key()),
            group: Some(group.to_string()),
            tool: tool.unwrap_or("crew.unknown"),
            input: {
                let mut i = call.input.clone();
                cleaned(&mut i);
                sees::capped(&i.to_string(), 2000)
            },
            input_hash: {
                use sha2::Digest;
                hex::encode(sha2::Sha256::digest(call.input.to_string().as_bytes()))
            },
            outcome: "pending",
            said: None,
            result: json!({}),
        };
        // A boss on another hub's every call carries its link and its id,
        // or a repeat of it couldn't be told from a new one.
        if matches!(call.boss, BossRef::Remote { .. })
            && (call.link_id.as_deref().is_none_or(str::is_empty)
                || call.call_id.as_deref().is_none_or(str::is_empty))
        {
            return Served {
                status: ServedStatus::Refused,
                body: json!({ "error": "A call from another hub needs its link and its id." }),
                audit: None,
            };
        }
        let store = self.desk.store();
        let begun = store
            .boss_call_begin(call.link_id.as_deref(), call.call_id.as_deref(), &row)
            .await;
        let audit = match begun {
            Ok(Begun::New(id)) => id,
            Ok(Begun::Again { boss, .. }) if boss.as_deref() != Some(call.boss.key().as_str()) => {
                // Another boss's call id: nothing of it is said.
                return Served {
                    status: ServedStatus::Refused,
                    body: json!({ "error": workforce_desk::scope::not_ours(None) }),
                    audit: None,
                };
            }
            Ok(Begun::Again { outcome, said, .. }) => {
                // Sent again: never acted on twice; what came of it, said.
                return Served {
                    status: match outcome.as_str() {
                        "ok" => ServedStatus::Ok,
                        "suggested" => ServedStatus::Suggested,
                        _ => ServedStatus::Refused,
                    },
                    body: json!({ "again": true, "said": said }),
                    audit: None,
                };
            }
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "a boss's call couldn't be recorded"
                );
                return Served {
                    status: ServedStatus::Refused,
                    body: json!({ "error": "This engine couldn't record the call, so it did nothing." }),
                    audit: None,
                };
            }
        };
        let (status, mut body) = match tool {
            None => refused(not_served(&call.tool)),
            Some(tool) => self.decide_served(tool, &call, group).await,
        };
        let changed = cleaned(&mut body);
        let size = body.to_string().len();
        let said = body
            .get("done")
            .or_else(|| body.get("suggested"))
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .map(|s| sees::capped(s, 500));
        if let Err(e) = store
            .boss_call_end(
                audit,
                status.as_str(),
                said.as_deref(),
                &json!({ "bytes": size, "redacted": changed }),
            )
            .await
        {
            tracing::warn!(
                error = format!("{e:#}"),
                "what came of a boss's call wasn't recorded"
            );
        }
        Served {
            status,
            body,
            audit: Some(audit),
        }
    }

    /// `call`, an allow or deny from a turn of the home's boss of `group`,
    /// as the decision call waiting here on its request takes it
    /// ([`CrewHub::relayed_decided_in_turn`]): none when none waits.
    fn decided_in_turn(
        &self,
        tool: &str,
        call: &ServedCall,
        group: &str,
    ) -> Option<(ServedStatus, Value)> {
        let approval = call.input["approval_id"].as_str()?.parse().ok()?;
        let reason = match reason_of(&call.input) {
            Ok(r) => r,
            Err(why) => return Some(refused(why)),
        };
        self.relayed_decided_in_turn(&call.boss, group, approval, tool == "crew.approve", reason)
    }

    async fn decide_served(
        self: &Arc<Self>,
        tool: &'static str,
        call: &ServedCall,
        group: &str,
    ) -> (ServedStatus, Value) {
        if group == super::relay::PERSONS_CLOSE {
            return self
                .served_persons_close(tool, call)
                .await
                .unwrap_or_else(refused);
        }
        if group == super::relay::FINISHED_CLOSE {
            return self
                .served_finished_close(tool, call)
                .await
                .unwrap_or_else(refused);
        }
        let grant = match self.desk.grant_live(group) {
            Ok(g) => g,
            Err(why) => return refused(why),
        };
        if !call.boss.servable() || grant.boss.as_ref() != Some(&call.boss) {
            return refused(workforce_desk::scope::not_ours(None));
        }
        let boss = call.boss.party_id();
        let o = match &call.ceiling {
            Some(c) => narrowed(served_oversight(&grant), c),
            None => served_oversight(&grant),
        };
        // One boss per group: a local overseer of it means no grant's boss
        // is served here.
        if self.overseer_for(&o.scope).is_some() {
            return refused(format!(
                "{} already has a boss here, so no other is served for it.",
                grant.name
            ));
        }
        // At Act fully each request of its sessions is decided by its own
        // decision call, at once ([`super::decide`]): one of its turns at
        // home answers the call waiting on it, never besides it, where Desk
        // wouldn't judge it.
        if matches!(tool, "crew.approve" | "crew.deny") && self.desk.boss_unbound(&boss) {
            match self.decided_in_turn(tool, call, group) {
                Some(decided) => return decided,
                None if tool == "crew.approve" => {
                    return refused(
                        "At Act fully each request is decided by your decision call the moment \
                         it is asked, so it isn't approved from here.",
                    )
                }
                None => {}
            }
        }
        let result = if SERVED_READ.contains(&tool) {
            self.served_read(tool, &call.input, &grant, &boss)
                .await
                .map(|v| (ServedStatus::Ok, v))
        } else {
            self.served_act(
                tool,
                &call.input,
                &grant,
                &o,
                &boss,
                call.link_id.as_deref(),
                call.outside.clone(),
            )
            .await
        };
        // The boss answered a request itself: its ask to the person is
        // closed.
        if matches!(result, Ok((ServedStatus::Ok, _)))
            && matches!(tool, "crew.approve" | "crew.deny")
        {
            if let Some(approval) = call.input["approval_id"]
                .as_str()
                .and_then(|a| a.parse::<Uuid>().ok())
            {
                self.answered_by_boss(call.link_id.as_deref(), approval)
                    .await;
            }
        }
        result.unwrap_or_else(refused)
    }

    /// What `event` tells `boss`, the remote boss of `group` a link is for,
    /// as a wake-up (an uplink's `event` frame), or nothing: only while
    /// `group`'s grant is live and its boss is that very boss (as a call is
    /// served, [`Self::serve_crew`]); only a turn's end, a question, a failure
    /// or a limit of one of the grant's own sessions, had while it was in the
    /// grant's group; never what the boss itself or the person did, nor past
    /// the hand-off limit. Its words only when the grant's Sees shows them
    /// (`crew.activity`'s rule), and never a terminal.
    pub(crate) fn served_event(
        &self,
        group: &str,
        boss: &BossRef,
        event: &workforce_desk::crew::Event,
    ) -> Option<Value> {
        self.serving(group, boss)
            .and_then(|g| self.grant_event(&g, event))
    }

    /// `group`'s live grant, while it serves `boss`, a boss on another hub,
    /// here ([`Self::serves_remote`]).
    pub(crate) fn serving(&self, group: &str, boss: &BossRef) -> Option<Grant> {
        self.desk
            .grant_live(group)
            .ok()
            .filter(|g| self.serves_remote(g, boss))
    }

    /// Whether session `id`, its rows stamped with `group`, is one of
    /// `g`'s.
    pub(crate) fn in_served(&self, g: &Grant, id: Uuid, group: Option<&str>) -> bool {
        self.in_grant(g, id) && group == stamped_as(g)
    }

    /// What `event` tells the boss of `g` ([`Self::served_event`]), its
    /// boss served: the frame, or nothing.
    pub(super) fn grant_event(
        &self,
        g: &Grant,
        event: &workforce_desk::crew::Event,
    ) -> Option<Value> {
        use workforce_desk::crew::{Kind, PartyKind};
        if matches!(event.actor.kind, PartyKind::Manager | PartyKind::You)
            || event.hop >= i16::from(workforce_core::desk::MAX_HOPS)
        {
            return None;
        }
        // A request a session waits on reaches the boss by what is open
        // ([`Self::owed_remote`]), not by the event that raised it.
        if event.kind == Kind::NeedsYou && event.approval_id.is_some() {
            return None;
        }
        if !matches!(
            event.kind,
            Kind::Finished | Kind::Question | Kind::NeedsYou | Kind::Failed | Kind::Limit
        ) {
            return None;
        }
        let subject = event.subject.as_ref()?;
        let id: Uuid = subject.id.parse().ok()?;
        if !self.in_served(g, id, event.group.as_deref()) {
            return None;
        }
        let words = sees::shows(g.sees, Part::Words);
        let line = match words {
            true => format!(
                "{} {} ({}): {}{}",
                subject.name,
                event.kind.as_str(),
                subject.id,
                event.text,
                event
                    .reason
                    .as_deref()
                    .map(|r| format!(" — {r}"))
                    .unwrap_or_default()
            ),
            false => format!("{} {} ({})", subject.name, event.kind.as_str(), subject.id),
        };
        Some(json!({
            "kind": event.kind.as_str(),
            "subject": subject.id,
            "line": sees::capped(&line, 2_000),
            "at": event.at,
            "hop": event.hop,
        }))
    }

    /// Marks `bosses` (each `<hub>/<agent>`) connected while the guard
    /// lives: an uplink carries their links.
    pub(crate) fn remote_up(self: &Arc<Self>, bosses: Vec<String>) -> RemoteUp {
        {
            let mut up = self.remote_up.lock();
            for b in &bosses {
                *up.entry(b.clone()).or_default() += 1;
            }
        }
        RemoteUp {
            crew: Arc::clone(self),
            bosses,
        }
    }

    /// Why each remote boss won't answer what the sessions it runs here
    /// ask, by its `<hub>/<agent>`, as the badge says: its grant doesn't
    /// serve it now, a local overseer of the group is its boss here, it
    /// only watches or suggests, Desk's breaker holds it, or no uplink
    /// carries its link. A boss left out answers. `local` are the scopes
    /// of this hub's own overseers now.
    pub(crate) fn remote_unanswering(&self, local: &[Scope]) -> Vec<(String, String)> {
        let mut why: Vec<(String, String)> = Vec::new();
        for (g, not_live) in self.desk.grants_bossed() {
            let Some(boss @ BossRef::Remote { .. }) = g.boss.as_ref() else {
                continue;
            };
            let party = boss.party_id();
            if why.iter().any(|(b, _)| *b == party) {
                continue;
            }
            let name = boss_name(&g);
            let o = served_oversight(&g);
            let reason = if let Some(not_live) = not_live {
                not_live
            } else if !boss.servable() || local.contains(&o.scope) {
                format!("{name} isn't {}'s boss here.", g.name)
            } else if o.level == Level::Watch {
                format!("{name} only watches.")
            } else if o.level == Level::Suggest {
                format!("{name} only suggests: you decide.")
            } else if let Some(held) = self.desk.agent_held_why(&party) {
                format!("{name} is {held}.")
            } else if self.remote_up.lock().get(&party).copied().unwrap_or(0) == 0 {
                format!("{name} isn't connected, so this is yours.")
            } else {
                continue;
            };
            why.push((party, reason));
        }
        why
    }

    /// Whether `boss` is the remote boss served for `g` here now: the
    /// grant's own boss, and no local overseer of the group (one boss per
    /// group, as a call is decided, [`Self::serve_crew`]).
    pub(super) fn serves_remote(&self, g: &Grant, boss: &BossRef) -> bool {
        matches!(boss, BossRef::Remote { .. })
            && boss.servable()
            && g.boss.as_ref() == Some(boss)
            && self.overseer_for(&served_oversight(g).scope).is_none()
    }

    /// Whether `boss` is the boss relayed from the home served for `g` here
    /// now, at Act fully as far as its home goes: the grant's own boss, no
    /// local overseer of the group, and the home said lately that Act
    /// fully is in force for it there ([`super::relayed_decide`]).
    pub(super) fn serves_relayed(&self, g: &Grant, boss: &BossRef) -> bool {
        matches!(boss, BossRef::Local { .. })
            && g.boss.as_ref() == Some(boss)
            && self.overseer_for(&served_oversight(g).scope).is_none()
            && self.home_holds_full(&boss.party_id(), &g.group)
    }

    /// Whether `boss` is served for `g` here and may act fully on it: a
    /// remote boss ([`Self::serves_remote`]), or one relayed from the home
    /// while its home holds it ([`Self::serves_relayed`]).
    fn serves_fully(&self, g: &Grant, boss: &BossRef) -> bool {
        self.serves_remote(g, boss) || self.serves_relayed(g, boss)
    }

    /// The requests `boss`, the remote boss of `group`, owes an answer to
    /// and hasn't been given yet, as `event` frames: in each of the grant's
    /// sessions it runs and has the wheel of, at a level that does more
    /// than watch, the front request Desk can answer, while the boss isn't
    /// held by Desk's breaker. As a local boss's ([`Self::owed_asks`]):
    /// each is given once, `offered` keeping the ones given only while
    /// they are still open, so one raised while the person drove the
    /// session, one that became answerable later, and one open when the
    /// link connected all reach it. A session's words only where Sees
    /// shows its question. Each comes with the request it gives.
    pub(crate) fn owed_remote(
        &self,
        group: &str,
        boss: &BossRef,
        offered: &mut HashMap<(Uuid, String), Offered>,
    ) -> Vec<(Uuid, Value)> {
        self.owed_remote_as(group, boss, offered, request_frame)
    }

    /// [`Self::owed_remote`], each request told as `tell` puts it.
    pub(crate) fn owed_remote_as<T>(
        &self,
        group: &str,
        boss: &BossRef,
        offered: &mut HashMap<(Uuid, String), Offered>,
        tell: impl Fn(
            &Grant,
            &workforce_desk::model::SessionView,
            &workforce_desk::model::PendingApproval,
        ) -> T,
    ) -> Vec<(Uuid, T)> {
        let Ok(g) = self.desk.grant_live(group) else {
            offered.clear();
            return Vec::new();
        };
        if !self.serves_remote(&g, boss) || served_oversight(&g).level == Level::Watch {
            offered.clear();
            return Vec::new();
        }
        let party = boss.party_id();
        if self.desk.agent_held(&party).is_some() {
            return Vec::new();
        }
        let mut open = HashSet::new();
        let mut owed = Vec::new();
        for c in self.desk.charges() {
            if c.boss != party || !self.in_grant(&g, c.session) {
                continue;
            }
            let Ok(view) = self.desk.view(c.session) else {
                continue;
            };
            let Some(p) = view.pending.as_ref() else {
                continue;
            };
            open.insert(p.id);
            let given = (p.id, party.clone());
            if let Some(o) = offered.get_mut(&given) {
                // Given, and still open past [`LEFT_AFTER`] while the boss
                // has it: whatever became of it on the boss's hub, it is
                // the person's now, as a local boss's work turn leaves it.
                // Not once the boss acts fully: its decision call has it
                // ([`super::decide`]), and decides it again until it can't.
                if !o.left
                    && o.at.elapsed() >= LEFT_AFTER
                    && c.wheel == Wheel::Boss
                    && !self.desk.boss_unbound(&party)
                {
                    o.left = true;
                    tracing::info!(session = %c.session, approval = %p.id, "a remote boss left a request open: it is the person's");
                    self.desk.leave_to_person(c.session, p.id);
                }
                continue;
            }
            if !p.answerable || p.request.is_none() || c.wheel != Wheel::Boss {
                continue;
            }
            // At Act fully its own decision call has it ([`super::decide`]):
            // no turn of the boss is woken for it as well.
            if self.desk.boss_unbound(&party) {
                continue;
            }
            offered.insert(
                given,
                Offered {
                    at: std::time::Instant::now(),
                    left: false,
                },
            );
            owed.push((p.id, tell(&g, &view, p)));
        }
        offered.retain(|(id, _), _| open.contains(id));
        owed
    }

    /// Where `boss`, a boss on another hub served from a grant here
    /// (`<hub>/<agent>`), acts fully now, judged afresh each time it is
    /// asked from its live grants as they are then: only while every grant
    /// that names it serves it ([`Self::serves_remote`]), shows it what its
    /// sessions ask and their replies (Sees: replies or everything), and
    /// puts it at Act fully in force, by the one check every boss goes
    /// through ([`Self::unbound_given`]: the level, and a daily budget not
    /// spent). Otherwise none: it acts within Desk.
    ///
    /// Unbound, each request of a session it runs is its to decide, by one
    /// decision call on its own hub ([`super::remote_decide`]); nothing is
    /// allowed for it by default. It names no repository or workflow to
    /// ship in, so Desk judges nothing safe on its account that it wouldn't
    /// for any served boss: the rest is asked, and decided.
    ///
    /// A boss relayed from the home (the home's own boss of a machine's
    /// sessions) is judged the same, and only while its home said lately
    /// that Act fully is in force for it there: its decisions go back by
    /// the relay ([`super::relayed_decide`]).
    pub(crate) fn served_full(&self, boss: &str) -> Option<workforce_desk::charge::FullGrant> {
        if !grant::is_served(boss) {
            return None;
        }
        let mut any = false;
        for (g, not_live) in self.desk.grants_bossed() {
            let Some(b) = g.boss.as_ref().filter(|b| b.party_id() == boss) else {
                continue;
            };
            if not_live.is_some() {
                continue;
            }
            let o = served_oversight(&g);
            if !self.serves_fully(&g, b)
                || !sees::shows(g.sees, Part::Question)
                || !sees::shows(g.sees, Part::Reply)
                || !self.unbound_given(boss, &o)
            {
                return None;
            }
            any = true;
        }
        any.then(|| workforce_desk::charge::FullGrant {
            repos: Vec::new(),
            workflows: Vec::new(),
            anywhere: false,
            unbound: true,
            group: None,
        })
    }

    /// The live grant here that serves `boss` (`<hub>/<agent>`, or
    /// `home/<agent>` while its home holds it at Act fully) and holds
    /// session `id`: what a decision of its on `id` is judged by.
    pub(crate) fn served_grant_of(&self, boss: &str, id: Uuid) -> Option<Grant> {
        self.desk
            .grants_bossed()
            .into_iter()
            .filter(|(_, not_live)| not_live.is_none())
            .map(|(g, _)| g)
            .find(|g| {
                g.boss
                    .as_ref()
                    .is_some_and(|b| b.party_id() == boss && self.serves_fully(g, b))
                    && self.in_grant(g, id)
            })
    }

    /// Reads the real money the sessions of `boss`'s live grants at Act
    /// fully with a budget spent today here (calls a key paid for, never
    /// the person's plans), for [`Self::fully`]: one that can't be read
    /// leaves none, so Act fully waits.
    pub(crate) async fn read_served_spent(&self, boss: &str) {
        // A boss relayed from the home counts one budget with its home: only
        // from the home's fresh word ([`super::shared_budget`]).
        if super::relayed_decide::relayed_party(boss) {
            self.spent_today.lock().remove(boss);
            self.refresh_relayed_spent(boss).await;
            return;
        }
        let read = self.served_spent_read(boss).await;
        self.keep_served_spent(boss, read);
    }

    /// Reads what [`Self::read_served_spent`] keeps, with its place in the
    /// order of reads ([`super::SpentOrder`]): none when it can't be read,
    /// or no live grant of `boss`'s has a budget to count.
    pub(crate) async fn served_spent_read(&self, boss: &str) -> (u64, Option<f64>) {
        let n = self.spent_order.lock().begin();
        let now = chrono::Utc::now();
        let midnight = self
            .desk
            .period_start(workforce_desk::ledger::Period::Day, now);
        let mut total = None;
        for (g, not_live) in self.desk.grants_bossed() {
            if not_live.is_some() || g.boss.as_ref().map(BossRef::party_id).as_deref() != Some(boss)
            {
                continue;
            }
            let o = served_oversight(&g);
            if o.level != Level::Full || o.full.budget_cents_per_day.is_none() {
                continue;
            }
            let filter = workforce_desk::ledger_store::Filter {
                seen: Some(self.desk.seen_by(&o.scope)),
                ..Default::default()
            };
            match self.desk.billed_usd(midnight, now, &filter).await {
                Ok(usd) => total = Some(total.unwrap_or(0.0) + usd),
                Err(e) => {
                    tracing::warn!(%boss, error = %e, "couldn't read a served boss's spend today; Act fully waits until it can");
                    return (n, None);
                }
            }
        }
        (n, total)
    }

    /// Keeps what `boss`'s read `n` found, unless one begun after it was
    /// kept already: an older one would undo what that one counted.
    pub(crate) fn keep_served_spent(&self, boss: &str, (n, usd): (u64, Option<f64>)) {
        let mut order = self.spent_order.lock();
        let last = order.served.entry(boss.to_string()).or_default();
        if !super::SpentOrder::latest(last, n) {
            return;
        }
        let mut today = self.spent_today.lock();
        match usd {
            Some(usd) => today.insert(boss.to_string(), usd),
            None => today.remove(boss),
        };
    }

    /// The live grant of session `id`'s group here, at any level, when
    /// `boss` is its boss and it holds `id`.
    pub(super) fn live_grant_of(&self, boss: &str, id: Uuid) -> Option<Grant> {
        let view = self.desk.view(id).ok()?;
        let group = view
            .group
            .as_ref()
            .map_or(workforce_desk::UNGROUPED, |g| g.id.as_str());
        self.desk.grant_live(group).ok().filter(|g| {
            g.boss.as_ref().is_some_and(|b| b.party_id() == boss) && self.in_grant(g, id)
        })
    }

    /// Whether `id` is one of this engine's sessions in `g`.
    pub(super) fn in_grant(&self, g: &Grant, id: Uuid) -> bool {
        (g.members.contains(&id) || g.born.contains(&id)) && self.desk.view(id).is_ok()
    }

    pub(super) fn not_in_grant(&self, g: &Grant) -> String {
        workforce_desk::scope::not_ours(Some(&g.name))
    }

    async fn served_read(
        &self,
        tool: &str,
        input: &Value,
        g: &Grant,
        boss: &str,
    ) -> Result<Value, String> {
        let internal = |e: eyre::Report| {
            tracing::warn!(error = %e, "a served crew reading failed");
            "This engine couldn't read its sessions just now.".to_string()
        };
        // Everything is read, then only the grant's own sessions kept: the
        // grant, not this engine's sidebar, says what is the boss's.
        let shows = |p| sees::shows(g.sees, p);
        match tool {
            "crew.overview" => {
                let o = self
                    .desk
                    .overview_for(self, None, None)
                    .await
                    .map_err(internal)?;
                let rows: Vec<Value> = o
                    .items
                    .into_iter()
                    .filter(|i| i.kind == ItemKind::Session)
                    .filter(|i| i.id.parse().is_ok_and(|id| self.in_grant(g, id)))
                    .map(|i| {
                        let i = seen_item(g, i);
                        let runs = i.id.parse().is_ok_and(|id| self.runs(id, boss));
                        let mut row = json!({
                            "id": i.id, "name": i.name, "cwd": i.cwd,
                            "engine": i.engine.map(|e| e.as_str()),
                            "state": i.state, "task": i.task, "since": i.since,
                            "you_run_it": runs,
                            "asks": i.approval.is_some() || i.question.is_some(),
                        });
                        if sees::shows(g.sees, Part::Question) {
                            row["detail"] = json!(i.detail);
                            row["approval"] =
                                json!(i.approval.as_ref().map(|a| (&a.id, &a.summary)));
                            row["question"] = json!(i.question.as_ref().map(|q| &q.text));
                        }
                        row
                    })
                    .collect();
                Ok(json!({
                    "sessions": reported(&Value::Array(rows).to_string(), "the group's sessions here"),
                    "slots": {
                        "busy": self.desk.charges_busy(boss),
                        "parallel": served_oversight(g).work.parallel,
                    },
                }))
            }
            "crew.activity" => {
                let limit = input["limit"].as_i64().unwrap_or(30).clamp(1, 100);
                let since = chrono::Utc::now() - chrono::Duration::days(7);
                let page = self
                    .desk
                    .store()
                    .events_since(since, &[], limit * 4, None)
                    .await
                    .map_err(internal)?;
                let lines: Vec<String> = page
                    .iter()
                    // About one of the grant's sessions, and written while it
                    // was in the grant's group: what it did in another group
                    // before it came stays that group's.
                    .filter(|e| {
                        e.subject
                            .as_ref()
                            .and_then(|s| s.id.parse().ok())
                            .is_some_and(|id| self.in_grant(g, id))
                            && e.group.as_deref() == stamped_as(g)
                    })
                    .take(limit as usize)
                    .map(|e| {
                        let about = e
                            .subject
                            .as_ref()
                            .map(|s| format!(" (about {} {})", s.name, s.id))
                            .unwrap_or_default();
                        match shows(Part::Words) {
                            true => format!(
                                "{} {} {} {}{}{}",
                                e.at.to_rfc3339(),
                                e.kind.as_str(),
                                e.actor.name,
                                e.text,
                                about,
                                e.reason
                                    .as_deref()
                                    .map(|r| format!(" — {r}"))
                                    .unwrap_or_default()
                            ),
                            false => format!(
                                "{} {} {}{about}",
                                e.at.to_rfc3339(),
                                e.kind.as_str(),
                                e.actor.name
                            ),
                        }
                    })
                    .collect();
                Ok(json!({ "events": reported(&lines.join("\n"), "the group's activity here") }))
            }
            "crew.history" => {
                if let Some(message) = input["message_id"].as_str() {
                    return super::tools::line_message_read(self, message, |s| {
                        match self.in_grant(g, s) {
                            true => Ok(()),
                            false => Err(self.not_in_grant(g)),
                        }
                    })
                    .await;
                }
                let id: Uuid = input["session_id"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or("Say which session, by its id from crew.overview.")?;
                if !self.in_grant(g, id) {
                    return Err(self.not_in_grant(g));
                }
                let v = self.desk.view(id).map_err(|_| self.not_in_grant(g))?;
                let mut said = json!({
                    "name": v.label(), "goal": v.goal, "cwd": v.cwd, "state": v.state,
                });
                if shows(Part::Reply) {
                    let (from, turn) = super::tools::reply_asked(input);
                    said["last_prompt"] = json!(v.last_prompt);
                    said["last_reply"] = json!(self.desk.reply_read(&v, from, turn.as_deref()));
                }
                if shows(Part::Question) {
                    said["pending"] = json!(v.pending);
                }
                if shows(Part::Terminal) {
                    said["terminal"] = json!(self
                        .desk
                        .terminal_text(id, sees::MAX_CHARS)
                        .ok()
                        .map(|t| sees::last_rows(&t)));
                }
                Ok(json!({ "session": reported(&said.to_string(), "the session") }))
            }
            super::inside::NAME => self.served_inside(input, g).await,
            _ => Err("not a reading tool".into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn served_act(
        self: &Arc<Self>,
        tool: &'static str,
        input: &Value,
        g: &Grant,
        o: &Oversight,
        boss: &str,
        link: Option<&str>,
        outside: Option<String>,
    ) -> Result<(ServedStatus, Value), String> {
        // Only the home sets a cleanup's marks, judged there; a boss served
        // from its own hub never does.
        let input = match link == Some(super::relay::RELAY_LINK) {
            true => input.clone(),
            false => super::assignments::without_desks_marks(input),
        };
        match super::conversing::cleans_up(tool, &input) {
            true => Box::pin(self.served_cleanup(&input, g, o, boss, link, outside)).await,
            false => Box::pin(self.served_one(tool, &input, g, o, boss, link, outside)).await,
        }
    }

    /// [`Self::served_act`] of a call that names what it acts on.
    #[allow(clippy::too_many_arguments)]
    async fn served_one(
        self: &Arc<Self>,
        tool: &'static str,
        input: &Value,
        g: &Grant,
        o: &Oversight,
        boss: &str,
        link: Option<&str>,
        outside: Option<String>,
    ) -> Result<(ServedStatus, Value), String> {
        let mut order = super::assignments::Order::of(input);
        // A call the home relayed is kept as an assignment at the home; one
        // of a boss served from its own hub, here.
        order.unrecorded = link == Some(super::relay::RELAY_LINK);
        let reason = reason_of(input)?;
        let mut kept = input.clone();
        if let Some(o) = kept.as_object_mut() {
            o.remove("ticket_id");
        }
        let action = Action::parse(tool, &kept)?;
        // What it names is this engine's session in the grant, or nothing
        // is said of it.
        match &action {
            Action::Nudge {
                to: Target::Agent(_),
                ..
            } => return Err("A boss on another hub messages sessions only.".into()),
            Action::Escalate { message, .. } => {
                let asked_by = self
                    .desk
                    .store()
                    .line_message(*message)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|m| m.from.id.parse::<Uuid>().ok());
                if !asked_by.is_some_and(|s| self.in_grant(g, s)) {
                    return Err(self.not_in_grant(g));
                }
            }
            Action::StartSession { .. } | Action::Release { .. } => {}
            Action::TakeOn { session } if !self.in_grant(g, *session) => {
                return Err(self.not_in_grant(g));
            }
            Action::TakeOn { .. } => {}
            other => {
                let s = Self::session_of(other).ok_or("That isn't served to a boss here.")?;
                if !self.in_grant(g, s) {
                    return Err(self.not_in_grant(g));
                }
            }
        }
        if let Action::Nudge {
            reply_to: Some(ask),
            ..
        } = &action
        {
            let of = self
                .desk
                .store()
                .line_message(*ask)
                .await
                .ok()
                .flatten()
                .and_then(|m| m.from.id.parse::<Uuid>().ok());
            if !of.is_some_and(|s| self.in_grant(g, s)) {
                return Err(self.not_in_grant(g));
            }
        }
        if let Action::Release { session, .. } = &action {
            if !self.in_grant(g, *session) || !self.runs(*session, boss) {
                return Err("You don't run that session.".into());
            }
        }
        // A reply to what is no question is gated as the message it is.
        let action = self.as_sent(&action).await?;
        self.know_question(&action).await;
        // A session the person took back: not done, nor suggested.
        if let Some(why) = self.left_alone(&action) {
            return Err(why);
        }
        // The person's ask to close one is theirs, whoever runs it: it is
        // neither taken for the boss first nor left to them.
        let asked_close = matches!(action, Action::Close { asked: true, .. });
        // A session of a plan the person approved is its boss's: taken for
        // it first, as Desk would as its grant settles.
        let named = match &action {
            Action::TakeOn { session } => Some(*session),
            other => Self::session_of(other),
        };
        if let Some(s) =
            named.filter(|s| o.level != Level::Watch && !asked_close && !self.runs(*s, boss))
        {
            self.desk
                .plan_take(s, true)
                .await
                .map_err(super::actions::board_plain)?;
        }
        if let Action::TakeOn { session } = &action {
            if self.runs(*session, boss) {
                return Ok((
                    ServedStatus::Ok,
                    json!({ "done": format!("You run {}.", self.session_name(*session)) }),
                ));
            }
        }
        // A session it may never start here isn't the person's to start
        // for it either.
        let launch = match &action {
            Action::StartSession { .. } => Some(self.served_launch(&action, g)?),
            _ => None,
        };
        // What it says to a session carries in what its carrier says its
        // turn had read.
        let by = served_by(boss, &boss_name(g), reason, outside);
        let left = Left {
            tool,
            input: &kept,
            action: &action,
            by: &by,
            grant: g,
            link,
        };
        // What no boss does, at every level, before the level is looked at.
        if let Some(n) = self.never_said(&action) {
            if o.level == Level::Watch {
                return Err("You only watch: tell the person what you would do instead.".into());
            }
            return Ok(self
                .served_suggestion(
                    &left,
                    &format!(
                        "it {}; that is always the person's, at every level",
                        n.why()
                    ),
                )
                .await);
        }
        // A boss on another hub acts only on the sessions it runs; on any
        // other, what it would do is the person's.
        if let Some(s) = Self::session_of(&action).filter(|_| !asked_close) {
            if !self.runs(s, boss) {
                if o.level == Level::Watch {
                    return Err("You only watch: tell the person what you would do instead.".into());
                }
                return Ok(self
                    .served_suggestion(&left, "you don't run this session; the person decides it")
                    .await);
            }
        }
        match self.gate_as(&action, o, Some(boss), true) {
            Gate::No(why) => Err(why.into_owned()),
            Gate::Refuse => {
                Err("You only watch the crew: tell the person what you would do instead.".into())
            }
            Gate::Suggest(why) => Ok(self.served_suggestion(&left, &why).await),
            Gate::Run => {
                let done = match launch {
                    // Recorded as any order (its goal, its declared job),
                    // with the session it started.
                    Some(launch) => {
                        let reserved =
                            match Box::pin(self.assign_before(&action, &by, &order)).await? {
                                super::assignments::Before::Send(r) => Some(r),
                                super::assignments::Before::Not => None,
                                super::assignments::Before::Held(said) => {
                                    return Ok((ServedStatus::Ok, json!({ "done": said })))
                                }
                            };
                        let who = by.clone();
                        let started = self.served_start(launch, g, o, boss, by).await;
                        if let Some(r) = &reserved {
                            let id = started.as_ref().ok().map(|(_, id)| *id);
                            Box::pin(self.assign_after(r, &who, None, id, started.is_ok())).await;
                        }
                        started?.0
                    }
                    None => Box::pin(self.perform_with(&action, by, &order)).await?,
                };
                Ok((ServedStatus::Ok, json!({ "done": done })))
            }
        }
    }

    /// The person's close of one of this engine's sessions, carried by
    /// their own Desk's relay under [`super::relay::PERSONS_CLOSE`] once its
    /// boss there was given their words: it closes as their End does,
    /// whatever grant holds it, or none, at every level; naming none, every
    /// session here at rest does ([`Self::served_persons_cleanup`]).
    /// Nothing else goes this way.
    async fn served_persons_close(
        self: &Arc<Self>,
        tool: &'static str,
        call: &ServedCall,
    ) -> Result<(ServedStatus, Value), String> {
        let relayed = call.link_id.as_deref() == Some(super::relay::RELAY_LINK)
            && matches!(call.boss, BossRef::Local { .. });
        if !relayed || tool != super::closing::TOOL {
            return Err(workforce_desk::scope::not_ours(None));
        }
        let boss = call.boss.party_id();
        let by = served_by(
            &boss,
            &named_boss(&call.boss),
            reason_of(&call.input)?,
            call.outside.clone(),
        );
        let order = super::assignments::Order {
            unrecorded: true,
            ..super::assignments::Order::of(&call.input)
        };
        if super::conversing::cleans_up(tool, &call.input) {
            if !call.input["person_asked"].as_bool().unwrap_or(false) {
                return Err(workforce_desk::scope::not_ours(None));
            }
            return Ok(self.served_persons_cleanup(&boss, &by, &order).await);
        }
        let action = Action::parse(tool, &call.input)?;
        let Action::Close {
            session,
            asked: true,
        } = action
        else {
            return Err(workforce_desk::scope::not_ours(None));
        };
        self.desk
            .view(session)
            .map_err(|_| workforce_desk::scope::not_ours(None))?;
        let done = Box::pin(self.perform_with(&action, by, &order)).await?;
        Ok((ServedStatus::Ok, json!({ "done": done })))
    }

    /// The person's cleanup with no names, carried under
    /// [`super::relay::PERSONS_CLOSE`]: every session here at rest, whoever
    /// started it ([`CrewHub::cleanup_of`]), closed and removed as their
    /// close of each is, those mid-turn once their turn ends
    /// ([`Self::cleanup_answer`]).
    async fn served_persons_cleanup(
        self: &Arc<Self>,
        boss: &str,
        by: &By,
        order: &super::assignments::Order,
    ) -> (ServedStatus, Value) {
        let super::close_asked::Cleanup { close, left } =
            self.cleanup_of(boss, &super::close_asked::Reach::All).await;
        let order = Arc::new(super::assignments::Order {
            whole_turn: true,
            ..order.clone()
        });
        let (crew, by) = (Arc::clone(self), by.clone());
        let said = self
            .cleanup_answer(close, &left, move |session| {
                let (crew, by, order) = (Arc::clone(&crew), by.clone(), Arc::clone(&order));
                async move {
                    let close = Action::Close {
                        session,
                        asked: true,
                    };
                    Box::pin(crew.perform_with(&close, by, &order))
                        .await
                        .map(Value::from)
                        .map_err(Value::from)
                }
            })
            .await;
        (ServedStatus::Ok, said)
    }

    /// What a cleanup on this engine comes to, as the home's boss is told
    /// ([`CrewHub::cleared`]): `close` run over `ids` apart from the call
    /// ([`closing_apart`]), what it `left` open with why, and `closing`
    /// naming those it closed or will, for the home to look at again
    /// ([`CrewHub::follow_machine_close`]). What hasn't closed within
    /// [`CLEANUP_ANSWERS_WITHIN`] goes on, and is said to be still closing.
    async fn cleanup_answer<F, Fut>(
        &self,
        ids: Vec<Uuid>,
        left: &[(Uuid, &'static str)],
        close: F,
    ) -> Value
    where
        F: Fn(Uuid) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Value, Value>> + Send + 'static,
    {
        let done = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let all = {
            let done = Arc::clone(&done);
            closing_apart(ids.clone(), self.answers_within(), move |session| {
                let (closed, done) = (close(session), Arc::clone(&done));
                async move {
                    let closed = closed.await;
                    done.lock().push((session, closed));
                }
            })
            .await
        };
        let closes: Vec<(Uuid, Result<Value, Value>)> = done.lock().clone();
        let still: Vec<String> = ids
            .iter()
            .filter(|id| closes.iter().all(|(c, _)| c != *id))
            .map(Uuid::to_string)
            .collect();
        let closing: Vec<String> = closes
            .iter()
            .filter(|(_, closed)| closed.is_ok())
            .map(|(id, _)| id.to_string())
            .chain(still.iter().cloned())
            .collect();
        let closes = closes
            .into_iter()
            .map(|(id, closed)| (id.to_string(), closed))
            .collect();
        let mut said = self.cleared(closes, left);
        said["closing"] = json!(closing);
        if !all {
            said[STILL_CLOSING] = json!(format!(
                "{} more sessions here are still closing: each leaves the sidebar as it closes, and Desk looks again in a few minutes to say any that didn't.",
                still.len()
            ));
        }
        said
    }

    /// The main overseer's closer at the person's home, at Act fully,
    /// carried under [`super::relay::FINISHED_CLOSE`]: no boss here looks
    /// at this engine's finished sessions, so it closes those its rules
    /// say are finished ([`CrewHub::finished_here`]). Nothing else
    /// goes this way, and only from Act fully.
    async fn served_finished_close(
        self: &Arc<Self>,
        tool: &'static str,
        call: &ServedCall,
    ) -> Result<(ServedStatus, Value), String> {
        let relayed = call.link_id.as_deref() == Some(super::relay::RELAY_LINK)
            && matches!(call.boss, BossRef::Local { .. });
        let fully = call
            .ceiling
            .as_ref()
            .is_some_and(|c| c.level == Level::Full);
        if !relayed || tool != super::closing::TOOL || !fully {
            return Err(workforce_desk::scope::not_ours(None));
        }
        let by = served_by(
            &call.boss.party_id(),
            &named_boss(&call.boss),
            reason_of(&call.input)?,
            call.outside.clone(),
        );
        let finished: HashMap<Uuid, workforce_desk::model::SessionView> = self
            .finished_here(&by)
            .into_iter()
            .map(|v| (v.id, v))
            .collect();
        let ids: Vec<Uuid> = finished.keys().copied().collect();
        let (crew, finished) = (Arc::clone(self), Arc::new(finished));
        let all = closing_apart(ids, self.answers_within(), move |id| {
            let (crew, finished, by) = (Arc::clone(&crew), Arc::clone(&finished), by.clone());
            async move {
                if let Some(v) = finished.get(&id) {
                    crew.close_finished_one(v, by).await;
                }
            }
        })
        .await;
        let mut said = self.said_here();
        if !all {
            said[STILL_CLOSING] = json!("More finished sessions here are still closing: what they come to is said the next time.");
        }
        Ok((ServedStatus::Ok, said))
    }

    /// A cleanup the person asked the home's boss for with no names, of
    /// the sessions of `g` here: in the person's own words
    /// ([`super::assignments::PERSONS_WORDS`]), every one at rest, whoever
    /// started it; else those the boss still has ([`CrewHub::cleanup_of`]).
    /// Each is closed as its own close is, and what it leaves open is said
    /// with why ([`Self::cleanup_answer`]).
    async fn served_cleanup(
        self: &Arc<Self>,
        input: &Value,
        g: &Grant,
        o: &Oversight,
        boss: &str,
        link: Option<&str>,
        outside: Option<String>,
    ) -> Result<(ServedStatus, Value), String> {
        let named = input["session_ids"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty());
        if named || !input["person_asked"].as_bool().unwrap_or(false) {
            return Err("Name the session to close (session_id), or set person_asked and name none when the person asked you to clean up.".into());
        }
        let reach = match input[super::assignments::PERSONS_WORDS].as_bool() {
            Some(true) => super::close_asked::Reach::All,
            _ => super::close_asked::Reach::Own,
        };
        let super::close_asked::Cleanup { close, left } = self.cleanup_of(boss, &reach).await;
        let close: Vec<Uuid> = close
            .into_iter()
            .filter(|id| self.in_grant(g, *id))
            .collect();
        let left: Vec<(Uuid, &'static str)> = left
            .into_iter()
            .filter(|(id, _)| self.in_grant(g, *id))
            .collect();
        let crew = Arc::clone(self);
        let (input, g, o) = (input.clone(), g.clone(), o.clone());
        let (boss, link) = (boss.to_string(), link.map(str::to_string));
        let said = self
            .cleanup_answer(close, &left, move |id| {
                let mut one = input.clone();
                one["session_id"] = json!(id.to_string());
                one[super::assignments::WHOLE_TURN] = json!(true);
                let (crew, g, o) = (Arc::clone(&crew), g.clone(), o.clone());
                let (boss, link, outside) = (boss.clone(), link.clone(), outside.clone());
                async move {
                    let closed = Box::pin(crew.served_one(
                        super::closing::TOOL,
                        &one,
                        &g,
                        &o,
                        &boss,
                        link.as_deref(),
                        outside,
                    ))
                    .await;
                    match closed {
                        Ok((ServedStatus::Ok, said)) => Ok(said["done"].clone()),
                        Ok((_, said)) => Err(said),
                        Err(why) => Err(Value::from(why)),
                    }
                }
            })
            .await;
        Ok((ServedStatus::Ok, said))
    }

    /// What a call left to the person, `why`, comes to: a card put before
    /// them where the link it came on carries one ([`Self::card_link`]),
    /// else words for its boss alone.
    async fn served_suggestion(&self, left: &Left<'_>, why: &str) -> (ServedStatus, Value) {
        let shown = self.described_to(left.action, left.grant);
        let carded = match self.card_link(left.link) {
            Some(l) => self.served_card(&l, left, &shown, why).await,
            None => None,
        };
        (
            ServedStatus::Suggested,
            carded.unwrap_or_else(|| json!({
                "suggested": shown,
                "note": format!("Not done: {why}. Nothing was put before the person: tell them what you'd do, and they decide."),
            })),
        )
    }

    /// `action` in plain words as the boss served from `g` may read them:
    /// a session's request in its own words only where `g` shows a
    /// session's questions.
    fn described_to(&self, action: &Action, g: &Grant) -> String {
        match action {
            Action::Approve { session, .. } if !sees::shows(g.sees, Part::Question) => {
                format!("Allow {}'s request", self.session_name(*session))
            }
            Action::Deny { session, .. } if !sees::shows(g.sees, Part::Question) => {
                format!("Deny {}'s request", self.session_name(*session))
            }
            _ => self.describe(action),
        }
    }

    /// The link `link` names, when a card made on it reaches the person:
    /// its boss's hub puts its cards before them, the grant serves that
    /// boss here, and this is their own computer, whose Desk answers the
    /// card.
    fn card_link(&self, link: Option<&str>) -> Option<Linked> {
        if self.desk.on_machine() {
            return None;
        }
        remote::link(self, link?.parse().ok()?).filter(Linked::takes_cards)
    }

    /// Makes the card of `left` on `l` for its boss's hub to put before the
    /// person, said there as `shown`: what the boss is told, or none when it
    /// couldn't be made.
    async fn served_card(
        &self,
        l: &Linked,
        left: &Left<'_>,
        shown: &str,
        why: &str,
    ) -> Option<Value> {
        let s = self
            .suggest_for(
                left.tool,
                left.input,
                left.action,
                left.by,
                Some(MadeIn::Link {
                    link: l.id(),
                    shown: shown.to_string(),
                }),
            )
            .await
            .ok()?;
        if self.outbox(&remote::card(l, &s.id, shown, s.at)).await {
            return Some(cards::said(&s.id, shown, why, None));
        }
        self.withdraw_card(s).await;
        None
    }

    /// The session `action` asks a served boss of `g` to start, as it may
    /// here, or why not: only in a folder the grant names, only on an
    /// engine whose every call Desk checks (and refuses when it can't),
    /// never in a worktree, and with nothing that reads as an option.
    fn served_launch<'a>(&self, action: &'a Action, g: &Grant) -> Result<Launch<'a>, String> {
        let Action::StartSession {
            folder,
            goal,
            name,
            engine,
            model,
            view,
            worktree,
            ..
        } = action
        else {
            return Err("That isn't a session to start.".into());
        };
        if goal.trim_start().starts_with('-')
            || name
                .as_deref()
                .is_some_and(|n| n.trim_start().starts_with('-'))
        {
            return Err("A session's goal and name can't start with \"-\".".into());
        }
        if worktree.is_some() {
            return Err(
                "A boss on another hub starts sessions in the grant's folders themselves, not in a worktree."
                    .into(),
            );
        }
        let Some(inside) = folder_inside(folder, &g.folders) else {
            return Err(format!(
                "{folder} isn't one of {}'s folders here: start it in one of those.",
                g.name
            ));
        };
        let engine = engine.unwrap_or(Engine::Claude);
        let model = model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        if let Some(m) = &model {
            if !workforce_desk::engine::model_ok(engine, m) {
                return Err(format!("\"{m}\" isn't a model {} takes.", engine.title()));
            }
        }
        if !workforce_desk::engine::boss_safe(engine) {
            return Err(format!(
                "A boss on another hub runs only sessions Desk checks every call of, so not {}.",
                engine.title()
            ));
        }
        Ok(Launch {
            folder: inside.to_string_lossy().into_owned(),
            goal,
            name: name.as_deref(),
            engine,
            model,
            view: self.startable(engine, *view)?,
        })
    }

    /// Starts `launch` for the served boss of `g`: in its engine's own
    /// mode, with nothing of the person's (no approvals said for it, no
    /// environment, no account, no worktree), in the grant's group.
    async fn served_start(
        &self,
        launch: Launch<'_>,
        g: &Grant,
        o: &Oversight,
        boss: &str,
        by: By,
    ) -> Result<(String, Uuid), String> {
        let Launch {
            folder,
            goal,
            name,
            engine,
            model,
            view,
        } = launch;
        let party = Party::manager(boss, &boss_name(g));
        let _one = self.starting.lock().await;
        self.slot_free(&party, o, &by)?;
        let label = name.map_or_else(
            || {
                std::path::Path::new(&folder)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "session".into())
            },
            str::to_string,
        );
        let v = self
            .desk
            .create_for(
                NewSession {
                    fresh_worktree: false,
                    worktree_beside: false,
                    engine,
                    view: Some(view),
                    name: label,
                    cwd: folder,
                    goal: goal.to_string(),
                    worktree: None,
                    prompt: Some(goal.to_string()),
                    approvals: None,
                    approve_for_me: false,
                    fast: false,
                    model,
                    account: None,
                    env: Default::default(),
                    group: (g.group != workforce_desk::UNGROUPED).then(|| g.group.clone()),
                    review_of: None,
                },
                &party,
                by,
            )
            .await
            .map_err(|e| match e {
                workforce_desk::DeskError::Internal(e) => {
                    tracing::warn!(error = %e, "a served session didn't start");
                    "Something went wrong on this engine.".to_string()
                }
                other => other.to_string(),
            })?;
        Ok((
            format!("started {} ({}); you run it", v.label(), v.id),
            v.id,
        ))
    }
}

/// A session a served boss may start here, as [`CrewHub::served_launch`]
/// checked it.
struct Launch<'a> {
    /// Where it starts, as the disk spells it.
    folder: String,
    goal: &'a str,
    name: Option<&'a str>,
    engine: Engine,
    /// Only what the person asked for: a served boss's default is its
    /// engine's own.
    model: Option<String>,
    view: workforce_desk::engine::View,
}

/// A call its boss's grant leaves to the person: the tool and input it
/// came as, what it would do, who would do it, the grant it came under and
/// the link it came on.
struct Left<'a> {
    tool: &'a str,
    input: &'a Value,
    action: &'a Action,
    by: &'a By,
    grant: &'a Grant,
    link: Option<&'a str>,
}

/// What a served boss is called here: its agent, of its hub.
pub(crate) fn boss_name(g: &Grant) -> String {
    g.boss.as_ref().map_or_else(|| "a boss".into(), named_boss)
}

/// What `b` is called here: its agent, of its hub.
fn named_boss(b: &BossRef) -> String {
    match b {
        BossRef::Remote { hub, agent } => format!("{agent} ({hub})"),
        BossRef::Local { agent } => agent.clone(),
    }
}

/// The reason a served call gives, which the person reads in Activity.
fn reason_of(input: &Value) -> Result<&str, String> {
    input["reason"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| "Give the reason: the person reads it in Activity.".into())
}

/// Who acts for the served boss `boss`, called `name`, and why: in a turn
/// elsewhere, carrying in what its carrier says it read (`outside`).
fn served_by(boss: &str, name: &str, reason: &str, outside: Option<String>) -> By {
    By {
        outside,
        ..By::manager(boss, name, reason).in_turn(Turn::Elsewhere)
    }
}

/// While it lives, its remote bosses are connected
/// ([`CrewHub::remote_up`]).
pub(crate) struct RemoteUp {
    crew: Arc<CrewHub>,
    bosses: Vec<String>,
}

impl Drop for RemoteUp {
    fn drop(&mut self) {
        let mut up = self.crew.remote_up.lock();
        for b in &self.bosses {
            if let Some(n) = up.get_mut(b) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    up.remove(b);
                }
            }
        }
    }
}

/// How long a request given to a remote boss may stay open while the boss
/// has it before it is the person's: its gathering, its turn and a margin.
/// The boss's turn ends on its own hub, out of this engine's sight.
pub(crate) const LEFT_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A request given to a remote boss: when, and whether it has since been
/// left to the person.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Offered {
    pub(crate) at: std::time::Instant,
    pub(crate) left: bool,
}
