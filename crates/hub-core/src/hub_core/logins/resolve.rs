//! Which subscription login serves a call.
//!
//! Deliberately not `resolve_flat`: the tiers are walked in the agent's
//! `[llm.logins]` order — by default the payer's own logins (agent, then
//! global) before the agent's shared one and the install's — and the
//! `CLAUDE_CODE_OAUTH_TOKEN` env var is never consulted for an agent: a login
//! serves whom its place in the vaults says it serves, and no one else.

use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workforce_common::model_limit::{
    claude_model_notice, family_name, stop_reach, ClaudeReport, ExtraUsage, ModelHold, ModelNotice,
    CREDITS_HOLD,
};
use workforce_common::settings::{LoginPolicy, SecretStore};
use workforce_common::subscription::{
    split_per_user_key, AgentOwner, CredentialTier, LoginOwner, Payer, Served, SharedServes,
    SubscriptionKind, SubscriptionRoute,
};
use workforce_common::usage::{window_reach, Reach};

use super::chatgpt_auth::{unstored, AuthJson, API_KEY_FILE};
use super::cooldown::{
    Asks, CooldownStore, LimitSignal, LimitStatus, OFF_PLAN, THROTTLED, UNKNOWN_RESET_COOLDOWN,
};
use super::errors::{SubscriptionError, THROTTLE_COOLDOWN};
use super::limits::{classify, claude_limit_text, notice_window, Notice};
use crate::user_config::per_user_key;
use crate::vault::Vault;

/// The vaults an agent's logins live in.
#[derive(Clone, Copy, Default)]
pub struct Vaults<'a> {
    pub agent: Option<&'a Arc<Vault>>,
    pub global: Option<&'a Arc<Vault>>,
}

impl<'a> Vaults<'a> {
    /// The vault `tier` keeps its logins in, when there is one.
    pub fn of(&self, tier: CredentialTier) -> Option<&'a Arc<Vault>> {
        match tier {
            CredentialTier::AgentUser | CredentialTier::AgentShared => self.agent,
            CredentialTier::GlobalUser | CredentialTier::SystemShared => self.global,
        }
    }
}

/// One vault key: where a login was found and where its refresh goes back.
#[derive(Clone)]
pub struct VaultSlot {
    pub vault: Arc<Vault>,
    pub key: String,
}

impl VaultSlot {
    /// Where this slot is, across vaults and replicas.
    pub fn location(&self) -> String {
        self.vault.write_location(&self.key)
    }
}

impl fmt::Debug for VaultSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSlot")
            .field("vault", &self.vault.location())
            .field("key", &self.key)
            .finish()
    }
}

/// Identifies a login across refreshes, for its limit cooldown: a ChatGPT
/// login by its account and member, since a Team account is shared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoginKey {
    pub kind: SubscriptionKind,
    pub fingerprint: String,
}

impl LoginKey {
    /// The key `credential` cools under: a Claude token by its value, a
    /// ChatGPT sign-in by its account and member. `None` for a sign-in that
    /// names no account.
    pub fn of(credential: &Credential) -> Option<Self> {
        match credential {
            Credential::Token(_) => Some(Self {
                kind: SubscriptionKind::Claude,
                fingerprint: credential.fingerprint(),
            }),
            Credential::Pooled(id) => Some(super::install_pool::login_key(id)),
            Credential::ChatGpt(auth) => Self::of_chatgpt(auth),
        }
    }

    /// The key a ChatGPT sign-in cools under: its account and member.
    pub fn of_chatgpt(auth: &AuthJson) -> Option<Self> {
        auth.account_id().map(|account| Self {
            kind: SubscriptionKind::ChatGpt,
            fingerprint: format!("{account}:{}", auth.member().unwrap_or_default()),
        })
    }
}

/// What a login authenticates with.
#[derive(Clone)]
pub enum Credential {
    /// A Claude OAuth token.
    Token(String),
    /// A ChatGPT sign-in, as `codex login` writes it.
    ChatGpt(AuthJson),
    /// One of the person's own Claude accounts in the hub's install pool,
    /// by its id: its token is read from where Desk keeps it only as the
    /// call's CLI starts ([`super::install_pool::token_of`]).
    Pooled(String),
}

impl Credential {
    /// Identifies this very value, which a refresh or a new sign-in replaces.
    pub fn fingerprint(&self) -> String {
        match self {
            Self::Token(token) => hex::encode(&Sha256::digest(token.as_bytes())[..8]),
            Self::ChatGpt(auth) => auth.fingerprint(),
            Self::Pooled(id) => super::install_pool::slot_key(id),
        }
    }
}

/// A resolved login and the tier it came from.
#[derive(Clone)]
pub struct Login {
    pub kind: SubscriptionKind,
    pub tier: CredentialTier,
    pub owner: LoginOwner,
    pub credential: Credential,
    pub slot: VaultSlot,
    pub key: LoginKey,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("kind", &self.kind)
            .field("tier", &self.tier)
            .field("owner", &self.owner)
            .field("slot", &self.slot)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// Whose plan the login is, as a cost row names it.
    pub fn payer(&self, agent_id: &str) -> String {
        self.owner.payer(agent_id)
    }

    /// What a call this login pays for records on its cost row. What the
    /// call moved its plan's windows by is counted toward the background
    /// work it was for ([`crate::hub_core::plan_guard`]).
    pub fn served(&self, route: SubscriptionRoute, agent_id: &str) -> Served {
        let payer = self.payer(agent_id);
        crate::hub_core::plan_guard::PlanGuard::global().served(self, &payer);
        Served {
            route,
            tier: self.tier,
            payer,
        }
    }

    /// The ChatGPT sign-in, for a ChatGPT login.
    pub fn auth(&self) -> Option<&AuthJson> {
        match &self.credential {
            Credential::ChatGpt(auth) => Some(auth),
            Credential::Token(_) | Credential::Pooled(_) => None,
        }
    }

    /// The same login, now holding `auth`: a refresh of its sign-in.
    pub fn refreshed(&self, auth: AuthJson) -> Self {
        Self {
            credential: Credential::ChatGpt(auth),
            ..self.clone()
        }
    }

    /// How the login is named in errors and logs: whose plan, from which
    /// tier.
    pub fn describe(&self, caller: &str) -> String {
        format!(
            "the {} login of {} ({})",
            self.kind.label(),
            self.payer(caller),
            self.tier.as_str()
        )
    }

    /// Cool the login for `signal`'s refusal, so every route that would
    /// resolve it skips it, and name when it frees up.
    pub fn cool(&self, signal: &LimitSignal, caller: &str) -> SubscriptionError {
        let now = Utc::now();
        let cooldowns = CooldownStore::global();
        cooldowns.note(&self.key, signal, now);
        SubscriptionError::LimitReached {
            login: self.describe(caller),
            until: cooldowns.until(&self.key, now),
            model: None,
        }
    }

    /// Hold the login for the one model `hold` names: its calls on others go
    /// on. Kept by Desk for one of the person's accounts there, else here.
    fn hold_model(&self, hold: ModelHold, caller: &str) -> SubscriptionError {
        let kept_by_desk = match &self.credential {
            Credential::Pooled(id) => super::install_pool::of(&self.slot.vault)
                .is_some_and(|pool| pool.model_held(id, &hold)),
            Credential::Token(_) | Credential::ChatGpt(_) => false,
        };
        let limit = SubscriptionError::LimitReached {
            login: self.describe(caller),
            // Only a reset that was said is told as one.
            until: hold.said.then_some(hold.until),
            model: Some(hold.model.clone()),
        };
        if !kept_by_desk {
            CooldownStore::global().note_model(&self.key, hold, Utc::now());
        }
        limit
    }

    /// The provider refused the login for good: skip its slot until it holds
    /// another sign-in.
    pub fn mark_refused(&self) {
        CooldownStore::global().note_dead(&self.slot, &self.credential.fingerprint());
    }

    /// Who the login's account is, when it is known: "kim@example.com,
    /// Acme" for one of the person's accounts Desk keeps. Never its token.
    pub fn who(&self) -> Option<String> {
        match &self.credential {
            Credential::Pooled(id) => super::install_pool::of(&self.slot.vault)?.who(id),
            Credential::Token(_) | Credential::ChatGpt(_) => None,
        }
    }

    /// The provider refused the login's account (`line`, the CLI's words):
    /// its organisation turned Claude Code off, or it is on hold. Skipped
    /// until it holds another sign-in or its re-check comes due, never
    /// retried meanwhile; Desk is told once, for a pool account.
    pub fn turn_away(&self, line: &str, caller: &str) -> SubscriptionError {
        let reason = super::limits::account_refusal_reason(line);
        let recheck_at = Utc::now() + super::cooldown::REFUSED_RECHECK;
        let who = self.who();
        let news = CooldownStore::global().note_refused(
            &self.slot,
            &self.credential.fingerprint(),
            reason,
            who.clone(),
            recheck_at,
        );
        if let Credential::Pooled(id) = &self.credential {
            if let Some(pool) = super::install_pool::of(&self.slot.vault) {
                pool.refused(id, reason, recheck_at, news);
            }
        }
        SubscriptionError::AccountRefused {
            login: self.describe(caller),
            who,
            reason: reason.to_string(),
            detail: line.trim().to_string(),
        }
    }

    /// The token of the person's own account `id` this login is, read now
    /// for the one call it serves. One that can't be read is passed over
    /// for a while ([`super::cooldown::UNREADABLE_RETRY`]), so the payer's
    /// next login serves meanwhile.
    pub async fn pool_token(&self, id: &str) -> Result<String, SubscriptionError> {
        let cooldowns = CooldownStore::global();
        match super::install_pool::token_of(&self.slot.vault, id).await {
            Some(token) => {
                cooldowns.note_readable(&self.key);
                Ok(token)
            }
            None => Err(SubscriptionError::SignInUnreadable {
                who: self.who(),
                until: cooldowns.note_unreadable(&self.key, Utc::now()),
            }),
        }
    }

    /// [`Self::mark_refused`], naming why.
    pub fn refuse(&self, reason: String, caller: &str) -> SubscriptionError {
        self.mark_refused();
        SubscriptionError::LoginInvalid {
            login: self.describe(caller),
            reason,
        }
    }

    /// What a CLI round on this login says about it: a refusal its limit
    /// report names cools it until the reset, whatever the round's end; a
    /// round that failed is read by the CLI's own notice — at its limit it
    /// is cooled, refused it is marked so for good. `None` otherwise: a round
    /// that timed out or hit its turn cap says nothing of its login.
    pub fn settle(&self, round: &RoundEnd<'_>, caller: &str) -> Option<SubscriptionError> {
        self.observe_usage(None, round.usage.clone());
        self.hear_report(round);
        let refused = |resets_at| LimitSignal {
            status: LimitStatus::Rejected,
            resets_at,
            window: None,
        };
        let rejected = round
            .limit
            .clone()
            .filter(|signal| signal.status == LimitStatus::Rejected);
        let limit = match (rejected, round.failed) {
            (Some(signal), _) => signal,
            (None, true) => match classify(self.kind, round.notice, round.stderr_tail) {
                Notice::Capped => LimitSignal {
                    window: self.capped_window(round),
                    ..refused(None)
                },
                Notice::Throttled => LimitSignal {
                    window: Some(THROTTLED.into()),
                    ..refused(Some(Utc::now() + THROTTLE_COOLDOWN))
                },
                Notice::Auth => return Some(self.refuse(round.failure_line.clone(), caller)),
                Notice::Refused => return Some(self.turn_away(round.notice, caller)),
                Notice::Other => return None,
            },
            (None, false) => {
                // Only a round that answered: one that timed out, found no
                // session, or ran out of turns may have made no call at all.
                if round.succeeded {
                    self.served_well(round.started_at);
                }
                return None;
            }
        };
        if let Some(hold) = self.model_stop(&limit, round, Utc::now()) {
            return Some(self.hold_model(hold, caller));
        }
        // Extra usage spent while the round's own report shows room in every
        // window of the plan: no stop of the plan's.
        let credit = window_reach(limit.window.as_deref()) == Reach::Credit;
        let limit = match credit && plan_has_room(&round.usage) {
            true => LimitSignal {
                window: Some(OFF_PLAN.into()),
                ..refused(None)
            },
            false => limit,
        };
        Some(self.cool(&limit, caller))
    }

    /// The hold `limit` makes when it stopped one model alone: its window is
    /// one model's, and which is known from the CLI's notice, else from the
    /// model the round asked for; or the notice says the model needs usage
    /// credits. `None` for anything else, which stops the whole login.
    fn model_stop(
        &self,
        limit: &LimitSignal,
        round: &RoundEnd<'_>,
        now: DateTime<Utc>,
    ) -> Option<ModelHold> {
        if !matches!(self.kind, SubscriptionKind::Claude) {
            return None;
        }
        let said = [round.notice, round.stderr_tail]
            .into_iter()
            .find_map(|text| Some((text, claude_model_notice(text)?)));
        let asked = said.map(|(_, notice)| notice.family()).or(round.model);
        let window = limit.window.as_deref();
        let hold = |model: &str, window: Option<&str>, until, said| ModelHold {
            model: model.to_string(),
            window: window.map(str::to_string),
            until,
            said,
            at: now,
            over_at: None,
        };
        if let Reach::Model(model) = stop_reach(window, asked) {
            let reset = limit
                .resets_at
                .or_else(|| claude_limit_text(said?.0, now)?.resets_at)
                .filter(|reset| *reset > now);
            return Some(hold(
                model,
                window,
                reset.unwrap_or(now + UNKNOWN_RESET_COOLDOWN),
                reset.is_some(),
            ));
        }
        // A window of the plan's own, named as spent, stops every model.
        let no_plan_window =
            window.is_none_or(|w| w == OFF_PLAN) || window_reach(window) == Reach::Credit;
        match said {
            Some((_, ModelNotice::Credits(model))) if no_plan_window => {
                Some(hold(model, None, now + CREDITS_HOLD, false))
            }
            _ => None,
        }
    }

    /// What the round's reports said of single models and of extra usage,
    /// told to Desk for one of the person's accounts there.
    fn hear_report(&self, round: &RoundEnd<'_>) {
        let Some(report) = round.report else {
            return;
        };
        let room = report.room(round.model);
        CooldownStore::global().note_room(&self.key, &room, round.started_at);
        if room.is_empty() && report.extra.is_none() {
            return;
        }
        if let Credential::Pooled(id) = &self.credential {
            if let Some(pool) = super::install_pool::of(&self.slot.vault) {
                pool.reported(id, &room, report.extra, round.started_at);
            }
        }
    }

    /// The window a failed round's limit notice names when it isn't the
    /// plan's: one model's, extra usage, or nothing of the plan's.
    fn capped_window(&self, round: &RoundEnd<'_>) -> Option<String> {
        [round.notice, round.stderr_tail]
            .into_iter()
            .filter(|_| matches!(self.kind, SubscriptionKind::Claude))
            .find_map(notice_window)
            .map(str::to_string)
    }

    /// A round on this login, begun at `began`, succeeded: a refusal heard
    /// before it began is over, here and (for a pool account) in Desk. One
    /// heard while it ran (another call's) stands.
    fn served_well(&self, began: DateTime<Utc>) {
        CooldownStore::global().clear_since(&self.key, began);
        CooldownStore::global().note_served(&self.slot, &self.credential.fingerprint());
        if let Credential::Pooled(id) = &self.credential {
            if let Some(pool) = super::install_pool::of(&self.slot.vault) {
                pool.served(id, began);
            }
        }
    }
}

/// Whether `windows`, as a round reported them, show room in every window of
/// the plan's own.
fn plan_has_room(windows: &[workforce_common::usage::Window]) -> bool {
    let mut own = windows
        .iter()
        .filter(|w| w.minutes <= workforce_common::usage::SEVEN_DAY)
        .peekable();
    own.peek().is_some() && own.all(|w| w.used_percent < 100.0)
}

/// What a CLI round says about the login it ran on: the limit its report
/// names, whether it failed, and what to read a failure by.
pub struct RoundEnd<'a> {
    pub limit: Option<LimitSignal>,
    /// How full the plan's windows were, as the round last reported them.
    pub usage: Vec<workforce_common::usage::Window>,
    pub failed: bool,
    /// Whether it answered: a round that ended on its own, well.
    pub succeeded: bool,
    /// When it began: a refusal heard before then is behind a success.
    pub started_at: DateTime<Utc>,
    /// The model it asked for, when it named one.
    pub model: Option<&'a str>,
    /// What its reports said of single models and of extra usage; `None`
    /// where that can't be dated, as for a round collected after a restart.
    pub report: Option<&'a ClaudeReport>,
    pub notice: &'a str,
    pub stderr_tail: &'a str,
    /// The line a refusal names as its reason.
    pub failure_line: String,
}

/// Why one tier did not serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Miss {
    Absent,
    /// A personal tier, and the call has no person to look up.
    NoPayer,
    /// The shared login may not serve this payer.
    NotServed(SharedServes),
    /// The login is at its usage limit until then.
    Cooling {
        until: DateTime<Utc>,
    },
    /// The login is held for this one model until then, and serves others.
    Held {
        model: String,
        until: DateTime<Utc>,
        /// Whether `until` is a reset the provider said.
        said: bool,
    },
    /// The login was refused for good and must be signed in again.
    Invalid,
    /// The provider refused the login's account (`reason`, in plain words):
    /// skipped until it is signed in again or re-checked.
    Refused {
        reason: String,
        /// Whose account it is, when known: "kim@example.com, Acme".
        who: Option<String>,
    },
    Malformed(String),
    /// The sign-in of one of the person's own accounts couldn't be read
    /// just now, the only one with room: read again after `until`.
    Unreadable {
        until: DateTime<Utc>,
    },
}

impl Miss {
    /// Until when the login is at a limit, if that is why.
    fn limited_until(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Cooling { until } | Self::Held { until, .. } => Some(*until),
            _ => None,
        }
    }

    /// Whether signing in again makes the tier serve: nothing usable is
    /// stored there, and nothing but time or the policy stands in the way.
    pub fn needs_sign_in(&self) -> bool {
        matches!(
            self,
            Self::Absent | Self::Invalid | Self::Refused { .. } | Self::Malformed(_)
        )
    }
}

impl fmt::Display for Miss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("none stored"),
            Self::NoPayer => f.write_str("no person to look up"),
            Self::NotServed(serves) => write!(f, "shared login serves {serves:?} only"),
            Self::Cooling { until } => write!(f, "at its usage limit until {until}"),
            Self::Held {
                model,
                until,
                said: true,
            } => write!(f, "at its {} limit until {until}", family_name(model)),
            Self::Held {
                model,
                until,
                said: false,
            } => write!(
                f,
                "refused for {} with no reset said (tried again after {}, or once signed in again)",
                family_name(model),
                until.format("%-d %b %H:%M UTC")
            ),
            Self::Invalid => f.write_str("must be signed in again"),
            Self::Refused {
                reason,
                who: Some(who),
            } => write!(f, "({who}) was refused: {reason}"),
            Self::Refused { reason, who: None } => write!(f, "was refused: {reason}"),
            Self::Malformed(reason) => write!(f, "unusable ({reason})"),
            Self::Unreadable { until } => write!(
                f,
                "couldn't be read just now (read again after {})",
                until.format("%H:%M UTC")
            ),
        }
    }
}

/// No tier served: each tier tried and why it missed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoLogin {
    pub kind: SubscriptionKind,
    pub payer: Payer,
    pub misses: Vec<(CredentialTier, Miss)>,
}

/// When a login at a limit frees up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreesUp {
    pub until: DateTime<Utc>,
    /// Whether it may be told as the limit's end: not for a model held with
    /// no reset said, whose `until` is only when it is tried again.
    pub told: bool,
}

impl NoLogin {
    /// The earliest time a login at its limit frees up, for the model asked
    /// about, if one is.
    pub fn cooling_until(&self) -> Option<DateTime<Utc>> {
        self.frees_up().map(|f| f.until)
    }

    /// [`Self::cooling_until`], and whether it may be told.
    pub fn frees_up(&self) -> Option<FreesUp> {
        self.misses
            .iter()
            .filter_map(|(_, miss)| {
                Some(FreesUp {
                    until: miss.limited_until()?,
                    told: !matches!(miss, Miss::Held { said: false, .. }),
                })
            })
            .min_by_key(|f| f.until)
    }

    /// The earliest time a login passed over for now serves again: one
    /// cooling, or one whose sign-in couldn't be read just now.
    pub fn serves_again_at(&self) -> Option<DateTime<Utc>> {
        self.misses
            .iter()
            .filter_map(|(_, miss)| match miss {
                Miss::Unreadable { until } => Some(*until),
                miss => miss.limited_until(),
            })
            .min()
    }
}

impl fmt::Display for NoLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no {} login for {}", self.kind.label(), self.payer)?;
        self.misses
            .iter()
            .enumerate()
            .try_for_each(|(i, (tier, miss))| {
                let sep = if i == 0 { ": " } else { "; " };
                write!(f, "{sep}{} {miss}", tier.as_str())
            })
    }
}

impl std::error::Error for NoLogin {}

/// The first login in `policy.tiers` order that exists, may serve `payer`,
/// was not refused for good, and at `now` is neither cooling nor held for
/// the model it is asked for.
pub fn resolve(
    kind: SubscriptionKind,
    asks: Asks,
    vaults: &Vaults<'_>,
    payer: &Payer,
    owner: &AgentOwner,
    policy: &LoginPolicy,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Result<Login, NoLogin> {
    let mut misses = Vec::new();
    for &tier in &policy.tiers {
        let found = if !tier.is_shared() || policy.shared_serves.admits(payer, owner) {
            let person = payer.person();
            login_state_for(kind, asks, tier, vaults, person, owner, cooldowns, now)
        } else {
            Err(Miss::NotServed(policy.shared_serves))
        };
        // The install tier of the person's own hub: its vault login, else
        // the next of the person's accounts with room ([`install_pool`]).
        let found = match found {
            Err(miss)
                if tier == CredentialTier::SystemShared && kind == SubscriptionKind::Claude =>
            {
                let passed = misses
                    .iter()
                    .map(|(_, earlier)| earlier)
                    .chain([&miss])
                    .any(|m| matches!(m, Miss::Held { .. }));
                pooled(vaults, asks, passed, &miss, payer, owner, cooldowns, now)
                    .unwrap_or(Err(miss))
            }
            found => found,
        };
        match found {
            Ok(login) => return Ok(login),
            Err(miss) => misses.push((tier, miss)),
        }
    }
    Err(NoLogin {
        kind,
        payer: payer.clone(),
        misses,
    })
}

/// The first of the person's accounts in the hub's install pool that is
/// usable at `now`: not known to be full by Desk, not cooling here, not
/// refused for good. `None` when the hub has no pool, or the pool may not
/// serve this call ([`pool_serves`]). Its token is not read here: only as
/// the call's CLI starts. An account Desk knows is full is skipped, never
/// cooled here from Desk's word; one cooling here is told to Desk, with
/// when it was refused. A refusal from before the account's last sign-in
/// or success no longer cools it. One held for the model asked for is passed
/// over too, whether Desk keeps that hold or this hub does.
///
/// Once a login was passed over for the model asked for (`passed`: one before
/// the pool), the call leaves the login it would have run on for that model's
/// limit, and extra usage could charge for it on the next. So one known to
/// have extra usage off comes first; with none, the first usable serves, as
/// it does for any other call.
fn pooled(
    vaults: &Vaults<'_>,
    asks: Asks,
    mut passed: bool,
    miss: &Miss,
    payer: &Payer,
    owner: &AgentOwner,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Option<Result<Login, Miss>> {
    let vault = vaults.of(CredentialTier::SystemShared)?;
    let pool = super::install_pool::of(vault)?;
    if !pool_serves(pool.as_ref(), miss, payer, owner) {
        return None;
    }
    let mut usable: Option<Login> = None;
    let mut soonest: Option<Miss> = None;
    let mut unreadable: Option<DateTime<Utc>> = None;
    let mut refused = false;
    let mut turned_away: Option<super::cooldown::Refusal> = None;
    for account in pool.claude_accounts() {
        let login = pool_login(vault, payer, &account.id);
        let (key, slot) = (&login.key, &login.slot);
        if let Some(cleared) = account.cleared_at {
            cooldowns.clear_since(key, cleared);
            cooldowns.clear_dead_since(slot, cleared);
        }
        match cooldowns.dead_at(slot, &login.credential.fingerprint(), now) {
            Some(Some(refusal)) => {
                turned_away.get_or_insert(refusal);
                continue;
            }
            Some(None) => {
                refused = true;
                continue;
            }
            None => {}
        }
        if let Some(until) = cooldowns.unreadable_until(key, now) {
            unreadable = Some(unreadable.map_or(until, |u| u.min(until)));
            continue;
        }
        let held = [
            asks.held(&account.held, now).cloned(),
            cooldowns.held_for(key, asks, now),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|h| h.until);
        passed |= held.is_some();
        if let Some((until, at)) = cooling(&login, cooldowns, now) {
            if account.full_until.is_none_or(|f| f < until) {
                if let Some(to) = cooldowns.cools_to(key) {
                    pool.cooling(&account.id, until, at, to);
                }
            }
            soonest = sooner(soonest, at_limit(held, Some(until)));
            continue;
        }
        // Desk knows it is full: skipped, and left for Desk to say when it
        // isn't (a sign-in, a success, its reset).
        if let Some(full) = account.full_until.filter(|u| *u > now) {
            soonest = sooner(soonest, at_limit(held, Some(full)));
            continue;
        }
        if held.is_some() {
            soonest = sooner(soonest, at_limit(held, None));
            continue;
        }
        if !passed || account.extra_usage == ExtraUsage::Off {
            return Some(Ok(login));
        }
        usable.get_or_insert(login);
    }
    if let Some(login) = usable {
        return Some(Ok(login));
    }
    // An account passed over only for a sign-in that couldn't be read is
    // read again shortly: never a plan spent until the others' resets.
    if let Some(until) = unreadable {
        return Some(Err(Miss::Unreadable { until }));
    }
    match (soonest, turned_away, refused) {
        (Some(miss), _, _) => Some(Err(miss)),
        (None, Some(refusal), _) => Some(Err(Miss::Refused {
            reason: refusal.reason,
            who: refusal.who,
        })),
        (None, None, true) => Some(Err(Miss::Invalid)),
        (None, None, false) => None,
    }
}

/// Why a login at a limit misses: `held` for the model asked for, `cooling`
/// for all of them, or both, in which case it frees up when the last ends.
fn at_limit(held: Option<ModelHold>, cooling: Option<DateTime<Utc>>) -> Option<Miss> {
    match (held, cooling) {
        (Some(hold), cooling) if cooling.is_none_or(|until| until <= hold.until) => {
            Some(Miss::Held {
                model: hold.model,
                until: hold.until,
                said: hold.said,
            })
        }
        (_, cooling) => cooling.map(|until| Miss::Cooling { until }),
    }
}

/// Of two logins at a limit, the one that frees up first.
fn sooner(a: Option<Miss>, b: Option<Miss>) -> Option<Miss> {
    a.into_iter().chain(b).min_by_key(Miss::limited_until)
}

/// Pool account `id` on the hub whose install vault is `vault`, as a login
/// for `payer`.
fn pool_login(vault: &Arc<Vault>, payer: &Payer, id: &str) -> Login {
    Login {
        kind: SubscriptionKind::Claude,
        tier: CredentialTier::SystemShared,
        // Whose plan it is, on its cost row: the person's own.
        owner: match payer {
            Payer::Person(person) => LoginOwner::Person(*person),
            _ => LoginOwner::Install,
        },
        credential: Credential::Pooled(id.to_string()),
        slot: VaultSlot {
            vault: Arc::clone(vault),
            key: super::install_pool::slot_key(id),
        },
        key: super::install_pool::login_key(id),
    }
}

/// The first of the person's accounts in the install pool that may be
/// asked something now, at its limit or not: what a plan's models are
/// listed on, which takes no room. Never one refused or whose sign-in
/// couldn't be read just now; `None` where the pool may not serve `payer`.
pub fn pool_listing(
    vaults: &Vaults<'_>,
    payer: &Payer,
    owner: &AgentOwner,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Option<Login> {
    let vault = vaults.of(CredentialTier::SystemShared)?;
    let pool = super::install_pool::of(vault)?;
    if !pool_serves(pool.as_ref(), &Miss::Absent, payer, owner) {
        return None;
    }
    pool.claude_accounts()
        .into_iter()
        .map(|account| pool_login(vault, payer, &account.id))
        .find(|login| {
            cooldowns.unreadable_until(&login.key, now).is_none()
                && cooldowns
                    .dead_at(&login.slot, &login.credential.fingerprint(), now)
                    .is_none()
        })
}

/// Whether the person's own accounts may pay for this call: only for the
/// person themself ([`super::install_pool::InstallPool::serves`]) or the
/// hub's own background work marked so ([`super::install_pool::hub_own_work`]),
/// on an agent no one else owns, and only where the install tier's own
/// login is missing, cooling or refused, never where the policy refused the
/// payer. Never for an outside caller.
fn pool_serves(
    pool: &dyn super::install_pool::InstallPool,
    miss: &Miss,
    payer: &Payer,
    owner: &AgentOwner,
) -> bool {
    let missing = matches!(
        miss,
        Miss::Absent
            | Miss::Cooling { .. }
            | Miss::Held { .. }
            | Miss::Invalid
            | Miss::Refused { .. }
    );
    let theirs = match owner {
        AgentOwner::Unowned => true,
        AgentOwner::User(user) => pool.serves(*user),
        AgentOwner::Team { .. } => false,
    };
    let for_them = match payer {
        Payer::Person(person) => pool.serves(*person),
        Payer::Background(_) | Payer::Unset => super::install_pool::in_hub_own_work(),
        Payer::External(_) | Payer::Unidentified(_) => false,
    };
    missing && theirs && for_them
}

/// The login `tier` holds for `person` (whom it may serve aside): usable, or
/// why not — absent, unreadable, refused for good, or cooling at `now`. One
/// held for a single model is usable.
pub fn login_state(
    kind: SubscriptionKind,
    tier: CredentialTier,
    vaults: &Vaults<'_>,
    person: Option<Uuid>,
    owner: &AgentOwner,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Result<Login, Miss> {
    login_state_for(kind, Asks::Any, tier, vaults, person, owner, cooldowns, now)
}

/// [`login_state`], for a call that asks for `asks`.
fn login_state_for(
    kind: SubscriptionKind,
    asks: Asks,
    tier: CredentialTier,
    vaults: &Vaults<'_>,
    person: Option<Uuid>,
    owner: &AgentOwner,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Result<Login, Miss> {
    let login = slot_for(tier, kind, vaults, person, owner)
        .and_then(|(slot, login_owner)| read(kind, tier, slot, login_owner))?;
    match cooldowns.dead_at(&login.slot, &login.credential.fingerprint(), now) {
        Some(Some(refusal)) => {
            return Err(Miss::Refused {
                reason: refusal.reason,
                who: refusal.who,
            })
        }
        Some(None) => return Err(Miss::Invalid),
        None => {}
    }
    let cooling = cooling(&login, cooldowns, now).map(|(until, _)| until);
    match at_limit(cooldowns.held_for(&login.key, asks, now), cooling) {
        Some(miss) => Err(miss),
        None => Ok(login),
    }
}

/// When `login` stops cooling at `now`, and when the refusal that cooled it
/// was heard. A reading of its plan with room, taken since by any instance
/// or Desk, ends it.
fn cooling(
    login: &Login,
    cooldowns: &CooldownStore,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (until, noted) = cooldowns.cooling_at(&login.key, now)?;
    if crate::hub_core::plan_guard::PlanGuard::global().room_since(login, noted, now) {
        cooldowns.clear_since(&login.key, noted);
        return None;
    }
    Some((until, noted))
}

/// Every `kind` login `vaults` hold: each one's shared login and every
/// person's own, `global`'s as the install's.
pub fn held(
    kind: SubscriptionKind,
    vaults: &[Arc<Vault>],
    global: Option<&Arc<Vault>>,
) -> Vec<Login> {
    vaults
        .iter()
        .flat_map(|vault| {
            let install = global.is_some_and(|g| g.location() == vault.location());
            vault
                .list(None)
                .into_iter()
                .filter(|key| SubscriptionKind::of_vault_key(key) == Some(kind))
                .filter_map(move |key| {
                    let (tier, owner) = match split_per_user_key(&key) {
                        Some((person, _)) => (
                            if install {
                                CredentialTier::GlobalUser
                            } else {
                                CredentialTier::AgentUser
                            },
                            LoginOwner::Person(Uuid::parse_str(person).ok()?),
                        ),
                        None if install => (CredentialTier::SystemShared, LoginOwner::Install),
                        None => (
                            CredentialTier::AgentShared,
                            LoginOwner::Agent(AgentOwner::Unowned),
                        ),
                    };
                    let slot = VaultSlot {
                        vault: Arc::clone(vault),
                        key,
                    };
                    read(kind, tier, slot, owner).ok()
                })
        })
        .collect()
}

/// The first login of `policy`'s tiers that may serve `payer` and that
/// `accepts`, cooling or refused or not: the login a collected round's job
/// already runs on, which needs no fresh call to be let through.
pub fn holding(
    kind: SubscriptionKind,
    vaults: &Vaults<'_>,
    payer: &Payer,
    owner: &AgentOwner,
    policy: &LoginPolicy,
    accepts: impl Fn(&Login) -> bool,
) -> Option<Login> {
    policy
        .tiers
        .iter()
        .filter(|tier| !tier.is_shared() || policy.shared_serves.admits(payer, owner))
        .find_map(|&tier| {
            slot_for(tier, kind, vaults, payer.person(), owner)
                .and_then(|(slot, login_owner)| read(kind, tier, slot, login_owner))
                .ok()
                .filter(&accepts)
        })
}

/// Every slot a `kind` login may sit in across `vaults` that concerns
/// `person`: each vault's shared key and, for a person, their own key.
pub fn known_slots(
    kind: SubscriptionKind,
    vaults: &[Arc<Vault>],
    person: Option<&str>,
) -> Vec<VaultSlot> {
    let key = kind.vault_key();
    vaults
        .iter()
        .flat_map(|vault| {
            std::iter::once(key.to_string())
                .chain(person.map(|person| per_user_key(person, key)))
                .map(|key| VaultSlot {
                    vault: Arc::clone(vault),
                    key,
                })
        })
        .collect()
}

/// The key `tier` keeps `kind`'s login under: under `person` for a
/// personal tier, which has none without one.
pub fn slot_key(
    tier: CredentialTier,
    kind: SubscriptionKind,
    person: Option<Uuid>,
) -> Result<String, Miss> {
    let key = kind.vault_key();
    match tier {
        CredentialTier::AgentUser | CredentialTier::GlobalUser => person
            .map(|person| per_user_key(&person.to_string(), key))
            .ok_or(Miss::NoPayer),
        CredentialTier::AgentShared | CredentialTier::SystemShared => Ok(key.to_string()),
    }
}

/// Where `tier` keeps `kind`'s login for `person`, and whose plan it is.
pub fn slot_for(
    tier: CredentialTier,
    kind: SubscriptionKind,
    vaults: &Vaults<'_>,
    person: Option<Uuid>,
    owner: &AgentOwner,
) -> Result<(VaultSlot, LoginOwner), Miss> {
    let whose = match tier {
        CredentialTier::AgentUser | CredentialTier::GlobalUser => {
            LoginOwner::Person(person.ok_or(Miss::NoPayer)?)
        }
        CredentialTier::AgentShared => LoginOwner::Agent(owner.clone()),
        CredentialTier::SystemShared => LoginOwner::Install,
    };
    let vault = vaults.of(tier).ok_or(Miss::Absent)?;
    let slot = VaultSlot {
        vault: Arc::clone(vault),
        key: slot_key(tier, kind, person)?,
    };
    Ok((slot, whose))
}

/// The `kind` login `slot` holds, as `tier` serves it for `owner`.
pub fn read(
    kind: SubscriptionKind,
    tier: CredentialTier,
    slot: VaultSlot,
    owner: LoginOwner,
) -> Result<Login, Miss> {
    let secret = slot
        .vault
        .get(&slot.key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or(Miss::Absent)?;
    let credential = match kind {
        SubscriptionKind::Claude => Credential::Token(secret),
        SubscriptionKind::ChatGpt => {
            let auth = match unstored(&slot) {
                Some(auth) => auth,
                None => AuthJson::parse(&secret).map_err(Miss::Malformed)?,
            };
            if auth.tokens.is_none() {
                return Err(Miss::Malformed(API_KEY_FILE.into()));
            }
            Credential::ChatGpt(auth)
        }
    };
    let key = LoginKey::of(&credential)
        .ok_or_else(|| Miss::Malformed("the login names no ChatGPT account".into()))?;
    Ok(Login {
        kind,
        tier,
        owner,
        credential,
        slot,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_core::logins::cooldown::{CoolsTo, LimitSignal, LimitStatus};
    use crate::hub_core::logins::test_support::{login as chatgpt_login, member_login};
    use std::collections::BTreeSet;
    use uuid::Uuid;
    use workforce_common::model_limit::{ModelRoom, INCLUDED_WINDOW};

    const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";
    const BOB: &str = "0b7f3d52-8f0a-4c2f-9d44-3c1e6a1f4e22";
    const CLAUDE: &str = SubscriptionKind::Claude.vault_key();
    const CHATGPT: &str = SubscriptionKind::ChatGpt.vault_key();

    fn token(login: &Login) -> &str {
        match &login.credential {
            Credential::Token(token) => token,
            Credential::Pooled(id) => id,
            Credential::ChatGpt(_) => panic!("a ChatGPT login"),
        }
    }

    struct Fixture {
        agent: Arc<Vault>,
        global: Arc<Vault>,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let open =
                |name: &str| Arc::new(Vault::open(&dir.path().join(name), "test-key").unwrap());
            Self {
                agent: open("agent.enc"),
                global: open("global.enc"),
                _dir: dir,
            }
        }

        fn vaults(&self) -> Vaults<'_> {
            Vaults {
                agent: Some(&self.agent),
                global: Some(&self.global),
            }
        }

        fn resolve_with(
            &self,
            kind: SubscriptionKind,
            payer: &Payer,
            owner: &AgentOwner,
            policy: &LoginPolicy,
            cooldowns: &CooldownStore,
        ) -> Result<Login, NoLogin> {
            self.resolve_asking(kind, Asks::Unsaid, payer, owner, policy, cooldowns)
        }

        fn resolve_asking(
            &self,
            kind: SubscriptionKind,
            asks: Asks,
            payer: &Payer,
            owner: &AgentOwner,
            policy: &LoginPolicy,
            cooldowns: &CooldownStore,
        ) -> Result<Login, NoLogin> {
            resolve(
                kind,
                asks,
                &self.vaults(),
                payer,
                owner,
                policy,
                cooldowns,
                Utc::now(),
            )
        }

        fn resolve(&self, payer: &Payer, owner: &AgentOwner) -> Result<Login, NoLogin> {
            self.resolve_with(
                SubscriptionKind::Claude,
                payer,
                owner,
                &LoginPolicy::default(),
                &CooldownStore::default(),
            )
        }
    }

    fn person(id: &str) -> Payer {
        Payer::Person(Uuid::parse_str(id).unwrap())
    }

    fn owned_by(id: &str) -> AgentOwner {
        AgentOwner::User(Uuid::parse_str(id).unwrap())
    }

    #[test]
    fn subscription_resolve_prefers_agent_user_over_global_user() {
        let fx = Fixture::new();
        fx.agent
            .set(&format!("users/{ALICE}/{CLAUDE}"), "agent-user-token")
            .unwrap();
        fx.global
            .set(&format!("users/{ALICE}/{CLAUDE}"), "global-user-token")
            .unwrap();
        fx.agent.set(CLAUDE, "shared-token").unwrap();

        let login = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap();
        assert_eq!(token(&login), "agent-user-token");
        assert_eq!(login.tier, CredentialTier::AgentUser);
        assert_eq!(login.slot.key, format!("users/{ALICE}/{CLAUDE}"));

        fx.agent.delete(&format!("users/{ALICE}/{CLAUDE}")).unwrap();
        let login = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap();
        assert_eq!(login.tier, CredentialTier::GlobalUser);
        assert!(Arc::ptr_eq(&login.slot.vault, &fx.global));
    }

    /// A policy that keeps shared logins to the agent's owner.
    fn owner_only() -> LoginPolicy {
        LoginPolicy {
            shared_serves: SharedServes::Owner,
            ..LoginPolicy::default()
        }
    }

    #[test]
    fn subscription_resolve_reaches_global_shared_last_and_never_env() {
        let fx = Fixture::new();
        let err = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap_err();
        assert_eq!(
            err.misses,
            [
                (CredentialTier::AgentUser, Miss::Absent),
                (CredentialTier::GlobalUser, Miss::Absent),
                (CredentialTier::AgentShared, Miss::Absent),
                (CredentialTier::SystemShared, Miss::Absent),
            ],
            "the tiers, and nothing else, are where a login is looked for"
        );

        fx.global.set(CLAUDE, "global-shared-token").unwrap();
        let login = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap();
        assert_eq!(token(&login), "global-shared-token");
        assert_eq!(login.tier, CredentialTier::SystemShared);
        fx.agent.set(CLAUDE, "agent-shared-token").unwrap();
        assert_eq!(
            fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap().tier,
            CredentialTier::AgentShared,
            "the agent's own shared login comes before the install's"
        );

        let without_install = LoginPolicy {
            tiers: vec![CredentialTier::AgentUser, CredentialTier::GlobalUser],
            ..LoginPolicy::default()
        };
        assert!(fx
            .resolve_with(
                SubscriptionKind::Claude,
                &person(ALICE),
                &owned_by(ALICE),
                &without_install,
                &CooldownStore::default(),
            )
            .is_err());
    }

    #[test]
    fn agent_shared_login_serves_anyone_by_default_and_the_owner_when_narrowed() {
        let fx = Fixture::new();
        fx.agent.set(CLAUDE, "alices-plan").unwrap();

        let login = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap();
        assert_eq!(login.tier, CredentialTier::AgentShared);
        assert_eq!(
            login.served(SubscriptionRoute::ClaudeCode, "allan").payer,
            ALICE
        );
        assert_eq!(
            token(&fx.resolve(&person(BOB), &owned_by(ALICE)).unwrap()),
            "alices-plan",
            "where the login is stored decides whom it serves"
        );

        let err = fx
            .resolve_with(
                SubscriptionKind::Claude,
                &person(BOB),
                &owned_by(ALICE),
                &owner_only(),
                &CooldownStore::default(),
            )
            .unwrap_err();
        assert_eq!(
            err.misses[2],
            (
                CredentialTier::AgentShared,
                Miss::NotServed(SharedServes::Owner)
            )
        );
    }

    #[test]
    fn team_owned_agent_shared_serves_team_members() {
        let fx = Fixture::new();
        fx.agent.set(CLAUDE, "team-plan").unwrap();
        let team_id = Uuid::new_v4();
        let team = AgentOwner::Team {
            id: team_id,
            members: BTreeSet::from([Uuid::parse_str(ALICE).unwrap()]),
        };

        let login = fx.resolve(&person(ALICE), &team).unwrap();
        assert_eq!(
            login.served(SubscriptionRoute::ClaudeCode, "allan").payer,
            format!("team:{team_id}")
        );
        assert!(fx
            .resolve_with(
                SubscriptionKind::Claude,
                &person(BOB),
                &team,
                &owner_only(),
                &CooldownStore::default(),
            )
            .is_err());
    }

    #[test]
    fn unidentified_payer_not_served_by_owner_policy() {
        let fx = Fixture::new();
        fx.agent.set(CLAUDE, "alices-plan").unwrap();
        let err = fx
            .resolve_with(
                SubscriptionKind::Claude,
                &Payer::Unidentified("U0123ABCD".into()),
                &owned_by(ALICE),
                &owner_only(),
                &CooldownStore::default(),
            )
            .unwrap_err();
        assert_eq!(
            err.misses,
            [
                (CredentialTier::AgentUser, Miss::NoPayer),
                (CredentialTier::GlobalUser, Miss::NoPayer),
                (
                    CredentialTier::AgentShared,
                    Miss::NotServed(SharedServes::Owner)
                ),
                (
                    CredentialTier::SystemShared,
                    Miss::NotServed(SharedServes::Owner)
                ),
            ]
        );
    }

    #[test]
    fn external_payer_never_served() {
        let fx = Fixture::new();
        fx.agent.set(CLAUDE, "alices-plan").unwrap();
        let anyone = LoginPolicy {
            shared_serves: SharedServes::Anyone,
            ..LoginPolicy::default()
        };
        assert!(fx
            .resolve_with(
                SubscriptionKind::Claude,
                &Payer::External("ext:cust-1".into()),
                &owned_by(ALICE),
                &anyone,
                &CooldownStore::default(),
            )
            .is_err());
    }

    #[test]
    fn unset_payer_served_by_shared_login_only_under_anyone() {
        let fx = Fixture::new();
        fx.agent.set(CLAUDE, "alices-plan").unwrap();
        let narrowed = LoginPolicy {
            shared_serves: SharedServes::AgentUsers,
            ..LoginPolicy::default()
        };
        assert!(fx
            .resolve_with(
                SubscriptionKind::Claude,
                &Payer::Unset,
                &owned_by(ALICE),
                &narrowed,
                &CooldownStore::default(),
            )
            .is_err());
        let login = fx.resolve(&Payer::Unset, &owned_by(ALICE)).unwrap();
        assert_eq!(login.tier, CredentialTier::AgentShared);
    }

    #[test]
    fn sentinel_turn_uses_agent_shared_or_fails_named() {
        let fx = Fixture::new();
        let heartbeat = Payer::Background("heartbeat".into());
        let err = fx.resolve(&heartbeat, &AgentOwner::Unowned).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no Claude login for heartbeat: agent_user no person to look up; \
             global_user no person to look up; agent_shared none stored; \
             system_shared none stored"
        );

        fx.agent.set(CLAUDE, "agent-plan").unwrap();
        let login = fx.resolve(&heartbeat, &AgentOwner::Unowned).unwrap();
        assert_eq!(login.tier, CredentialTier::AgentShared);
        assert_eq!(
            login.served(SubscriptionRoute::ClaudeCode, "allan").payer,
            "agent:allan"
        );
    }

    #[test]
    fn cooling_login_skipped_and_reported_with_reset() {
        let fx = Fixture::new();
        fx.agent
            .set(&format!("users/{ALICE}/{CLAUDE}"), "alice-token")
            .unwrap();
        fx.agent.set(CLAUDE, "alices-shared").unwrap();
        let cooldowns = CooldownStore::default();
        let now = Utc::now();
        let reset = now + chrono::TimeDelta::hours(2);
        let alice = fx.resolve(&person(ALICE), &owned_by(ALICE)).unwrap();
        cooldowns.note(
            &alice.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: Some("five_hour".into()),
            },
            now,
        );

        let login = fx
            .resolve_with(
                SubscriptionKind::Claude,
                &person(ALICE),
                &owned_by(ALICE),
                &LoginPolicy::default(),
                &cooldowns,
            )
            .unwrap();
        assert_eq!(login.tier, CredentialTier::AgentShared);

        fx.agent.delete(CLAUDE).unwrap();
        let err = fx
            .resolve_with(
                SubscriptionKind::Claude,
                &person(ALICE),
                &owned_by(ALICE),
                &LoginPolicy::default(),
                &cooldowns,
            )
            .unwrap_err();
        assert_eq!(err.cooling_until(), Some(reset));
        assert_eq!(
            err.misses[0],
            (CredentialTier::AgentUser, Miss::Cooling { until: reset })
        );
    }

    fn resolve_chatgpt(
        fx: &Fixture,
        payer: &Payer,
        cooldowns: &CooldownStore,
    ) -> Result<Login, NoLogin> {
        fx.resolve_with(
            SubscriptionKind::ChatGpt,
            payer,
            &owned_by(ALICE),
            &LoginPolicy::default(),
            cooldowns,
        )
    }

    #[test]
    fn chatgpt_fingerprint_survives_refresh() {
        let fx = Fixture::new();
        let key = format!("users/{ALICE}/{CHATGPT}");
        fx.agent
            .set(&key, &chatgpt_login("acct-9", "a", "rt-0"))
            .unwrap();
        let cooldowns = CooldownStore::default();
        let before = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        fx.agent
            .set(&key, &chatgpt_login("acct-9", "b", "rt-1"))
            .unwrap();
        let after = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        assert_eq!(before.key, after.key);
        assert_eq!(before.key.fingerprint, "acct-9:user-1");
    }

    #[test]
    fn team_members_on_one_account_cool_apart() {
        let fx = Fixture::new();
        let workspace = "acct-team";
        for (who, member) in [(ALICE, "user-alice"), (BOB, "user-bob")] {
            fx.agent
                .set(
                    &format!("users/{who}/{CHATGPT}"),
                    &member_login(workspace, member, who, "rt-0"),
                )
                .unwrap();
        }
        let cooldowns = CooldownStore::default();
        let now = Utc::now();
        let alice = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        cooldowns.note(
            &alice.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(now + chrono::TimeDelta::hours(1)),
                window: None,
            },
            now,
        );
        assert!(resolve_chatgpt(&fx, &person(ALICE), &cooldowns).is_err());
        let bob = resolve_chatgpt(&fx, &person(BOB), &cooldowns)
            .expect("one member's limit leaves the workspace's other members served");
        assert_ne!(bob.key, alice.key);
    }

    #[test]
    fn a_dead_login_is_skipped_until_its_slot_holds_another() {
        let fx = Fixture::new();
        let own = format!("users/{ALICE}/{CHATGPT}");
        fx.agent
            .set(&own, &chatgpt_login("acct-a", "a", "rt-dead"))
            .unwrap();
        fx.agent
            .set(CHATGPT, &chatgpt_login("acct-shared", "s", "rt-s"))
            .unwrap();
        let cooldowns = CooldownStore::default();
        let dead = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        assert_eq!(dead.tier, CredentialTier::AgentUser);
        cooldowns.note_dead(&dead.slot, &dead.credential.fingerprint());

        let fallback = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        assert_eq!(fallback.tier, CredentialTier::AgentShared);
        fx.agent.delete(CHATGPT).unwrap();
        let err = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap_err();
        assert_eq!(err.misses[0], (CredentialTier::AgentUser, Miss::Invalid));

        fx.agent
            .set(&own, &chatgpt_login("acct-a", "a2", "rt-new-sign-in"))
            .unwrap();
        let signed_in = resolve_chatgpt(&fx, &person(ALICE), &cooldowns).unwrap();
        assert_eq!(signed_in.tier, CredentialTier::AgentUser);
    }

    #[test]
    fn system_shared_serves_an_agent_as_its_shared_serves_admits() {
        let fx = Fixture::new();
        fx.global.set(CLAUDE, "install-plan").unwrap();
        let resolve = |payer: &Payer, policy: &LoginPolicy| {
            fx.resolve_with(
                SubscriptionKind::Claude,
                payer,
                &owned_by(ALICE),
                policy,
                &CooldownStore::default(),
            )
        };

        let login = resolve(&person(BOB), &LoginPolicy::default()).unwrap();
        assert_eq!(login.tier, CredentialTier::SystemShared);
        assert_eq!(
            login.served(SubscriptionRoute::ClaudeCode, "allan").payer,
            "install"
        );
        assert_eq!(
            resolve(&person(BOB), &owner_only())
                .unwrap_err()
                .misses
                .last(),
            Some(&(
                CredentialTier::SystemShared,
                Miss::NotServed(SharedServes::Owner)
            ))
        );
        assert_eq!(
            resolve(&person(ALICE), &owner_only()).unwrap().tier,
            CredentialTier::SystemShared
        );
    }

    #[test]
    fn login_state_reports_cooling_dead_malformed_and_absent() {
        let fx = Fixture::new();
        let alice = Uuid::parse_str(ALICE).ok();
        let cooldowns = CooldownStore::default();
        let now = Utc::now();
        let state = |tier, cooldowns: &CooldownStore| {
            login_state(
                SubscriptionKind::ChatGpt,
                tier,
                &fx.vaults(),
                alice,
                &AgentOwner::Unowned,
                cooldowns,
                now,
            )
        };
        assert_eq!(
            state(CredentialTier::AgentUser, &cooldowns).unwrap_err(),
            Miss::Absent
        );
        assert_eq!(
            login_state(
                SubscriptionKind::ChatGpt,
                CredentialTier::GlobalUser,
                &fx.vaults(),
                None,
                &AgentOwner::Unowned,
                &cooldowns,
                now,
            )
            .unwrap_err(),
            Miss::NoPayer
        );

        fx.agent.set(CHATGPT, "{not json").unwrap();
        assert!(matches!(
            state(CredentialTier::AgentShared, &cooldowns).unwrap_err(),
            Miss::Malformed(_)
        ));

        fx.global
            .set(CHATGPT, &chatgpt_login("acct-i", "a", "rt-0"))
            .unwrap();
        let install = state(CredentialTier::SystemShared, &cooldowns).unwrap();
        assert_eq!(install.owner, LoginOwner::Install);
        let reset = now + chrono::TimeDelta::hours(3);
        cooldowns.note(
            &install.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: None,
            },
            now,
        );
        assert_eq!(
            state(CredentialTier::SystemShared, &cooldowns).unwrap_err(),
            Miss::Cooling { until: reset }
        );
        let dead = CooldownStore::default();
        dead.note_dead(&install.slot, &install.credential.fingerprint());
        assert_eq!(
            state(CredentialTier::SystemShared, &dead).unwrap_err(),
            Miss::Invalid
        );
    }

    #[test]
    fn a_reading_with_room_taken_since_a_refusal_ends_its_cooling() {
        use workforce_common::usage::Window;
        let fx = Fixture::new();
        let account = format!("acct-{}", Uuid::new_v4());
        fx.global
            .set(CHATGPT, &chatgpt_login(&account, "a", "rt-0"))
            .unwrap();
        let cooldowns = CooldownStore::default();
        let now = Utc::now();
        let state = || {
            login_state(
                SubscriptionKind::ChatGpt,
                CredentialTier::SystemShared,
                &fx.vaults(),
                None,
                &AgentOwner::Unowned,
                &cooldowns,
                now,
            )
        };
        let login = state().unwrap();
        let reset = now + chrono::TimeDelta::hours(3);
        let noted = now - chrono::TimeDelta::minutes(10);
        cooldowns.note(
            &login.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: None,
            },
            noted,
        );
        let week = |used| Window {
            used_percent: used,
            resets_at: Some(reset),
            minutes: 10_080,
        };
        let guard = crate::hub_core::plan_guard::PlanGuard::global();
        guard.observe(&login, &[week(20.0)], noted - chrono::TimeDelta::minutes(1));
        assert_eq!(
            state().unwrap_err(),
            Miss::Cooling { until: reset },
            "read before it was refused"
        );
        guard.observe(
            &login,
            &[week(100.0)],
            noted + chrono::TimeDelta::minutes(1),
        );
        assert_eq!(
            state().unwrap_err(),
            Miss::Cooling { until: reset },
            "still full"
        );
        guard.observe(&login, &[week(20.0)], noted + chrono::TimeDelta::minutes(2));
        assert_eq!(state().unwrap().key, login.key, "room since");
        assert_eq!(
            cooldowns.until(&login.key, now),
            None,
            "the cooldown is gone"
        );
    }

    #[test]
    fn a_workspace_members_room_never_ends_another_members_cooling() {
        use workforce_common::usage::Window;
        let fx = Fixture::new();
        let account = format!("acct-{}", Uuid::new_v4());
        fx.global
            .set(
                &per_user_key(ALICE, CHATGPT),
                &member_login(&account, "alice", "a", "rt-a"),
            )
            .unwrap();
        fx.global
            .set(
                &per_user_key(BOB, CHATGPT),
                &member_login(&account, "bob", "b", "rt-b"),
            )
            .unwrap();
        let cooldowns = CooldownStore::default();
        let now = Utc::now();
        let state = |person: &str| {
            login_state(
                SubscriptionKind::ChatGpt,
                CredentialTier::GlobalUser,
                &fx.vaults(),
                Uuid::parse_str(person).ok(),
                &AgentOwner::Unowned,
                &cooldowns,
                now,
            )
        };
        let (alice, bob) = (state(ALICE).unwrap(), state(BOB).unwrap());
        let reset = now + chrono::TimeDelta::hours(3);
        let noted = now - chrono::TimeDelta::minutes(10);
        cooldowns.note(
            &bob.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: None,
            },
            noted,
        );
        let room = [Window {
            used_percent: 20.0,
            resets_at: Some(reset),
            minutes: 10_080,
        }];
        let guard = crate::hub_core::plan_guard::PlanGuard::global();
        guard.observe(&alice, &room, noted + chrono::TimeDelta::minutes(1));
        assert_eq!(state(BOB).unwrap_err(), Miss::Cooling { until: reset });
        guard.observe(&bob, &room, noted + chrono::TimeDelta::minutes(2));
        assert_eq!(state(BOB).unwrap().key, bob.key);
    }

    #[test]
    fn every_login_of_a_kind_the_vaults_hold_is_listed_as_whose_it_is() {
        let fx = Fixture::new();
        fx.global
            .set(CHATGPT, &chatgpt_login("acct-h1", "a", "rt-0"))
            .unwrap();
        fx.global
            .set(
                &per_user_key(ALICE, CHATGPT),
                &chatgpt_login("acct-h2", "b", "rt-0"),
            )
            .unwrap();
        fx.agent
            .set(CHATGPT, &chatgpt_login("acct-h3", "c", "rt-0"))
            .unwrap();
        fx.agent
            .set(&per_user_key(BOB, CHATGPT), "{not json")
            .unwrap();
        fx.agent.set(CLAUDE, "claude-token").unwrap();
        let vaults = [Arc::clone(&fx.global), Arc::clone(&fx.agent)];
        let mut held: Vec<(CredentialTier, LoginOwner, String)> =
            held(SubscriptionKind::ChatGpt, &vaults, Some(&fx.global))
                .into_iter()
                .map(|l| (l.tier, l.owner, l.key.fingerprint))
                .collect();
        held.sort_by(|a, b| a.2.cmp(&b.2));
        assert_eq!(
            held,
            vec![
                (
                    CredentialTier::SystemShared,
                    LoginOwner::Install,
                    "acct-h1:user-1".to_string()
                ),
                (
                    CredentialTier::GlobalUser,
                    LoginOwner::Person(Uuid::parse_str(ALICE).unwrap()),
                    "acct-h2:user-1".to_string()
                ),
                (
                    CredentialTier::AgentShared,
                    LoginOwner::Agent(AgentOwner::Unowned),
                    "acct-h3:user-1".to_string()
                ),
            ],
            "a broken sign-in and another kind's are not listed"
        );
    }

    #[test]
    fn chatgpt_api_key_file_is_not_a_subscription_login() {
        let fx = Fixture::new();
        fx.agent
            .set(
                CHATGPT,
                r#"{"OPENAI_API_KEY":concat!("sk-pro", "j-0123456789abcdefghij")}"#,
            )
            .unwrap();
        let err = fx
            .resolve_with(
                SubscriptionKind::ChatGpt,
                &Payer::Background("heartbeat".into()),
                &AgentOwner::Unowned,
                &LoginPolicy::default(),
                &CooldownStore::default(),
            )
            .unwrap_err();
        assert!(matches!(
            err.misses[2],
            (CredentialTier::AgentShared, Miss::Malformed(_))
        ));
    }

    /// The person's accounts as Desk would offer them, whose calls they
    /// serve, and what each was told back and asked for.
    struct Pool {
        accounts: Vec<(&'static str, &'static str, Option<DateTime<Utc>>)>,
        person: Uuid,
        told: parking_lot::Mutex<Vec<(String, DateTime<Utc>)>>,
        /// When each was refused, as told.
        told_at: parking_lot::Mutex<Vec<DateTime<Utc>>>,
        /// What each cools to, as told.
        told_to: parking_lot::Mutex<Vec<CoolsTo>>,
        /// When each was last signed in or served, as Desk would say.
        cleared: parking_lot::Mutex<std::collections::HashMap<String, DateTime<Utc>>>,
        /// Which were told a call on them succeeded.
        served: parking_lot::Mutex<Vec<String>>,
        /// Whose tokens were read.
        read: parking_lot::Mutex<Vec<String>>,
        /// The models each is held for, kept as Desk keeps them.
        held: parking_lot::Mutex<Vec<(String, ModelHold)>>,
        /// Whether each one's extra usage is on, as Desk would say.
        extra: parking_lot::Mutex<std::collections::HashMap<String, ExtraUsage>>,
        /// What each was told a call reported.
        reported: parking_lot::Mutex<Vec<(String, Vec<ModelRoom>, Option<ExtraUsage>)>>,
    }

    impl Pool {
        fn of(accounts: Vec<(&'static str, &'static str, Option<DateTime<Utc>>)>) -> Arc<Self> {
            Arc::new(Self {
                accounts,
                person: Uuid::parse_str(ALICE).unwrap(),
                told: parking_lot::Mutex::new(Vec::new()),
                told_at: parking_lot::Mutex::new(Vec::new()),
                told_to: parking_lot::Mutex::new(Vec::new()),
                cleared: parking_lot::Mutex::new(std::collections::HashMap::new()),
                served: parking_lot::Mutex::new(Vec::new()),
                read: parking_lot::Mutex::new(Vec::new()),
                held: parking_lot::Mutex::new(Vec::new()),
                extra: parking_lot::Mutex::new(std::collections::HashMap::new()),
                reported: parking_lot::Mutex::new(Vec::new()),
            })
        }
    }

    impl super::super::install_pool::InstallPool for Pool {
        fn claude_accounts(&self) -> Vec<super::super::install_pool::PoolAccount> {
            self.accounts
                .iter()
                .map(
                    |(id, _, full_until)| super::super::install_pool::PoolAccount {
                        id: (*id).into(),
                        full_until: *full_until,
                        cleared_at: self.cleared.lock().get(*id).copied(),
                        held: self
                            .held
                            .lock()
                            .iter()
                            .filter(|(held, _)| held == id)
                            .map(|(_, hold)| hold.clone())
                            .collect(),
                        extra_usage: self.extra.lock().get(*id).copied().unwrap_or_default(),
                    },
                )
                .collect()
        }
        /// An account whose token is empty can't be read.
        fn token(&self, id: &str) -> Option<String> {
            self.read.lock().push(id.to_string());
            self.accounts
                .iter()
                .find(|(i, _, _)| *i == id)
                .map(|(_, t, _)| (*t).to_string())
                .filter(|t| !t.is_empty())
        }
        fn serves(&self, person: Uuid) -> bool {
            person == self.person
        }
        fn cooling(&self, id: &str, until: DateTime<Utc>, at: DateTime<Utc>, to: CoolsTo) {
            self.told.lock().push((id.into(), until));
            self.told_at.lock().push(at);
            self.told_to.lock().push(to);
        }
        fn served(&self, id: &str, _at: DateTime<Utc>) {
            self.served.lock().push(id.into());
        }
        fn model_held(&self, id: &str, hold: &ModelHold) -> bool {
            self.held.lock().push((id.into(), hold.clone()));
            true
        }
        fn reported(
            &self,
            id: &str,
            room: &[ModelRoom],
            extra: Option<ExtraUsage>,
            _began: DateTime<Utc>,
        ) {
            self.reported.lock().push((id.into(), room.to_vec(), extra));
        }
    }

    fn install_policy() -> LoginPolicy {
        LoginPolicy {
            tiers: vec![CredentialTier::GlobalUser, CredentialTier::SystemShared],
            shared_serves: SharedServes::Anyone,
        }
    }

    /// A call for `payer` on an agent `owner` owns, with `pool` registered
    /// on the fixture's hub.
    fn pooled_for(
        f: &Fixture,
        pool: &Arc<Pool>,
        payer: &Payer,
        owner: &AgentOwner,
        policy: &LoginPolicy,
        cooldowns: &CooldownStore,
    ) -> Result<Login, NoLogin> {
        super::super::install_pool::set(
            &f.global,
            Some(Arc::clone(pool) as Arc<dyn super::super::install_pool::InstallPool>),
        );
        f.resolve_with(SubscriptionKind::Claude, payer, owner, policy, cooldowns)
    }

    fn alice() -> Payer {
        Payer::Person(Uuid::parse_str(ALICE).unwrap())
    }

    #[test]
    fn the_persons_own_calls_move_to_the_next_of_their_accounts_at_a_limit() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let pool = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", None),
            ("gmail", "sk-ant-oat01-gmail", None),
        ]);
        let call = |pool: &Arc<Pool>| {
            pooled_for(
                &f,
                pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        // No vault login: the default account first, named by its id alone.
        let first = call(&pool).unwrap();
        assert!(matches!(&first.credential, Credential::Pooled(id) if id == "starmoire"));
        assert_eq!(first.tier, CredentialTier::SystemShared);
        assert_eq!(
            first.owner,
            LoginOwner::Person(Uuid::parse_str(ALICE).unwrap()),
            "the person's plan, on its cost row"
        );
        assert!(
            pool.read.lock().is_empty(),
            "no token is read to resolve a login"
        );
        // Refused at its limit: the next account serves, and Desk is told.
        let reset = Utc::now() + chrono::Duration::days(3);
        cooldowns.note(
            &first.key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: None,
            },
            Utc::now(),
        );
        let next = call(&pool).unwrap();
        assert!(matches!(&next.credential, Credential::Pooled(id) if id == "gmail"));
        assert_eq!(
            pool.told.lock().clone(),
            vec![("starmoire".to_string(), reset)]
        );
        // A vault login of the install's own serves before the pool.
        f.global.set(CLAUDE, "sk-ant-oat01-install").unwrap();
        assert_eq!(token(&call(&pool).unwrap()), "sk-ant-oat01-install");
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn an_account_desk_knows_is_full_is_skipped_and_all_full_says_when_one_frees() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let soon = Utc::now() + chrono::Duration::hours(2);
        let later = Utc::now() + chrono::Duration::days(4);
        let call = |pool: &Arc<Pool>| {
            pooled_for(
                &f,
                pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        let pool = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", Some(later)),
            ("gmail", "sk-ant-oat01-gmail", None),
        ]);
        assert!(
            matches!(&call(&pool).unwrap().credential, Credential::Pooled(id) if id == "gmail")
        );
        assert!(pool.told.lock().is_empty(), "Desk already knew");
        let full = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", Some(later)),
            ("gmail", "sk-ant-oat01-gmail", Some(soon)),
        ]);
        assert_eq!(call(&full).unwrap_err().cooling_until(), Some(soon));
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn desks_word_that_an_account_is_full_is_never_cooled_here_so_it_cant_outlive_desks() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let later = Utc::now() + chrono::Duration::days(4);
        let call = |pool: &Arc<Pool>| {
            pooled_for(
                &f,
                pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        let full = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", Some(later)),
            ("gmail", "sk-ant-oat01-gmail", None),
        ]);
        assert!(
            matches!(&call(&full).unwrap().credential, Credential::Pooled(id) if id == "gmail")
        );
        let key = super::super::install_pool::login_key("starmoire");
        assert_eq!(cooldowns.until(&key, Utc::now()), None, "not cooled here");
        assert!(full.told.lock().is_empty(), "nothing told back");
        // Desk no longer says so (signed in again, a success): it serves.
        let room = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", None),
            ("gmail", "sk-ant-oat01-gmail", None),
        ]);
        assert!(
            matches!(&call(&room).unwrap().credential, Credential::Pooled(id) if id == "starmoire")
        );
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn a_refusal_is_told_with_its_own_time_and_ends_at_the_accounts_next_sign_in() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let call = |pool: &Arc<Pool>| {
            pooled_for(
                &f,
                pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        let pool = Pool::of(vec![
            ("starmoire", "sk-ant-oat01-starmoire", None),
            ("gmail", "sk-ant-oat01-gmail", None),
        ]);
        let refused_at = Utc::now() - chrono::Duration::hours(2);
        let reset = Utc::now() + chrono::Duration::days(2);
        let key = super::super::install_pool::login_key("starmoire");
        cooldowns.note(
            &key,
            &LimitSignal {
                status: LimitStatus::Rejected,
                resets_at: Some(reset),
                window: Some("seven_day".into()),
            },
            refused_at,
        );
        assert!(
            matches!(&call(&pool).unwrap().credential, Credential::Pooled(id) if id == "gmail")
        );
        assert_eq!(
            pool.told_at.lock().clone(),
            vec![refused_at],
            "as of when it was refused, not now"
        );
        assert_eq!(pool.told_to.lock().clone(), vec![CoolsTo::Reset]);
        // The next is refused with no reset said: Desk is told so, never
        // that the limit ends when a call here tries it again.
        let next = super::super::install_pool::login_key("gmail");
        let unsaid = LimitSignal {
            status: LimitStatus::Rejected,
            resets_at: None,
            window: None,
        };
        cooldowns.note(&next, &unsaid, Utc::now());
        assert!(call(&pool).is_err());
        let told: Vec<_> = pool.told.lock().iter().map(|(id, _)| id.clone()).collect();
        let to = pool.told_to.lock().clone();
        assert_eq!(
            (told.last().map(String::as_str), to.last()),
            (Some("gmail"), Some(&CoolsTo::Unsaid))
        );
        // Signed in again since (or a call on it succeeded): over here too.
        pool.cleared.lock().insert(
            "starmoire".into(),
            refused_at + chrono::Duration::minutes(1),
        );
        assert!(
            matches!(&call(&pool).unwrap().credential, Credential::Pooled(id) if id == "starmoire")
        );
        assert_eq!(cooldowns.until(&key, Utc::now()), None);
        super::super::install_pool::set(&f.global, None);
    }

    /// A pool account its provider turned away is skipped, said with whose
    /// it is, and tried again as soon as it is signed in again: its slot
    /// holds the same value either way, so the sign-in is what clears it.
    #[test]
    fn a_turned_away_pool_account_names_whose_it_is_and_ends_at_its_next_sign_in() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let call = |pool: &Arc<Pool>| {
            pooled_for(
                &f,
                pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        let pool = Pool::of(vec![("starmoire", "sk-ant-oat01-starmoire", None)]);
        let slot = VaultSlot {
            vault: Arc::clone(&f.global),
            key: super::super::install_pool::slot_key("starmoire"),
        };
        let value = Credential::Pooled("starmoire".into()).fingerprint();
        cooldowns.note_refused(
            &slot,
            &value,
            "its organisation has turned off Claude Code access",
            Some("kim@example.com, Acme".into()),
            Utc::now() + super::super::cooldown::REFUSED_RECHECK,
        );
        let err = call(&pool).unwrap_err();
        assert!(
            err.to_string().contains(
                "system_shared (kim@example.com, Acme) was refused: its organisation has turned off Claude Code access"
            ),
            "{err}"
        );
        // Signed in again since: tried at once, not at the re-check.
        pool.cleared.lock().insert(
            "starmoire".into(),
            Utc::now() + chrono::Duration::seconds(1),
        );
        assert!(
            matches!(&call(&pool).unwrap().credential, Credential::Pooled(id) if id == "starmoire")
        );
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn a_failed_rounds_notice_that_is_no_plan_limit_only_passes_the_login_over() {
        let f = Fixture::new();
        let pool = Pool::of(vec![("seatless", "sk-ant-oat01-seatless", None)]);
        let login = pooled_for(
            &f,
            &pool,
            &alice(),
            &AgentOwner::Unowned,
            &install_policy(),
            &CooldownStore::default(),
        )
        .unwrap();
        let read = |five: f64, week: f64| {
            [(300, five), (10_080, week)]
                .map(|(minutes, used_percent)| workforce_common::usage::Window {
                    used_percent,
                    resets_at: None,
                    minutes,
                })
                .to_vec()
        };
        let credit = "You're out of extra usage";
        let streamed = LimitSignal {
            status: LimitStatus::Rejected,
            resets_at: None,
            window: Some("overage".into()),
        };
        for (notice, limit, usage, to) in [
            (
                "Your seat type doesn't include access to this model",
                None,
                Vec::new(),
                CoolsTo::Passing,
            ),
            (credit, None, Vec::new(), CoolsTo::Credit),
            // Spent while a plan window is full, or while each has room.
            (credit, None, read(100.0, 40.0), CoolsTo::Credit),
            (credit, None, read(99.0, 40.0), CoolsTo::Passing),
            ("", Some(streamed), read(20.0, 40.0), CoolsTo::Passing),
        ] {
            let round = RoundEnd {
                limit,
                usage,
                failed: true,
                succeeded: false,
                started_at: Utc::now(),
                model: Some("fable"),
                report: None,
                notice,
                stderr_tail: "",
                failure_line: String::new(),
            };
            assert!(login.settle(&round, "desk").is_some());
            let store = CooldownStore::global();
            assert_eq!(store.cools_to(&login.key), Some(to), "{notice}");
            store.clear_since(&login.key, Utc::now() + chrono::Duration::seconds(1));
        }
        super::super::install_pool::set(&f.global, None);
    }

    /// A round on `model` refused with `notice`, its stream naming `window`
    /// (`None`: no limit event), which resets at `resets_at`.
    fn stopped<'a>(
        model: Option<&'a str>,
        window: Option<&str>,
        resets_at: Option<DateTime<Utc>>,
        notice: &'a str,
    ) -> RoundEnd<'a> {
        RoundEnd {
            limit: window.map(|window| LimitSignal {
                status: LimitStatus::Rejected,
                resets_at,
                window: Some(window.into()),
            }),
            usage: Vec::new(),
            failed: true,
            succeeded: false,
            started_at: Utc::now(),
            model,
            report: None,
            notice,
            stderr_tail: "",
            failure_line: String::new(),
        }
    }

    /// A login of its own token, so tests sharing the global store don't
    /// meet on one key.
    fn own_login() -> Login {
        crate::hub_core::logins::test_support::claude_login(&format!(
            "sk-ant-oat01-{}",
            Uuid::new_v4().simple()
        ))
    }

    #[test]
    fn a_stop_holds_one_model_only_when_its_window_and_the_model_are_known() {
        const FABLE: &str = "You've reached your Fable 5 limit";
        let reset = Utc::now() + chrono::Duration::days(3);
        let store = CooldownStore::global();
        for (model, window, notice, held) in [
            // The window that doesn't say which model: its notice does, else
            // the call does.
            (None, INCLUDED_WINDOW, FABLE, Some("fable")),
            (Some("opus"), INCLUDED_WINDOW, FABLE, Some("fable")),
            (Some("claude-fable-5-2"), INCLUDED_WINDOW, "", Some("fable")),
            // Windows that name their model.
            (None, "seven_day_opus", "", Some("opus")),
            (Some("sonnet"), "seven_day_sonnet", "", Some("sonnet")),
            // No model known, a window not known, or the plan's own.
            (None, INCLUDED_WINDOW, "", None),
            (Some("default"), INCLUDED_WINDOW, "", None),
            (Some("fable"), "seven_day_something_new", "", None),
            (Some("fable"), "seven_day", FABLE, None),
            (Some("fable"), "five_hour", "", None),
        ] {
            let login = own_login();
            let err = login
                .settle(&stopped(model, Some(window), Some(reset), notice), "desk")
                .unwrap();
            let case = format!("{model:?} on {window}: {err}");
            let now = Utc::now();
            match held {
                Some(family) => {
                    assert_eq!(store.until(&login.key, now), None, "{case}");
                    let hold = store
                        .held_for(&login.key, Asks::of(Some(family)), now)
                        .expect(&case);
                    assert_eq!((hold.until, hold.said), (reset, true), "{case}");
                    assert!(store
                        .held_for(&login.key, Asks::of(Some("haiku")), now)
                        .is_none());
                    assert!(store.held_for(&login.key, Asks::Unsaid, now).is_some());
                    assert!(store.held_for(&login.key, Asks::Any, now).is_none());
                    assert!(err.to_string().contains(&family_name(family)), "{case}");
                }
                None => {
                    assert_eq!(store.until(&login.key, now), Some(reset), "{case}");
                    assert!(store.held_for(&login.key, Asks::Unsaid, now).is_none());
                }
            }
        }
    }

    #[test]
    fn a_model_that_needs_credits_is_held_for_a_week_with_no_reset_told() {
        let login = own_login();
        let round = stopped(Some("fable"), None, None, "Fable 5 requires usage credits");
        let err = login.settle(&round, "desk").unwrap();
        assert!(
            matches!(&err, SubscriptionError::LimitReached { until: None, model: Some(m), .. } if m == "fable"),
            "{err}"
        );
        let (store, now) = (CooldownStore::global(), Utc::now());
        assert_eq!(store.until(&login.key, now), None, "the login isn't cooled");
        let hold = store
            .held_for(&login.key, Asks::of(Some("fable")), now)
            .unwrap();
        assert!(!hold.said);
        assert!(hold.until > now + CREDITS_HOLD - chrono::Duration::minutes(1));
        let miss = at_limit(Some(hold), None).unwrap();
        assert!(miss.to_string().contains("no reset said"), "{miss}");
        let none = NoLogin {
            kind: SubscriptionKind::Claude,
            payer: Payer::Unset,
            misses: vec![(CredentialTier::SystemShared, miss)],
        };
        assert!(none.frees_up().is_some_and(|f| !f.told));
        // A plan window refused beside it is the plan's.
        let login = own_login();
        let reset = now + chrono::Duration::hours(3);
        let round = stopped(
            Some("fable"),
            Some("five_hour"),
            Some(reset),
            "Fable 5 requires usage credits",
        );
        login.settle(&round, "desk").unwrap();
        assert_eq!(store.until(&login.key, now), Some(reset));
    }

    #[test]
    fn a_models_window_with_no_reset_said_is_tried_again_soon_and_bars_sessions_longer() {
        let login = own_login();
        let round = stopped(
            None,
            Some(INCLUDED_WINDOW),
            None,
            "You've reached your Fable 5 limit",
        );
        login.settle(&round, "desk").unwrap();
        let (store, now) = (CooldownStore::global(), Utc::now());
        let fable = Asks::of(Some("fable"));
        let hold = store.held_for(&login.key, fable, now).unwrap();
        assert!(!hold.said);
        let later = now + chrono::Duration::minutes(16);
        assert!(store.held_for(&login.key, fable, later).is_none());
        assert!(hold.bars(later), "as Desk counts it");
    }

    #[test]
    fn a_hold_outlives_a_served_call_and_ends_at_a_report_of_room() {
        let login = own_login();
        let reset = Utc::now() + chrono::Duration::days(3);
        let round = stopped(Some("fable"), Some(INCLUDED_WINDOW), Some(reset), "");
        login.settle(&round, "desk").unwrap();
        let held = || {
            CooldownStore::global()
                .held_for(&login.key, Asks::of(Some("fable")), Utc::now())
                .is_some()
        };
        let report = |used: f64| {
            let mut report = ClaudeReport::default();
            report.hear(&serde_json::json!({
                "type": "rate_limit_event",
                "rate_limit_info": {"status": "allowed", "unifiedWindows": {
                    INCLUDED_WINDOW: {"utilization": used}}},
            }));
            report
        };
        let (full, room) = (report(1.0), report(0.4));
        let served = |model, report| RoundEnd {
            limit: None,
            failed: false,
            succeeded: true,
            started_at: Utc::now(),
            model: Some(model),
            report,
            ..stopped(None, None, None, "")
        };
        for round in [
            served("fable", None),
            served("fable", Some(&full)),
            // The window has room, but the call doesn't say for which model.
            served("opus", Some(&room)),
        ] {
            assert!(login.settle(&round, "desk").is_none());
            assert!(held(), "extra usage may have paid for it");
        }
        // Begun before the refusal: it says nothing of it.
        let early = RoundEnd {
            started_at: Utc::now() - chrono::Duration::hours(1),
            ..served("fable", Some(&room))
        };
        login.settle(&early, "desk");
        assert!(held());
        login.settle(&served("fable", Some(&room)), "desk");
        assert!(!held(), "room for that model ends it");
    }

    #[test]
    fn a_call_on_the_held_model_goes_to_the_next_account_and_others_stay() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let pool = Pool::of(vec![
            ("held-one", "sk-ant-oat01-held-one", None),
            ("held-two", "sk-ant-oat01-held-two", None),
        ]);
        super::super::install_pool::set(
            &f.global,
            Some(Arc::clone(&pool) as Arc<dyn super::super::install_pool::InstallPool>),
        );
        let call = |asks: Asks| {
            f.resolve_asking(
                SubscriptionKind::Claude,
                asks,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        let on = |asks: Asks| token(&call(asks).unwrap()).to_string();
        let (fable, opus) = (Asks::of(Some("fable")), Asks::of(Some("claude-opus-5-6")));
        let reset = Utc::now() + chrono::Duration::days(3);
        let first = call(fable).unwrap();
        assert_eq!(token(&first), "held-one");
        first
            .settle(
                &stopped(Some("fable"), Some(INCLUDED_WINDOW), Some(reset), ""),
                "desk",
            )
            .unwrap();
        assert!(pool.told.lock().is_empty(), "Desk isn't told it is full");
        assert!(
            CooldownStore::global()
                .held_for(&first.key, fable, Utc::now())
                .is_none(),
            "Desk alone keeps it"
        );
        assert_eq!(on(fable), "held-two");
        assert_eq!(on(opus), "held-one", "another model stays");
        assert_eq!(on(Asks::Any), "held-one", "the login itself serves");
        assert_eq!(on(Asks::Unsaid), "held-two", "it may be the held one");
        // Every account held: the call says so, and when it could go on.
        let sooner = Utc::now() + chrono::Duration::days(1);
        call(fable)
            .unwrap()
            .settle(
                &stopped(Some("fable"), Some(INCLUDED_WINDOW), Some(sooner), ""),
                "desk",
            )
            .unwrap();
        let err = call(fable).unwrap_err();
        assert_eq!(err.cooling_until(), Some(sooner), "{err}");
        assert!(err.to_string().contains("Fable limit"), "{err}");
        assert_eq!(on(opus), "held-one");
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn past_a_held_login_one_known_to_have_extra_usage_off_comes_first() {
        let f = Fixture::new();
        let ids = ["extra-held", "extra-second", "extra-third"];
        let pool = Pool::of(ids.map(|id| (id, "sk-ant-oat01-extra", None)).to_vec());
        super::super::install_pool::set(
            &f.global,
            Some(Arc::clone(&pool) as Arc<dyn super::super::install_pool::InstallPool>),
        );
        let hold = ModelHold {
            model: "fable".into(),
            window: Some(INCLUDED_WINDOW.into()),
            until: Utc::now() + chrono::Duration::days(3),
            said: true,
            at: Utc::now(),
            over_at: None,
        };
        pool.held.lock().push(("extra-held".into(), hold.clone()));
        let cooldowns = CooldownStore::default();
        let on = |model: &str| {
            let login = f
                .resolve_asking(
                    SubscriptionKind::Claude,
                    Asks::of(Some(model)),
                    &alice(),
                    &AgentOwner::Unowned,
                    &install_policy(),
                    &cooldowns,
                )
                .unwrap();
            token(&login).to_string()
        };
        use ExtraUsage::{Off, On, Unknown};
        // A reading too old to trust reaches here as unknown: Desk says so.
        for (second, third, fable) in [
            (Off, Off, "extra-second"),
            (On, Off, "extra-third"),
            (Unknown, Off, "extra-third"),
            (Off, Unknown, "extra-second"),
            // None known to be off: on to the next, as for any call.
            (On, Unknown, "extra-second"),
            (Unknown, On, "extra-second"),
        ] {
            *pool.extra.lock() = [("extra-second", second), ("extra-third", third)]
                .map(|(id, extra)| (id.to_string(), extra))
                .into();
            assert_eq!(on("fable"), fable, "{second:?}, {third:?}");
            assert_eq!(on("opus"), "extra-held", "no login is passed over for it");
        }
        // The same past the hub's own login, held for it before the pool.
        pool.held.lock().clear();
        *pool.extra.lock() = [("extra-third".to_string(), Off)].into();
        f.global.set(CLAUDE, "sk-ant-oat01-own-held").unwrap();
        let own = LoginKey::of(&Credential::Token("sk-ant-oat01-own-held".into())).unwrap();
        cooldowns.note_model(&own, hold, Utc::now());
        assert_eq!(on("fable"), "extra-third");
        assert_eq!(on("opus"), "sk-ant-oat01-own-held");
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn a_login_held_and_cooling_frees_up_when_the_last_ends() {
        let now = Utc::now();
        let hold = |days| ModelHold {
            model: "fable".into(),
            window: Some(INCLUDED_WINDOW.into()),
            until: now + chrono::Duration::days(days),
            said: true,
            at: now,
            over_at: None,
        };
        let plan = now + chrono::Duration::days(2);
        for (held, cooling, until) in [
            (Some(hold(1)), Some(plan), plan),
            (Some(hold(3)), Some(plan), hold(3).until),
            (Some(hold(3)), None, hold(3).until),
            (None, Some(plan), plan),
        ] {
            let miss = at_limit(held, cooling).unwrap();
            assert_eq!(miss.limited_until(), Some(until), "{miss}");
        }
        assert_eq!(at_limit(None, None), None);
    }

    #[test]
    fn what_a_round_reported_of_single_models_and_extra_usage_reaches_desk() {
        let f = Fixture::new();
        let pool = Pool::of(vec![("reported", "sk-ant-oat01-reported", None)]);
        let login = pooled_for(
            &f,
            &pool,
            &alice(),
            &AgentOwner::Unowned,
            &install_policy(),
            &CooldownStore::default(),
        )
        .unwrap();
        let mut report = ClaudeReport::default();
        report.hear(&serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "overageStatus": "rejected",
                "overageDisabledReason": "org_level_disabled",
                "unifiedWindows": {"seven_day_opus": {"utilization": 0.2}},
            },
        }));
        let round = |report| RoundEnd {
            report,
            failed: false,
            succeeded: true,
            ..stopped(Some("opus"), None, None, "")
        };
        login.settle(&round(Some(&report)), "desk");
        // One that can't be dated is told to nobody.
        login.settle(&round(None), "desk");
        let told = pool.reported.lock().clone();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].2, Some(ExtraUsage::Off));
        assert_eq!((told[0].1[0].model, told[0].1[0].own), ("opus", true));
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn a_round_that_succeeds_on_a_pool_account_ends_its_cooldown_and_tells_desk() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let pool = Pool::of(vec![("served-once", "sk-ant-oat01-served", None)]);
        let login = pooled_for(
            &f,
            &pool,
            &alice(),
            &AgentOwner::Unowned,
            &install_policy(),
            &cooldowns,
        )
        .unwrap();
        let reset = Utc::now() + chrono::Duration::days(2);
        let refuse = |at: DateTime<Utc>| {
            CooldownStore::global().note(
                &login.key,
                &LimitSignal {
                    status: LimitStatus::Rejected,
                    resets_at: Some(reset),
                    window: None,
                },
                at,
            )
        };
        let began = Utc::now() - chrono::Duration::seconds(30);
        let round = |succeeded| RoundEnd {
            limit: None,
            usage: Vec::new(),
            failed: false,
            succeeded,
            started_at: began,
            model: None,
            report: None,
            notice: "",
            stderr_tail: "",
            failure_line: String::new(),
        };
        // Refused while this round ran (another call's): it stands.
        refuse(began + chrono::Duration::seconds(10));
        assert!(login.settle(&round(true), "desk").is_none());
        assert_eq!(
            CooldownStore::global().until(&login.key, Utc::now()),
            Some(reset)
        );
        CooldownStore::global().clear_since(&login.key, Utc::now());
        // Refused before it began: over.
        refuse(began - chrono::Duration::minutes(1));
        // A round that timed out (or found no session) answered nothing.
        assert!(login.settle(&round(false), "desk").is_none());
        assert_eq!(
            CooldownStore::global().until(&login.key, Utc::now()),
            Some(reset)
        );
        assert_eq!(pool.served.lock().len(), 1, "the first round told Desk");
        assert!(login.settle(&round(true), "desk").is_none());
        assert_eq!(CooldownStore::global().until(&login.key, Utc::now()), None);
        assert_eq!(
            pool.served.lock().clone(),
            vec!["served-once".to_string(); 2]
        );
        super::super::install_pool::set(&f.global, None);
    }

    #[test]
    fn the_persons_accounts_never_pay_for_anyone_else() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let pool = Pool::of(vec![("gmail", "sk-ant-oat01-gmail", None)]);
        let bob = Uuid::parse_str(BOB).unwrap();
        let refused = |payer: Payer, owner: AgentOwner, policy: LoginPolicy| {
            pooled_for(&f, &pool, &payer, &owner, &policy, &cooldowns).is_err()
        };
        // Someone else on the hub, an outside caller, an unidentified one.
        assert!(refused(
            Payer::Person(bob),
            AgentOwner::Unowned,
            install_policy()
        ));
        assert!(refused(
            Payer::External("ext:acme".into()),
            AgentOwner::Unowned,
            install_policy()
        ));
        assert!(refused(
            Payer::Unidentified("U123".into()),
            AgentOwner::Unowned,
            install_policy()
        ));
        // Background work not marked the hub's own: never.
        assert!(refused(
            Payer::Background("heartbeat".into()),
            AgentOwner::Unowned,
            install_policy()
        ));
        assert!(refused(Payer::Unset, AgentOwner::Unowned, install_policy()));
        // The person, on an agent someone else or a team owns.
        assert!(refused(alice(), AgentOwner::User(bob), install_policy()));
        let team = AgentOwner::Team {
            id: Uuid::new_v4(),
            members: [Uuid::parse_str(ALICE).unwrap()].into_iter().collect(),
        };
        assert!(refused(alice(), team, install_policy()));
        // A policy that refuses the payer the shared tiers is never overruled.
        assert!(refused(
            alice(),
            AgentOwner::Unowned,
            LoginPolicy {
                tiers: vec![CredentialTier::SystemShared],
                shared_serves: SharedServes::Owner,
            }
        ));
        // The person on their own agent: served.
        assert!(!refused(
            alice(),
            AgentOwner::User(Uuid::parse_str(ALICE).unwrap()),
            install_policy()
        ));
        // Another hub's vault never reaches this hub's pool.
        let other = Fixture::new();
        assert!(other
            .resolve_with(
                SubscriptionKind::Claude,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns
            )
            .is_err());
        assert!(pool.read.lock().is_empty());
        super::super::install_pool::set(&f.global, None);
    }

    #[tokio::test]
    async fn an_account_whose_sign_in_cant_be_read_is_passed_over_and_the_next_serves() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::global();
        let pool = Pool::of(vec![
            ("unreadable-apple", "", None),
            ("unreadable-gmail", "sk-ant-oat01-gmail", None),
        ]);
        let call = || {
            pooled_for(
                &f,
                &pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                cooldowns,
            )
        };
        let first = call().unwrap();
        assert!(matches!(&first.credential, Credential::Pooled(id) if id == "unreadable-apple"));
        let unread = first.pool_token("unreadable-apple").await.unwrap_err();
        assert!(
            matches!(unread, SubscriptionError::SignInUnreadable { until, .. } if until > Utc::now()),
            "{unread}"
        );
        assert!(unread
            .to_string()
            .contains(workforce_agent::llm::failover::SUBSCRIPTION_UNAVAILABLE_MARKER));
        let next = call().unwrap();
        assert!(matches!(&next.credential, Credential::Pooled(id) if id == "unreadable-gmail"));
        assert_eq!(
            next.pool_token("unreadable-gmail").await.unwrap(),
            "sk-ant-oat01-gmail"
        );
        assert!(
            pool.told.lock().is_empty(),
            "a sign-in that couldn't be read is never told to Desk as a limit"
        );
        cooldowns.note_readable(&first.key);
        assert!(
            matches!(&call().unwrap().credential, Credential::Pooled(id) if id == "unreadable-apple"),
            "read again, it serves again"
        );
        super::super::install_pool::set(&f.global, None);
    }

    #[tokio::test]
    async fn the_only_account_with_room_unreadable_is_tried_again_soon_never_spent_till_a_reset() {
        let f = Fixture::new();
        let cooldowns = CooldownStore::global();
        let week = Utc::now() + chrono::Duration::days(3);
        let pool = Pool::of(vec![
            ("unreadable-full", "sk-ant-oat01-full", Some(week)),
            ("unreadable-room", "", None),
        ]);
        let call = || {
            pooled_for(
                &f,
                &pool,
                &alice(),
                &AgentOwner::Unowned,
                &install_policy(),
                cooldowns,
            )
        };
        let room = call().unwrap();
        room.pool_token("unreadable-room").await.unwrap_err();
        let none = call().unwrap_err();
        let until = match none.misses.last() {
            Some((CredentialTier::SystemShared, Miss::Unreadable { until })) => *until,
            other => panic!("{other:?}"),
        };
        assert!(until <= Utc::now() + super::super::cooldown::UNREADABLE_RETRY);
        assert_eq!(
            none.cooling_until(),
            None,
            "nothing says the plan is spent until the full account's reset"
        );
        assert_eq!(none.serves_again_at(), Some(until), "it serves again soon");
        assert!(
            none.to_string().contains("couldn't be read just now"),
            "{none}"
        );
        cooldowns.note_readable(&room.key);
        super::super::install_pool::set(&f.global, None);
    }

    #[tokio::test]
    async fn the_hubs_own_work_for_its_person_runs_on_their_accounts_and_reads_a_token_only_to_run()
    {
        let f = Fixture::new();
        let cooldowns = CooldownStore::default();
        let pool = Pool::of(vec![("gmail", "sk-ant-oat01-gmail", None)]);
        let background = || {
            pooled_for(
                &f,
                &pool,
                &Payer::Background("system".into()),
                &AgentOwner::Unowned,
                &install_policy(),
                &cooldowns,
            )
        };
        assert!(background().is_err(), "not marked the hub's own");
        let login = super::super::install_pool::hub_own_work(async { background() })
            .await
            .unwrap();
        assert_eq!(login.owner, LoginOwner::Install);
        assert!(pool.read.lock().is_empty());
        // Its token, only as the call's CLI starts.
        assert_eq!(
            super::super::install_pool::token_of(&f.global, "gmail")
                .await
                .as_deref(),
            Some("sk-ant-oat01-gmail")
        );
        assert_eq!(pool.read.lock().clone(), vec!["gmail".to_string()]);
        super::super::install_pool::set(&f.global, None);
    }
}
