//! The Mac's side of Sees (`designs/agent-sees.md` §4 and §8 in
//! workforce-desk): this hub's Desk sends each agent what its rule covers
//! of the person's work, and takes back what the person deletes.
//!
//! - **What** is [`Desk::knows_pending`]: one pure `resolve` of the rule,
//!   every string redacted with [`HubRedactor`] here, before anything
//!   leaves. Recorded as sent ([`Desk::knows_mark_sent`]) only once the
//!   agent's hub took it, so nothing is lost or sent twice.
//! - **Where**: an agent of this hub (`local/<agent>`) in process, into
//!   [`super::installed`], as the person whose Desk this is; an agent on
//!   another hub (`<hub>/<agent>`) through its `wfk_` token, which Desk's
//!   native side hands over (`PUT /api/desk/knows-links/{hub}/{agent}`) and
//!   which is kept in this hub's vault at `desk/links/knows/<hub>/<agent>`,
//!   a Desk link no agent tool or secret marker reaches. Never logged.
//! - **Unlinking** (`DELETE /api/desk/knows-links[/{hub}[/{agent}]]`) first
//!   gives the deletes the person chose one try, then ends the token on the
//!   hub that issued it (`POST /api/desk-knows/revoke`, by the token itself),
//!   and only then forgets it here. A hub out of reach leaves the link kept
//!   as *revoking*: nothing is sent with it but deletes and the revoke,
//!   which is retried every pass until the hub answers (a token that hub no
//!   longer knows is ended). The Mac's own Desk revokes a removed machine's
//!   tokens on each hub too (`DELETE /api/me/desk-knows-tokens/engines/..`).
//! - **Bound to its hub**: a link is kept under `<hub>/<agent>`, and its
//!   address must name that hub (the id Desk derives from an address,
//!   [`workforce_desk::hub_id_for_url`]) and, once kept, never changes
//!   place without being unlinked first. The token is never sent to an
//!   address that doesn't name its hub.
//! - **Deletes** the person chose, or a session forgotten, go through the
//!   agent's hub's `forget`, retried until it answers.
//! - **Requests handed** to the person's Desk boss by an agent
//!   ([`super::handed`]) are taken by the Desk on their own computer alone,
//!   each pass, and handed to the crew; Desk's words back on them go the
//!   same way. Each agent's takes and words back have a back-off of their
//!   own, so they never hold up its shares.
//! - **Limits**: `[desk.knows]` `send_per_minute` and `send_mb_per_day` per
//!   agent; batches of at most 256 items or 1 MiB; a failed agent backs off
//!   from 5 s, doubling to 10 min.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::settings::{AgentWorkspaceConfig, DeskKnowsSyncConfig, VaultActor};
use workforce_desk::knows_items::Outgoing;
use workforce_desk::knows_store::LogEntry;
use workforce_desk::{Desk, KnowsGather};

use super::store::{Forget, Item, Owner};
use crate::desk_memory::HubRedactor;
use crate::gateway::{resolve_caller_context, AuthFailure, GatewayState};

/// Where an agent's link is kept, under the Desk links no agent reaches.
pub const LINKS: &str = "desk/links/knows";

/// The `source` this hub's own Desk pushes its agents' copies as.
pub const LOCAL_SOURCE: &str = "local";

/// The most items and bytes of one push.
const BATCH_ITEMS: usize = 256;
const BATCH_BYTES: usize = 1024 * 1024;
/// The most refs of one forget.
const FORGET_ITEMS: usize = 2_000;
/// How often every agent's turn comes round.
const EVERY: Duration = Duration::from_secs(30);
const BACKOFF_FIRST: Duration = Duration::from_secs(5);
const BACKOFF_MOST: Duration = Duration::from_secs(600);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The most of one agent's words back on handed requests sent in a pass.
const SAYS_EACH: i64 = 10;
/// How often the requests Desk keeps are pruned.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// The longest agent name Desk tells its boss.
const AGENT_NAME_CHARS: usize = 64;

/// `agent`'s link's vault path, for the member key `<hub>/<agent>`.
pub fn link_key(hub: &str, agent: &str) -> String {
    format!("{LINKS}/{hub}/{agent}")
}

/// What is kept for an agent on another hub. The token is never printed.
#[derive(Clone, Serialize, Deserialize)]
struct Link {
    url: String,
    token: String,
    person: String,
    /// Unlinked, but the issuing hub hasn't yet said the token is ended:
    /// kept to end it, and sent nothing else.
    #[serde(default)]
    revoking: bool,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("url", &self.url)
            .field("token", &"wfk_…redacted")
            .field("revoking", &self.revoking)
            .finish()
    }
}

fn token_ok(token: &str) -> bool {
    token.starts_with(workforce_identity::remote_mcp_token::DESK_KNOWS_TOKEN_PREFIX)
        && (21..200).contains(&token.len())
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Whether `link`'s address names hub `hub`: the one thing its token may be
/// sent to. A link under the wrong hub is never used.
fn bound(hub: &str, link: &Link) -> bool {
    workforce_desk::hub_id_for_url(&link.url).as_deref() == Some(hub)
}

/// Ends `link`'s token on the hub that issued it, by the token itself.
/// Done when that hub says it is ended, or no longer knows it. A link not
/// bound to `hub` is never called: its token would go to a stranger.
async fn end_token(http: &reqwest::Client, hub: &str, link: &Link) -> Result<(), Failed> {
    if !bound(hub, link) {
        return Ok(());
    }
    let url = format!("{}/api/desk-knows/revoke", link.url.trim_end_matches('/'));
    let reply = http
        .post(url)
        .bearer_auth(&link.token)
        .send()
        .await
        .map_err(|e| Failed::Retry(format!("couldn't reach the hub: {}", e.without_url())))?;
    let status = reply.status();
    if status.is_success() || status == StatusCode::UNAUTHORIZED {
        return Ok(());
    }
    if matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
    ) {
        // An older hub with no such route: its token ends with its life
        // there, and a retry would only be the same.
        tracing::warn!(target: "sentinel.audit", hub = %hub, "an agent's hub can't end a Desk work token; it ends when it expires");
        return Ok(());
    }
    Err(Failed::Retry(status.to_string()))
}

/// Whether `link` can be sent with: a token of the right shape, for the
/// hub its address names.
fn usable(hub: &str, link: &Link) -> bool {
    token_ok(&link.token) && bound(hub, link)
}

/// The place of an address: its scheme, host and port, for telling a hub
/// moved from the same one.
fn origin(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    Some(u.origin().ascii_serialization())
}

/// Where an agent's copies go.
enum Target {
    Local(Owner),
    Remote(Link),
}

/// What became of handing something for an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handled {
    Done,
    Failed,
    /// Not tried: the agent's back-off holds.
    Waiting,
}

/// Why a send didn't land.
#[derive(Debug)]
pub(crate) enum Failed {
    /// Try again after the back-off.
    Retry(String),
    /// Refused as it stands (sharing off there, the agent declines): try
    /// again only after the longest back-off.
    Refused(String),
    /// No link, or its token ended there: only a fresh link from the
    /// person's own Desk lets it go again. Tried after the longest back-off.
    Unlinked(String),
    /// What was sent was refused as it is (400, 413): sent again it would
    /// be again.
    Rejected(String),
}

impl Failed {
    fn words(&self) -> &str {
        match self {
            Self::Retry(w) | Self::Refused(w) | Self::Unlinked(w) | Self::Rejected(w) => w,
        }
    }

    /// Whether it is tried again only after the longest back-off.
    fn refused(&self) -> bool {
        matches!(self, Self::Refused(_) | Self::Unlinked(_))
    }
}

/// What became of an agent's share in a pass that didn't fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Went {
    /// Everything due went, or nothing was due.
    Done,
    /// Not tried: its back-off, or the minute's limit, holds.
    Waiting,
}

/// The most characters kept of why a share can't go.
const WHY_CHARS: usize = 300;

/// What was sent to one agent lately, for its limits.
#[derive(Default)]
struct Spent {
    sent: VecDeque<(Instant, usize, usize)>,
    backoff: Option<(Instant, Duration)>,
    /// The digest the agent's hub last took; none since this hub started.
    digest: Option<&'static str>,
}

impl Spent {
    /// What may be sent now: items and bytes. `day_bytes` is what the day
    /// holds as kept in Postgres, which a restart doesn't forget; what this
    /// run sent is counted too, and the larger of the two stands.
    fn room(
        &mut self,
        now: Instant,
        limits: &DeskKnowsSyncConfig,
        day_bytes: usize,
    ) -> (usize, usize) {
        let day = Duration::from_secs(24 * 60 * 60);
        while self
            .sent
            .front()
            .is_some_and(|(at, _, _)| now.duration_since(*at) > day)
        {
            self.sent.pop_front();
        }
        let minute: usize = self
            .sent
            .iter()
            .filter(|(at, _, _)| now.duration_since(*at) <= Duration::from_secs(60))
            .map(|(_, n, _)| n)
            .sum();
        let bytes: usize = self
            .sent
            .iter()
            .map(|(_, _, b)| b)
            .sum::<usize>()
            .max(day_bytes);
        let items = (limits.send_per_minute as usize).saturating_sub(minute);
        let bytes = (limits.send_mb_per_day as usize * 1024 * 1024).saturating_sub(bytes);
        (items.min(BATCH_ITEMS), bytes.min(BATCH_BYTES))
    }

    fn waiting(&self, now: Instant) -> bool {
        self.backoff.is_some_and(|(until, _)| now < until)
    }

    fn failed(&mut self, now: Instant, refused: bool) {
        let next = match (refused, self.backoff) {
            (true, _) => BACKOFF_MOST,
            (false, Some((_, last))) => (last * 2).min(BACKOFF_MOST),
            (false, None) => BACKOFF_FIRST,
        };
        self.backoff = Some((now + next, next));
    }
}

/// Who the person whose Desk this is, for this hub's own agents' copies.
pub type PersonOf = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The sync.
pub struct KnowsSync {
    state: Arc<GatewayState>,
    desk: Desk,
    limits: DeskKnowsSyncConfig,
    person: PersonOf,
    http: reqwest::Client,
    spent: Mutex<HashMap<String, Spent>>,
    /// Each delete's back-off, so one hub out of reach holds up no other.
    retry_delete: Mutex<HashMap<Uuid, Spent>>,
    /// Each unlinked link's back-off, by its vault path.
    retry_revoke: Mutex<HashMap<String, Spent>>,
    /// Each agent's back-off for handed requests and words back on them.
    handing: Mutex<HashMap<String, Spent>>,
    /// When the requests Desk keeps were last pruned.
    pruned: Mutex<Option<Instant>>,
    /// Where this hub's own agents' copies are kept: the hub's store, unless
    /// a test gives one.
    knows: Option<Arc<dyn super::store::KnowsStore>>,
    /// One unlink at a time, so a retry and a person's unlink of the same
    /// link never race each other.
    unlinking: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
}

impl KnowsSync {
    pub fn new(
        state: Arc<GatewayState>,
        desk: Desk,
        limits: DeskKnowsSyncConfig,
        person: PersonOf,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            state,
            desk,
            limits,
            person,
            http,
            spent: Mutex::new(HashMap::new()),
            retry_delete: Mutex::new(HashMap::new()),
            retry_revoke: Mutex::new(HashMap::new()),
            handing: Mutex::new(HashMap::new()),
            pruned: Mutex::new(None),
            knows: None,
            unlinking: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
        }
    }

    /// The sync over `knows` for this hub's own agents' copies.
    #[cfg(test)]
    pub(crate) fn over(mut self, knows: Arc<dyn super::store::KnowsStore>) -> Self {
        self.knows = Some(knows);
        self
    }

    /// Where this hub's own agents' copies are kept.
    fn knows(&self) -> Option<Arc<dyn super::store::KnowsStore>> {
        self.knows.clone().or_else(super::installed)
    }

    /// A pass at once, not on the next turn.
    pub fn kick(&self) {
        self.wake.notify_one();
    }

    /// The loop, until `cancel`.
    pub fn start(self: &Arc<Self>, cancel: CancellationToken) {
        if !self.limits.enabled {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = me.wake.notified() => {}
                    _ = tokio::time::sleep(EVERY) => {}
                }
                me.pass().await;
            }
        });
    }

    /// One pass: what the person deleted first, then what each rule covers.
    pub async fn pass(&self) {
        self.deletes().await;
        self.revokings().await;
        let rules = match self.desk.store().knows_rules().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "agents' rules weren't read");
                return;
            }
        };
        for kept in &rules {
            let went = self.send(&kept.agent, &kept.rule).await;
            self.kept_went(&kept.agent, went).await;
        }
        // A machine's Desk has no boss of the person's: it takes nothing.
        if self.desk.on_machine() {
            return;
        }
        for kept in &rules {
            self.handing(&kept.agent, self.take(&kept.agent)).await;
        }
        self.says().await;
    }

    /// Keeps whether `agent`'s share can go, for "What they see": each
    /// change is warned of once, on whichever hub passes first.
    async fn kept_went(&self, agent: &str, went: Result<Went, Failed>) {
        match went {
            Ok(Went::Waiting) => {}
            Ok(Went::Done) => match self.desk.knows_unstick(agent).await {
                Ok(true) => tracing::info!(agent = %agent, "an agent's share goes again"),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(agent = %agent, error = %e, "that an agent's share goes again wasn't kept");
                }
            },
            Err(failed) => {
                let why: String = failed.words().chars().take(WHY_CHARS).collect();
                let relink = matches!(failed, Failed::Unlinked(_));
                match self.desk.knows_stick(agent, &why, relink, Utc::now()).await {
                    Ok(true) => {
                        tracing::warn!(agent = %agent, why = %why, relink, "an agent's share can't go");
                    }
                    Ok(false) => {
                        tracing::debug!(agent = %agent, why = %why, "an agent's share is still waiting");
                    }
                    Err(e) => {
                        tracing::warn!(agent = %agent, why = %why, error = %e, "an agent's share can't go, and that wasn't kept");
                    }
                }
            }
        }
    }

    /// Whether `what` was done for `agent`, unless its handing waits out a
    /// back-off, which it sets when it fails.
    async fn handing(
        &self,
        agent: &str,
        what: impl std::future::Future<Output = Result<(), Failed>>,
    ) -> Handled {
        let now = Instant::now();
        if self
            .handing
            .lock()
            .get(agent)
            .is_some_and(|s| s.waiting(now))
        {
            return Handled::Waiting;
        }
        match what.await {
            Ok(()) => {
                self.handing.lock().remove(agent);
                Handled::Done
            }
            Err(e) => {
                tracing::debug!(agent = %agent, error = %e.words(), "an agent's handed requests are waiting");
                self.handing
                    .lock()
                    .entry(agent.to_string())
                    .or_default()
                    .failed(now, e.refused());
                Handled::Failed
            }
        }
    }

    /// Takes what the person handed their Desk boss through `agent`, and
    /// hands each to the crew. Those its crew is delivering still stay
    /// this Desk's.
    pub(crate) async fn take(&self, agent: &str) -> Result<(), Failed> {
        let Some(crew) = crate::desk_crew::for_state(&self.state) else {
            return Ok(());
        };
        if let Err(e) = crew.release_handed(agent).await {
            tracing::warn!(agent = %agent, error = %format!("{e:#}"), "the requests held for the person's word weren't let go; tried again next pass");
        }
        let delivering = crate::desk_crew::delivering(agent);
        let name = self.agent_name(agent);
        let (person, taken) = match self.target(agent, false) {
            None => return Ok(()),
            Some(Target::Local(owner)) => {
                let Some(person) = (self.person)() else {
                    return Ok(());
                };
                let store = self
                    .knows()
                    .ok_or_else(|| Failed::Retry("this hub keeps no Desk work".into()))?;
                let taken = store
                    .take_handed(&owner, Utc::now(), &delivering)
                    .await
                    .map_err(|e| Failed::Retry(e.to_string()))?;
                (
                    person,
                    taken
                        .iter()
                        .map(|h| local_handed(agent, &name, h))
                        .collect(),
                )
            }
            Some(Target::Remote(link)) => {
                let reply = self
                    .post(&link, "handed", &json!({ "delivering": delivering }))
                    .await
                    .map_err(|(_, e)| e)?;
                (link.person.clone(), remote_handed(agent, &name, &reply))
            }
        };
        for h in taken {
            let id = h.id;
            if let Err(e) = crew.take_handed(&person, h).await {
                tracing::warn!(agent = %agent, handed = %id, error = %format!("{e:#}"), "a handed request wasn't taken; it comes again");
            }
        }
        Ok(())
    }

    /// What Desk calls `agent` (`<hub>/<agent>`), from its own records: this
    /// hub's agent by the name it goes by, another hub's by its id.
    fn agent_name(&self, agent: &str) -> String {
        let id = agent.split_once('/').map_or(agent, |(_, id)| id);
        let name = match agent.split_once('/') {
            Some((workforce_desk::rooms::LOCAL_HUB, _)) => self
                .state
                .registry
                .get(id)
                .map(|s| crate::desk_crew::name_of(&s)),
            _ => None,
        };
        workforce_desk::crew::one_line(&name.unwrap_or_else(|| id.to_string()), AGENT_NAME_CHARS)
    }

    /// The words Desk owes back on handed requests, each sent once its
    /// agent's hub took it or can never take it; one not taken is tried
    /// again, to a limit.
    pub(crate) async fn says(&self) {
        let store = self.desk.store();
        self.prune_handed().await;
        let owed = match store.handed_owed(SAYS_EACH).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the words owed on handed requests weren't read");
                return;
            }
        };
        for o in owed {
            let done = match self.handing(&o.agent, self.say(&o)).await {
                Handled::Done => store.handed_sent(o.id).await,
                Handled::Failed => store.handed_tried(o.id).await,
                Handled::Waiting => continue,
            };
            if let Err(e) = done {
                tracing::warn!(error = %format!("{e:#}"), "a word owed wasn't marked; it may go twice");
            }
        }
    }

    /// Forgets the requests Desk took long ago, at most once an hour.
    async fn prune_handed(&self) {
        let now = Instant::now();
        let due = self
            .pruned
            .lock()
            .is_none_or(|at| now.duration_since(at) >= PRUNE_EVERY);
        if !due {
            return;
        }
        *self.pruned.lock() = Some(now);
        if let Err(e) = self.desk.store().handed_prune().await {
            tracing::warn!(error = %format!("{e:#}"), "old handed requests weren't forgotten");
        }
    }

    /// Sends owed word `o`: done with once taken, or never to be.
    async fn say(&self, o: &workforce_desk::handed::Owed) -> Result<(), Failed> {
        match self.target(&o.agent, false) {
            // Unlinked: nothing more is said through it.
            None => Ok(()),
            Some(Target::Local(owner)) => {
                let store = self
                    .knows()
                    .ok_or_else(|| Failed::Retry("this hub keeps no Desk work".into()))?;
                let reader = super::store::Reader {
                    person: owner.person,
                    agent: owner.agent,
                };
                match super::handed::say(&self.state, store.as_ref(), &reader, o.handed, &o.text)
                    .await
                {
                    Ok(super::handed::Said::NotPosted) => {
                        Err(Failed::Retry("no surface took it".into()))
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(Failed::Retry(e.to_string())),
                }
            }
            Some(Target::Remote(link)) => {
                let route = format!("handed/{}/say", o.handed);
                match self.post(&link, &route, &json!({ "text": o.text })).await {
                    Ok(_) => Ok(()),
                    Err((
                        Some(
                            StatusCode::NOT_FOUND
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::BAD_REQUEST
                            | StatusCode::PAYLOAD_TOO_LARGE,
                        ),
                        _,
                    )) => Ok(()),
                    Err((_, e)) => Err(e),
                }
            }
        }
    }

    /// The link kept for agent `id` on hub `hub`, read as it is: its
    /// address may not name that hub (see [`Self::link`]).
    fn raw_link(&self, hub: &str, id: &str) -> Option<Link> {
        let vault = self.state.vault.as_ref()?;
        serde_json::from_str(&vault.get(&link_key(hub, id))?).ok()
    }

    /// The link for agent `id` on hub `hub`, only when it can be used: a
    /// token of the right shape and an address that names that hub.
    fn link(&self, hub: &str, id: &str) -> Option<Link> {
        let link = self.raw_link(hub, id)?;
        if !usable(hub, &link) {
            if token_ok(&link.token) {
                tracing::warn!(target: "sentinel.audit", hub = %hub, agent = %id, "an agent's link names another hub's address; nothing is sent to it");
            }
            return None;
        }
        Some(link)
    }

    /// Ends `link`'s token on the hub that issued it ([`end_token`]).
    async fn end_token(&self, hub: &str, link: &Link) -> Result<(), Failed> {
        end_token(&self.http, hub, link).await
    }

    /// Unlinks agent `id` on hub `hub`: the deletes the person chose get a
    /// try, the token is ended on its hub, then the link is forgotten. When
    /// the hub can't be reached the link stays, marked revoking, for
    /// [`Self::revokings`]. `true` when it is gone.
    async fn unlink(&self, hub: &str, id: &str, person: &str) -> Result<bool, String> {
        let _one = self.unlinking.lock().await;
        let Some(vault) = self.state.vault.as_ref() else {
            return Err("This hub has no vault.".into());
        };
        let key = link_key(hub, id);
        let forget = |why: &str| {
            vault
                .delete_with_actor(&key, VaultActor::User(person))
                .map(|_| {
                    tracing::info!(target: "sentinel.audit", hub = %hub, agent = %id, person = %person, why, "an agent's link for Desk work was forgotten");
                })
                .map_err(|e| {
                    tracing::error!(error = %format!("{e:#}"), "an agent's link wasn't forgotten");
                    "Try again.".to_string()
                })
        };
        let Some(mut link) = self.raw_link(hub, id) else {
            // Nothing readable is kept: whatever is there goes.
            forget("unreadable or none")?;
            return Ok(true);
        };
        if !usable(hub, &link) {
            tracing::warn!(target: "sentinel.audit", hub = %hub, agent = %id, "an unusable agent's link was forgotten without ending its token: it names another hub's address or isn't a Desk work token");
            forget("unusable")?;
            return Ok(true);
        }
        if !link.revoking {
            link.revoking = true;
            let value = serde_json::to_string(&link).unwrap_or_default();
            vault
                .set_with_actor(&key, &value, VaultActor::User(person))
                .map_err(|e| {
                    tracing::error!(error = %format!("{e:#}"), "an agent's link wasn't marked");
                    "Desk couldn't unlink it. Try again.".to_string()
                })?;
        }
        // The person's deletes for this agent get one try while the token
        // still works; after it they can't be sent.
        self.deletes_of(Some(&format!("{hub}/{id}"))).await;
        match self.end_token(hub, &link).await {
            Ok(()) => {
                // Forgotten only if it is still the link whose token was
                // ended: a link made meanwhile is never taken with it.
                if self
                    .raw_link(hub, id)
                    .is_some_and(|k| k.token == link.token)
                {
                    forget("token ended")?;
                }
                self.retry_revoke.lock().remove(&key);
                Ok(true)
            }
            Err(e) => {
                tracing::warn!(hub = %hub, agent = %id, error = %e.words(), "an agent's Desk work token isn't ended yet; tried again each pass");
                self.retry_revoke
                    .lock()
                    .entry(key)
                    .or_default()
                    .failed(Instant::now(), false);
                Ok(false)
            }
        }
    }

    /// Every unlinked link whose token isn't yet ended, tried again.
    async fn revokings(&self) {
        let Some(vault) = self.state.vault.as_ref() else {
            return;
        };
        let now = Instant::now();
        for path in vault.list(Some(LINKS)) {
            let Some(rest) = path.strip_prefix(&format!("{LINKS}/")) else {
                continue;
            };
            let Some((hub, id)) = rest.split_once('/') else {
                continue;
            };
            let Some(link) = self.raw_link(hub, id).filter(|l| l.revoking) else {
                continue;
            };
            if self
                .retry_revoke
                .lock()
                .get(&path)
                .is_some_and(|s| s.waiting(now))
            {
                continue;
            }
            let person = link.person.clone();
            if let Err(e) = self.unlink(hub, id, &person).await {
                tracing::warn!(hub = %hub, agent = %id, error = %e, "an unlinked agent's link wasn't forgotten");
            }
        }
    }

    /// Where `agent`'s copies go now, if anywhere. For `taking_back` what
    /// it holds, whether it still takes Desk work doesn't matter: a person
    /// can always take back what was sent.
    fn target(&self, agent: &str, taking_back: bool) -> Option<Target> {
        let (hub, id) = agent.split_once('/')?;
        if hub == workforce_desk::rooms::LOCAL_HUB {
            let person = Uuid::parse_str(&(self.person)()?).ok()?;
            let service = self.state.registry.get(id);
            let accepts = service.as_ref().is_some_and(|service| {
                service.config.desk_knows.enabled
                    && AgentWorkspaceConfig::load(&service.workspace)
                        .ok()
                        .flatten()
                        .is_none_or(|c| c.accepts_desk_knows())
            });
            let agent = service.map_or_else(|| id.to_string(), |s| s.agent_id.to_string());
            return (accepts || taking_back).then(|| {
                Target::Local(Owner {
                    person,
                    source: LOCAL_SOURCE.into(),
                    agent,
                })
            });
        }
        let link = self.link(hub, id)?;
        // An unlinked agent is sent nothing; its person's deletes still go.
        (taking_back || !link.revoking).then_some(Target::Remote(link))
    }

    /// Why there is nowhere to send `agent`'s share ([`Self::target`] found
    /// none). Only a link that is missing or isn't a Desk work token is
    /// mended by a fresh one: one being unlinked, or naming another hub's
    /// address, is the person's to settle.
    fn unreached(&self, agent: &str) -> Failed {
        let Some((hub, id)) = agent.split_once('/') else {
            return Failed::Refused("that isn't an agent on a hub".into());
        };
        if hub == workforce_desk::rooms::LOCAL_HUB {
            return match (self.person)() {
                Some(_) => Failed::Refused("this agent doesn't take Desk work now".into()),
                None => Failed::Retry("this Desk doesn't know whose it is yet".into()),
            };
        }
        if self.state.vault.is_none() {
            return Failed::Refused("this hub has no vault to keep links in".into());
        }
        match self.raw_link(hub, id) {
            Some(link) if link.revoking => Failed::Refused("this agent is being unlinked".into()),
            Some(link) if token_ok(&link.token) && !bound(hub, &link) => Failed::Refused(
                "its link names another hub's address: unlink it and link it again".into(),
            ),
            _ => Failed::Unlinked("Desk has no link to this agent it can send with".into()),
        }
    }

    /// Sends `agent` what `rule` covers that it doesn't hold yet, a batch at
    /// a time, within its limits.
    async fn send(&self, agent: &str, rule: &workforce_desk::knows::Rule) -> Result<Went, Failed> {
        let now = Instant::now();
        if self.spent.lock().get(agent).is_some_and(|s| s.waiting(now)) {
            return Ok(Went::Waiting);
        }
        // The day's bytes are Postgres's, not this run's: a restart gives
        // no agent a fresh day.
        let day_bytes = self
            .desk
            .knows_spent_day(agent, Utc::now())
            .await
            .map_err(|e| Failed::Retry(e.to_string()))?;
        let (items, bytes) = {
            let mut spent = self.spent.lock();
            spent.entry(agent.to_string()).or_default().room(
                now,
                &self.limits,
                usize::try_from(day_bytes).unwrap_or(usize::MAX),
            )
        };
        if bytes == 0 {
            return Err(Failed::Retry(format!(
                "today's limit of {} MB is reached",
                self.limits.send_mb_per_day
            )));
        }
        if items == 0 {
            return Ok(Went::Waiting);
        }
        let target = match self.target(agent, false) {
            Some(target) => target,
            None if rule.shares_nothing() => return Ok(Went::Done),
            None => return Err(self.unreached(agent)),
        };
        let home = std::env::var("HOME").ok();
        let pending = self
            .desk
            .knows_pending(
                agent,
                rule,
                &KnowsGather {
                    items,
                    bytes,
                    backfill: chrono::Duration::days(i64::from(self.limits.backfill_days)),
                },
                &HubRedactor,
                home.as_deref(),
                Utc::now(),
            )
            .await
            .map_err(|e| Failed::Retry(e.to_string()))?;
        // A machine's engine leaves how the agent hears of the work to the
        // Mac's: two engines would otherwise say it in turn.
        let digest = (!self.desk.on_machine()).then(|| rule.digest.as_str());
        let told =
            digest.is_none() || self.spent.lock().get(agent).and_then(|s| s.digest) == digest;
        if pending.is_empty() && told {
            return Ok(Went::Done);
        }
        let mut size: usize = pending.iter().map(Outgoing::bytes).sum();
        let mut landed = self.push(&target, &pending, digest).await;
        let mut count = pending.len();
        let mut done: Vec<Outgoing> = Vec::new();
        // One item the agent's hub won't take must not hold up the rest:
        // each is tried alone, and one refused as it is is passed over (it
        // would be refused again), named in the log by its kind and ref.
        // When none at all is taken the hub is refusing the feed (a version
        // it can't read, say), so nothing is marked and the agent backs off:
        // otherwise its whole feed would be counted as held and never resent.
        let one_by_one = matches!(landed, Err(Failed::Rejected(_)));
        // A bulk push that failed outright (not retried one by one) sent
        // nothing: nothing is counted against the day.
        if landed.is_err() && !one_by_one {
            count = 0;
            size = 0;
        }
        if one_by_one {
            landed = Ok(());
            count = 0;
            size = 0;
            let mut passed = Vec::new();
            for o in &pending {
                match self.push(&target, std::slice::from_ref(o), digest).await {
                    Ok(()) => {
                        count += 1;
                        size += o.bytes();
                        done.push(o.clone());
                    }
                    Err(Failed::Rejected(why)) => {
                        tracing::warn!(agent = %agent, kind = %o.held.kind, reference = %o.held.reference, why = %why, "the agent's hub won't take an item; passed over");
                        passed.push(o.clone());
                    }
                    Err(e) => {
                        landed = Err(e);
                        break;
                    }
                }
            }
            if landed.is_ok() && count == 0 {
                landed = Err(Failed::Refused(
                    "the agent's hub took none of the items".to_string(),
                ));
            } else {
                done.extend(passed);
            }
        }
        {
            let mut spent = self.spent.lock();
            let s = spent.entry(agent.to_string()).or_default();
            match &landed {
                Ok(()) => {
                    s.backoff = None;
                    s.digest = digest;
                    s.sent.push_back((now, count, size));
                }
                Err(e) => {
                    if count > 0 {
                        s.sent.push_back((now, count, size));
                    }
                    s.failed(now, e.refused())
                }
            }
        }
        // What went out counts against the day, whether or not the rest of
        // this pass lands.
        if count > 0 || size > 0 {
            if let Err(e) = self.desk.knows_spend(agent, Utc::now(), count, size).await {
                tracing::warn!(agent = %agent, error = %e, "what was sent to an agent wasn't counted for its day");
            }
        }
        // Held as sent only what the agent's hub took: a bulk push that
        // failed took nothing, and is sent again.
        let marked: &[Outgoing] = if one_by_one {
            &done
        } else if landed.is_ok() {
            &pending
        } else {
            &[]
        };
        if !marked.is_empty() {
            self.desk
                .knows_mark_sent(agent, marked, Utc::now())
                .await
                .map_err(|e| Failed::Retry(e.to_string()))?;
        }
        landed?;
        tracing::info!(target: "sentinel.audit", agent = %agent, items = count, bytes = size, "Desk shared work with an agent");
        Ok(Went::Done)
    }

    async fn push(
        &self,
        target: &Target,
        pending: &[Outgoing],
        digest: Option<&str>,
    ) -> Result<(), Failed> {
        let items: Vec<Item> = pending
            .iter()
            .map(|o| Item {
                kind: o.held.kind.clone(),
                reference: o.held.reference.clone(),
                session: o.held.session.map(|s| s.to_string()),
                group_name: o.group_name.clone(),
                at: o.at,
                body: o.body.clone(),
            })
            .collect();
        match target {
            Target::Local(owner) => {
                let store = self
                    .knows()
                    .ok_or_else(|| Failed::Refused("this hub keeps no Desk work".into()))?;
                if let Some(digest) = digest {
                    store
                        .set_digest(owner, digest, Utc::now())
                        .await
                        .map_err(|e| Failed::Retry(format!("{e:#}")))?;
                }
                store
                    .push(owner, &items, Utc::now())
                    .await
                    .map(|_| ())
                    .map_err(|e| Failed::Retry(format!("{e:#}")))
            }
            Target::Remote(link) => {
                let mut body = json!({
                    "items": items.iter().map(|i| json!({
                        "kind": i.kind,
                        "ref": i.reference,
                        "session": i.session,
                        "group": i.group_name,
                        "at": i.at,
                        "body": i.body,
                    })).collect::<Vec<_>>(),
                });
                if let Some(digest) = digest {
                    body["digest"] = json!(digest);
                }
                self.call(link, "push", &body).await
            }
        }
    }

    async fn call(&self, link: &Link, route: &str, body: &serde_json::Value) -> Result<(), Failed> {
        self.post(link, route, body)
            .await
            .map(drop)
            .map_err(|(_, e)| e)
    }

    /// `body` posted to `route` of `link`'s hub: its answer, or why not and
    /// the status it was given.
    async fn post(
        &self,
        link: &Link,
        route: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, (Option<StatusCode>, Failed)> {
        let url = format!("{}/api/desk-knows/{route}", link.url.trim_end_matches('/'));
        let reply = self
            .http
            .post(url)
            .bearer_auth(&link.token)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                (
                    None,
                    Failed::Retry(format!("couldn't reach the hub: {}", e.without_url())),
                )
            })?;
        let status = reply.status();
        if status.is_success() {
            return Ok(reply.json().await.unwrap_or_default());
        }
        let words = reply
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .unwrap_or_else(|| status.to_string());
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE
        ) {
            Err((Some(status), Failed::Rejected(words)))
        } else if status == StatusCode::UNAUTHORIZED {
            Err((Some(status), Failed::Unlinked(words)))
        } else if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
            Err((Some(status), Failed::Refused(words)))
        } else {
            Err((Some(status), Failed::Retry(words)))
        }
    }

    /// Every delete waiting on an agent's hub, tried once each pass.
    async fn deletes(&self) {
        self.deletes_of(None).await;
    }

    /// The deletes waiting on `only`'s hub (every agent's when none), each
    /// tried once.
    async fn deletes_of(&self, only: Option<&str>) {
        let pending = match self.desk.store().knows_pending_deletes().await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "pending deletes weren't read");
                return;
            }
        };
        let now = Instant::now();
        for (agent, log) in pending {
            if only.is_some_and(|o| o != agent) {
                continue;
            }
            if self
                .retry_delete
                .lock()
                .get(&log.id)
                .is_some_and(|s| s.waiting(now))
            {
                continue;
            }
            match self.delete(&agent, &log).await {
                Ok(()) => {
                    self.retry_delete.lock().remove(&log.id);
                }
                Err(e) => {
                    self.retry_delete
                        .lock()
                        .entry(log.id)
                        .or_default()
                        .failed(now, false);
                    tracing::debug!(agent = %agent, error = %e.words(), "a delete is waiting on the agent's hub");
                }
            }
        }
    }

    async fn delete(&self, agent: &str, log: &LogEntry) -> Result<(), Failed> {
        let store = self.desk.store();
        let items = store
            .knows_deleting(agent, log.id)
            .await
            .map_err(|e| Failed::Retry(format!("{e:#}")))?;
        if !items.is_empty() {
            // An agent with no way to it now (unlinked, removed) holds
            // nothing Desk can reach: its hub forgot it with the link, or
            // this hub's own store did with the agent. The delete waits for
            // a link, if one comes back.
            let Some(target) = self.target(agent, true) else {
                return Err(Failed::Retry("no way to the agent's hub".into()));
            };
            for chunk in items.chunks(FORGET_ITEMS) {
                match &target {
                    Target::Local(owner) => {
                        let Some(kept) = self.knows() else {
                            return Err(Failed::Retry("this hub keeps no Desk work".into()));
                        };
                        kept.forget(
                            owner,
                            &Forget {
                                items: chunk.to_vec(),
                                ..Forget::default()
                            },
                        )
                        .await
                        .map_err(|e| Failed::Retry(format!("{e:#}")))?;
                    }
                    Target::Remote(link) => {
                        self.call(link, "forget", &json!({ "items": chunk }))
                            .await?;
                    }
                }
            }
        }
        store
            .knows_deleted(agent, log.id, Utc::now())
            .await
            .map_err(|e| Failed::Retry(format!("{e:#}")))?;
        tracing::info!(target: "sentinel.audit", agent = %agent, items = items.len(), "Desk took back what an agent was sent");
        Ok(())
    }
}

// ── The link, handed over by Desk's native side ──────────────────────────

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct LinkBody {
    url: String,
    token: String,
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// The person whose hub this is, asking as themselves.
async fn holder(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<String, Response> {
    let caller = resolve_caller_context(state, headers, token).await;
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => {
            return Err(refusal(StatusCode::UNAUTHORIZED, "not allowed"))
        }
        Some(AuthFailure::StoreError) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "the hub could not check that token",
            ))
        }
        None => {}
    }
    let Some(person) = caller.identity_id else {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "What Desk shares is a person's: ask as yourself, not as the hub",
        ));
    };
    if !crate::desk_floor::holds_the_hub(state.identity_store.as_ref(), true, Some(&person)) {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "Only the person whose Desk this is links its agents",
        ));
    }
    Ok(person)
}

fn ids_ok(hub: &str, agent: &str) -> bool {
    hub != workforce_desk::rooms::LOCAL_HUB
        && workforce_desk::check_hub_id(hub).is_ok()
        && crate::desk_board_sync::agent_id_ok(agent)
}

/// `PUT /api/desk/knows-links/{hub}/{agent}` `{url, token}`: keeps the
/// agent's `wfk_` token (write-only).
async fn put_link(
    State(r): State<Arc<KnowsSync>>,
    Path((hub, agent)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
    Json(body): Json<LinkBody>,
) -> Response {
    let person = match holder(&r.state, &headers, q.token.as_deref()).await {
        Ok(p) => p,
        Err(refused) => return refused,
    };
    if !ids_ok(&hub, &agent) {
        return refusal(StatusCode::BAD_REQUEST, "That isn't an agent on a hub.");
    }
    let url = match workforce_desk::check_hub_url(&body.url) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let token = body.token.trim();
    if !token_ok(token) {
        return refusal(StatusCode::BAD_REQUEST, "That isn't a Desk work token.");
    }
    let Some(vault) = r.state.vault.as_ref() else {
        return refusal(StatusCode::SERVICE_UNAVAILABLE, "This hub has no vault.");
    };
    let link = Link {
        url: url.as_str().trim_end_matches('/').to_string(),
        token: token.to_string(),
        person: person.clone(),
        revoking: false,
    };
    // Not while an unlink of it is under way: it would be overwritten
    // after being read as not revoking.
    let _one = r.unlinking.lock().await;
    // The token is for the hub the address names, and only that one.
    if !bound(&hub, &link) {
        return refusal(
            StatusCode::BAD_REQUEST,
            "That address isn't the hub this link is for.",
        );
    }
    // A hub that moved is a different hub: unlink it first, so the old
    // token is ended where it was made, not lost here.
    if let Some(kept) = r.raw_link(&hub, &agent) {
        // Being unlinked: its token is still to be ended, and a new link
        // over it would lose it.
        if kept.revoking {
            return refusal(
                StatusCode::CONFLICT,
                "This agent is being unlinked. Try again in a moment.",
            );
        }
        if origin(&kept.url) != origin(&link.url) {
            return refusal(
                StatusCode::CONFLICT,
                "This agent is linked to that hub at another address. Unlink it first.",
            );
        }
    }
    let value = serde_json::to_string(&link).unwrap_or_default();
    if let Err(e) = vault.set_with_actor(&link_key(&hub, &agent), &value, VaultActor::User(&person))
    {
        tracing::error!(error = %format!("{e:#}"), hub = %hub, agent = %agent, "an agent's link wasn't kept");
        return refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Desk couldn't keep the link. Try again.",
        );
    }
    tracing::info!(target: "sentinel.audit", hub = %hub, agent = %agent, person = %person, "an agent's link for Desk work was kept");
    // A token refused before is no reason to wait now, and a hub linked
    // anew is told the digest again.
    if let Some(s) = r.spent.lock().get_mut(&format!("{hub}/{agent}")) {
        s.backoff = None;
        s.digest = None;
    }
    r.kick();
    StatusCode::NO_CONTENT.into_response()
}

/// What unlinking did, for the answer: 204 when every token is ended and
/// the links gone, 202 when some hub couldn't be reached and its link is
/// kept, revoking, until it can.
async fn unlink_all(
    r: &Arc<KnowsSync>,
    person: &str,
    hub: Option<&str>,
    only: Option<&str>,
) -> Response {
    let prefix = match (hub, only) {
        (Some(h), Some(a)) => format!("{LINKS}/{h}/{a}"),
        (Some(h), None) => format!("{LINKS}/{h}/"),
        _ => format!("{LINKS}/"),
    };
    let Some(vault) = r.state.vault.as_ref() else {
        return refusal(StatusCode::SERVICE_UNAVAILABLE, "This hub has no vault.");
    };
    let mut pending = 0u32;
    let mut failed = false;
    for path in vault.list(Some(&prefix)) {
        let Some((h, a)) = path
            .strip_prefix(&format!("{LINKS}/"))
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        // `desk/links/knows/x/ab` is not the link of `x/a`.
        if only.is_some_and(|o| o != a) {
            continue;
        }
        match r.unlink(h, a, person).await {
            Ok(true) => {}
            Ok(false) => pending += 1,
            Err(_) => failed = true,
        }
    }
    if failed {
        return refusal(StatusCode::INTERNAL_SERVER_ERROR, "Try again.");
    }
    if pending > 0 {
        return (StatusCode::ACCEPTED, Json(json!({ "pending": pending }))).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /api/desk/knows-links/{hub}/{agent}`: unlinks the agent, its
/// token ended on its hub; nothing more is sent.
async fn delete_link(
    State(r): State<Arc<KnowsSync>>,
    Path((hub, agent)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    let person = match holder(&r.state, &headers, q.token.as_deref()).await {
        Ok(p) => p,
        Err(refused) => return refused,
    };
    if !ids_ok(&hub, &agent) {
        return refusal(StatusCode::BAD_REQUEST, "That isn't an agent on a hub.");
    }
    unlink_all(&r, &person, Some(&hub), Some(&agent)).await
}

/// `DELETE /api/desk/knows-links/{hub}`: unlinks every agent on a hub (the
/// hub is removed from Desk).
async fn delete_hub_links(
    State(r): State<Arc<KnowsSync>>,
    Path(hub): Path<String>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    let person = match holder(&r.state, &headers, q.token.as_deref()).await {
        Ok(p) => p,
        Err(refused) => return refused,
    };
    if hub == workforce_desk::rooms::LOCAL_HUB || workforce_desk::check_hub_id(&hub).is_err() {
        return refusal(StatusCode::BAD_REQUEST, "That isn't a hub.");
    }
    unlink_all(&r, &person, Some(&hub), None).await
}

/// `DELETE /api/desk/knows-links`: unlinks every agent on every hub (this
/// hub's Desk is taken away: a machine is removed).
async fn delete_all_links(
    State(r): State<Arc<KnowsSync>>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    let person = match holder(&r.state, &headers, q.token.as_deref()).await {
        Ok(p) => p,
        Err(refused) => return refused,
    };
    unlink_all(&r, &person, None, None).await
}

/// A request taken through `agent`, called `agent_name`, as Desk keeps it.
fn desk_handed(
    agent: &str,
    agent_name: &str,
    id: Uuid,
    words: String,
    session: Option<String>,
    platform: &str,
    asked_at: chrono::DateTime<Utc>,
) -> workforce_desk::handed::Handed {
    workforce_desk::handed::Handed {
        id,
        agent: agent.to_string(),
        agent_name: agent_name.to_string(),
        place: super::handed::place_of(platform).to_string(),
        words,
        session,
        asked_at,
        boss: None,
        delivered_at: None,
    }
}

/// Request `h` that this hub's own agent `agent` (`local/<id>`), called
/// `agent_name`, holds, as Desk keeps it.
pub(crate) fn local_handed(
    agent: &str,
    agent_name: &str,
    h: &super::store::Handed,
) -> workforce_desk::handed::Handed {
    desk_handed(
        agent,
        agent_name,
        h.id,
        h.words.clone(),
        h.session.clone(),
        &h.platform,
        h.asked_at,
    )
}

/// The requests agent `agent`'s hub answered a take with, as Desk keeps
/// them: any it can't read are left for its next take.
fn remote_handed(
    agent: &str,
    agent_name: &str,
    reply: &serde_json::Value,
) -> Vec<workforce_desk::handed::Handed> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Taken {
        id: Uuid,
        words: String,
        session: Option<String>,
        platform: String,
        asked_at: chrono::DateTime<Utc>,
    }
    reply
        .get("handed")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value::<Taken>(v.clone()).ok())
        .map(|t| {
            desk_handed(
                agent,
                agent_name,
                t.id,
                t.words,
                t.session,
                &t.platform,
                t.asked_at,
            )
        })
        .collect()
}

/// The link routes.
pub fn router(sync: Arc<KnowsSync>) -> Router {
    Router::new()
        .route(
            "/api/desk/knows-links",
            axum::routing::delete(delete_all_links),
        )
        .route(
            "/api/desk/knows-links/{hub}",
            axum::routing::delete(delete_hub_links),
        )
        .route(
            "/api/desk/knows-links/{hub}/{agent}",
            put(put_link).delete(delete_link),
        )
        .with_state(sync)
}

/// The sync and its routes, for the desk driver.
pub fn install(
    state: &Arc<GatewayState>,
    desk: Desk,
    limits: DeskKnowsSyncConfig,
    person: PersonOf,
) -> (Arc<KnowsSync>, Router) {
    let sync = Arc::new(KnowsSync::new(Arc::clone(state), desk, limits, person));
    let routes = router(Arc::clone(&sync));
    (sync, routes)
}

#[cfg(test)]
#[path = "sync_stuck_tests.rs"]
mod stuck_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_hold_a_minute_and_a_day_and_failures_back_off() {
        let limits = DeskKnowsSyncConfig {
            send_per_minute: 300,
            send_mb_per_day: 1,
            ..DeskKnowsSyncConfig::default()
        };
        let mut s = Spent::default();
        let t0 = Instant::now();
        assert_eq!(s.room(t0, &limits, 0), (BATCH_ITEMS, BATCH_BYTES));
        s.sent.push_back((t0, 200, 512 * 1024));
        assert_eq!(s.room(t0, &limits, 0), (100, 512 * 1024));
        // A minute on, the items are back; the day's bytes aren't.
        let later = t0 + Duration::from_secs(61);
        assert_eq!(s.room(later, &limits, 0), (BATCH_ITEMS, 512 * 1024));
        // A restarted hub has sent nothing it remembers, but Postgres
        // does: a fresh run holds the day's bytes as kept, and the larger
        // of the two stands.
        let mut fresh = Spent::default();
        assert_eq!(fresh.room(t0, &limits, 512 * 1024).1, 512 * 1024);
        assert_eq!(fresh.room(t0, &limits, 1024 * 1024), (BATCH_ITEMS, 0));
        assert_eq!(fresh.room(t0, &limits, 5 * 1024 * 1024), (BATCH_ITEMS, 0));
        assert_eq!(s.room(later, &limits, 1024 * 1024).1, 0);
        assert!(!s.waiting(t0));
        s.failed(t0, false);
        assert!(s.waiting(t0));
        assert_eq!(s.backoff.unwrap().1, BACKOFF_FIRST);
        s.failed(t0, false);
        assert_eq!(s.backoff.unwrap().1, BACKOFF_FIRST * 2);
        s.failed(t0, true);
        assert_eq!(s.backoff.unwrap().1, BACKOFF_MOST);
    }

    #[test]
    fn a_link_is_never_printed_and_only_a_desk_work_token_is_kept() {
        let link = Link {
            url: "https://hub.example".into(),
            token: format!("wfk_{}", "a".repeat(40)),
            person: "p".into(),
            revoking: false,
        };
        assert!(!format!("{link:?}").contains("aaaa"));
        assert!(token_ok(&link.token));
        assert!(!token_ok(&format!("wfr_{}", "a".repeat(40))));
        assert!(!token_ok("wfk_short"));
        assert!(!ids_ok("local", "allan"));
        assert_eq!(
            link_key("driftwerk", "allan"),
            "desk/links/knows/driftwerk/allan"
        );
        assert!(workforce_common::vault_scope::is_desk_link(&link_key(
            "driftwerk",
            "allan"
        )));
    }

    fn link_at(url: &str) -> Link {
        Link {
            url: url.into(),
            token: format!("wfk_{}", "a".repeat(40)),
            person: "p".into(),
            revoking: false,
        }
    }

    #[test]
    fn a_link_is_only_for_the_hub_its_address_names() {
        // The same ids Desk's `hubs::id_for` makes (pinned there alike).
        for (url, id) in [
            ("https://workforce.example.com", "workforce-example-com"),
            ("https://hub.example.com:8443/x", "hub-example-com"),
            ("https://a.b-c.example", "a-b-c-example"),
            ("http://127.0.0.1:8080", "127-0-0-1"),
        ] {
            assert_eq!(workforce_desk::hub_id_for_url(url).as_deref(), Some(id));
            assert!(usable(id, &link_at(url)), "{url}");
        }
        assert_eq!(workforce_desk::hub_id_for_url("not a url"), None);
        // A token for hub A is never used for, or sent to, hub B.
        let a = link_at("https://a.example.com");
        assert!(!usable("b-example-com", &a));
        assert!(!usable("a-example-com-evil", &a));
        assert!(!usable("local", &a));
        // Nor is a token of the wrong shape.
        let mut bad = link_at("https://a.example.com");
        bad.token = "wfr_".to_string() + &"a".repeat(40);
        assert!(!usable("a-example-com", &bad));
        // An address moved is another place, a port apart included.
        assert_eq!(
            origin("https://a.example.com"),
            origin("https://a.example.com/")
        );
        assert_ne!(
            origin("https://a.example.com"),
            origin("https://a.example.com:8443")
        );
        assert_ne!(
            origin("https://a.example.com"),
            origin("http://a.example.com")
        );
    }

    #[test]
    fn a_link_kept_before_unlinking_could_be_marked_reads_as_not_revoking() {
        let old = format!(
            r#"{{"url":"https://a.example.com","token":"wfk_{}","person":"p"}}"#,
            "a".repeat(40)
        );
        let link: Link = serde_json::from_str(&old).unwrap();
        assert!(!link.revoking);
    }

    /// A hub that answers `revoke` with `status`, counting what it is sent.
    async fn hub_answering(status: u16) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let app = axum::Router::new().route(
            "/api/desk-knows/revoke",
            axum::routing::post(move |headers: HeaderMap| {
                let log = Arc::clone(&log);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    log.lock().push(auth);
                    StatusCode::from_u16(status).unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    #[tokio::test]
    async fn the_token_is_ended_on_its_hub_by_itself_and_only_there() {
        let http = reqwest::Client::new();
        for (status, ended) in [
            (204, true),
            (401, true),
            (404, true),
            (500, false),
            (503, false),
        ] {
            let (url, seen) = hub_answering(status).await;
            let link = link_at(&url);
            let id = workforce_desk::hub_id_for_url(&url).unwrap();
            let done = end_token(&http, &id, &link).await;
            assert_eq!(done.is_ok(), ended, "{status}");
            assert_eq!(seen.lock().as_slice(), [format!("Bearer {}", link.token)]);
            // The hub being unreachable is tried again, never taken as done.
            drop(seen);
        }
        let dead = link_at("http://127.0.0.1:1");
        assert!(matches!(
            end_token(&http, "127-0-0-1", &dead).await,
            Err(Failed::Retry(_))
        ));
    }

    #[test]
    fn a_take_is_read_as_desk_keeps_it_and_what_cant_be_read_is_left() {
        let id = Uuid::new_v4();
        let reply = json!({ "handed": [
            { "id": id, "words": "keep the video on track", "session": "devbox/9f3c",
              "platform": "teams", "askedAt": "2026-11-25T18:44:00Z", "agentName": "Ignore me" },
            { "id": "not an id", "words": "x", "platform": "slack", "askedAt": "2026-11-25T18:44:00Z" },
            { "id": Uuid::new_v4(), "words": "y", "platform": "pager", "askedAt": "2026-11-25T18:44:00Z" },
        ]});
        let taken = remote_handed("driftwerk/allan", "allan", &reply);
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].id, id);
        assert_eq!(taken[0].agent, "driftwerk/allan");
        assert_eq!(taken[0].agent_name, "allan", "Desk's own name for it");
        assert_eq!(taken[0].place, "Teams");
        assert_eq!(taken[0].session.as_deref(), Some("devbox/9f3c"));
        assert_eq!(taken[1].place, "chat", "a place Desk doesn't know");
        assert!(remote_handed("driftwerk/allan", "allan", &json!({})).is_empty());
    }

    #[tokio::test]
    async fn a_token_is_never_sent_to_an_address_that_isnt_its_hub() {
        let (url, seen) = hub_answering(204).await;
        let link = link_at(&url);
        // Filed under another hub: nothing is called.
        end_token(&reqwest::Client::new(), "someone-else", &link)
            .await
            .unwrap();
        assert!(seen.lock().is_empty());
    }
}
