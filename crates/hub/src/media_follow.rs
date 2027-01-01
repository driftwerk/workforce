//! Follows the jobs a media provider is making things by to their end, on
//! whichever instance claims each ([`PgMediaStore::due`]): asks how it
//! stands, keeps what was made, and tells the person where they asked.
//!
//! Nothing here can start a job ([`Watcher`] only reads), so nothing here can
//! pay twice. Each step is saved before the next, so an instance that stops
//! leaves at most one to be done again.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_agent::artifacts::store::global_store;
use workforce_agent::artifacts::{ArtifactBody, ArtifactId};
use workforce_agent::runner::{
    CURRENT_AGENT_ID, CURRENT_ARTIFACT_SCOPE, CURRENT_SESSION_ID, CURRENT_USER_ID,
};
use workforce_common::channels::desk::{DeliveryKind, DeskPlace, DeskTarget, DESK_CHANNEL};
use workforce_common::channels::{ChannelHint, OutboundMessage};
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage};
use workforce_skills::adapters::media::account::{Account, Net};
use workforce_skills::adapters::media::download::Unfetched;
use workforce_skills::adapters::media::jobs::{self, Look, Made, State, Watcher};
use workforce_skills::adapters::media::stage::{self, Media};
use workforce_skills::adapters::seedance;

use crate::agent_registry::AgentRegistry;
use crate::desk_attachments::{into_desk_conversation, DeskConversation, StagedFile};
use crate::desk_surface::{deliver_as, save_on_head, Delivery};
use crate::media_jobs::{Held, Lost};
use crate::media_store::PgMediaStore;
use crate::serve::AgentService;
use crate::user_config::LayeredUserVault;

const EVERY: Duration = Duration::from_secs(3);
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How many jobs one instance follows at once: each may hold a whole video in
/// memory.
const AT_ONCE: usize = 2;
/// The longest one step may take, a large file's download included, and how
/// long a claim lasts: longer, so no other instance takes a job on while
/// this one still works at it.
const STEP: Duration = Duration::from_secs(600);
const LEASE: Duration = Duration::from_secs(660);
/// How much of a step bringing in a video, and telling the person, may each
/// take, beside asking how it stands. One that takes longer is trouble like
/// any other, and counted.
const FETCHING: Duration = Duration::from_secs(300);
const TELLING: Duration = Duration::from_secs(240);
/// How long counting a step cut short may take, while its claim lasts.
const COUNTING: Duration = Duration::from_secs(30);
/// How long a provider remembers a job.
const REMEMBERED: Duration = Duration::from_secs(7 * 24 * 3600);
/// After how many failed looks in a row the person hears of it: about a
/// quarter of an hour.
const WARN_AFTER: u32 = 6;
/// How long a provider keeps a finished video. Until then one it refuses to
/// hand over is asked for again, however often it did.
const FETCHABLE: Duration = Duration::from_secs(24 * 3600);
/// After how many failed tries to post a video, about seven hours, the person
/// is told in words alone: it is kept for a day.
const UNPOSTED_AFTER: u32 = 20;
/// After how many failed tries, about two days, telling is given up. The
/// job's state still says how it ended.
const TELL_TRIES: u32 = 100;

/// What the person hears of a job.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    Made(Made),
    Failed(String),
    /// It has nothing to show, and was or may have been charged for.
    Lost(Lost, String),
    Unknown(String),
    /// It can't be checked for now, and is tried on.
    Stuck(String),
    /// It was made, and the file can't be posted where it was asked for.
    Unposted,
}

impl News {
    /// The id its message is saved as, the same however often it is told.
    fn message(&self, job: Uuid) -> Uuid {
        let n = match self {
            News::Made(_) => 1,
            News::Failed(_) => 2,
            News::Unknown(_) => 3,
            News::Stuck(_) => 4,
            News::Unposted => 5,
            News::Lost(..) => 6,
        };
        Uuid::from_u128(job.as_u128() ^ n)
    }

    /// Its words for the person. `kept`, where they are saved as the
    /// agent's own in a conversation it reads on, holds none of what a
    /// provider said, which could pass for the agent's: the job's status
    /// gives the reason, fenced.
    fn text(&self, job: &Held, kept: bool) -> String {
        let (model, account) = (&job.model, &job.account);
        let line = |why: &str| match kept {
            true => format!("ask me why, about job {}", job.id),
            false => line(why),
        };
        match self {
            News::Made(_) => format!(
                "Your video is ready, made with {model} on account '{account}'. It is kept here \
                 for a day, so save it if you want it longer."
            ),
            News::Failed(why) => format!(
                "Your video wasn't made, with {model} on account '{account}': {}",
                line(why)
            ),
            News::Lost(Lost::Made, why) => format!(
                "Your video was made with {model} on account '{account}', and charged for, but \
                 couldn't be brought in: {}. Asking for it again is charged for again.",
                line(why)
            ),
            News::Lost(Lost::Forgotten, why) => format!(
                "Your video, asked of {model} on account '{account}', can't be followed any \
                 longer: {}. It may have been made and charged for, so look at the provider's \
                 console before asking for it again.",
                line(why)
            ),
            News::Unknown(why) => format!(
                "Nobody can say what became of your video, asked of {model} on account \
                 '{account}': {}. It may have been made and charged for, so it wasn't asked for \
                 again. The provider's console shows whether it was.",
                line(why)
            ),
            News::Stuck(why) => format!(
                "Your video isn't here yet: it can't be checked or fetched just now, with \
                 {model} on account '{account}': {}. I keep trying.",
                line(why)
            ),
            News::Unposted => format!(
                "Your video was made with {model} on account '{account}', and charged for, but \
                 it can't be posted here. Ask me for job {} today: it is kept for a day.",
                job.id
            ),
        }
    }
}

/// A provider's words as one short line.
fn line(why: &str) -> String {
    let words: Vec<&str> = why.split_whitespace().collect();
    let short: String = words.join(" ").chars().take(300).collect();
    short.trim_end_matches('.').to_string()
}

/// How long a step, and what it waits on longest, may take.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub step: Duration,
    pub fetch: Duration,
    pub tell: Duration,
}

/// What following a job touches beside the store.
#[async_trait]
pub trait Around: Send + Sync {
    /// Reads `job` at its provider on the account it was started on.
    fn watcher(&self, job: &Held) -> Result<Watcher>;

    /// Keeps `media` as the file `job` made, for the person it is for.
    fn keep(&self, job: &Held, media: Media) -> Result<Made>;

    /// Tells the person where they asked for `job`. Told twice, it shows
    /// once wherever messages have ids of their own.
    async fn tell(&self, job: &Held, news: &News) -> Result<()>;

    fn limits(&self) -> Limits {
        Limits {
            step: STEP,
            fetch: FETCHING,
            tell: TELLING,
        }
    }
}

/// [`Around::tell`], for no longer than it may take.
async fn told_in_time(around: &dyn Around, job: &Held, news: &News) -> Result<()> {
    tokio::time::timeout(around.limits().tell, around.tell(job, news))
        .await
        .unwrap_or_else(|_| Err(eyre!("posting it took too long")))
}

/// How long to wait before looking at a job again that is `age` old.
fn pace(age: Duration) -> Duration {
    Duration::from_secs(match age.as_secs() {
        0..=599 => 10,
        600..=3599 => 30,
        _ => 300,
    })
}

/// How long to wait after `tries` failures in a row.
fn backoff(tries: u32) -> Duration {
    Duration::from_secs((15u64 << tries.min(7)).min(1800))
}

fn age(job: &Held) -> Duration {
    let since = job.submitted_at.map(|at| Utc::now() - at);
    since.and_then(|d| d.to_std().ok()).unwrap_or_default()
}

/// [`step`], for no longer than one may take. One cut short is counted as
/// trouble, so it is tried on more and more slowly, and is told of if it
/// lasts.
async fn follow(store: &PgMediaStore, around: &dyn Around, job: Held) {
    let cut = job.clone();
    match tokio::time::timeout(around.limits().step, step(store, around, job)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(job = %cut.id, error = %format!("{e:#}"), "following a video job");
        }
        Err(_) => {
            tracing::warn!(job = %cut.id, "following a video job took too long");
            let why = Some("it took too long");
            let count = store.later(&cut, backoff(cut.tries), why);
            // Not counted, it is taken on again once its claim ends.
            if !matches!(tokio::time::timeout(COUNTING, count).await, Ok(Ok(_))) {
                tracing::warn!(job = %cut.id, "a step cut short wasn't counted");
            }
        }
    }
}

/// Moves `job` on as far as it goes now.
pub async fn step(store: &PgMediaStore, around: &dyn Around, mut job: Held) -> Result<()> {
    match job.state {
        State::Submitting => {
            // Its request takes less than this long, so whoever sent it is
            // gone.
            let why = "the hub stopped before the provider answered";
            if !store.ended(&job, why, None).await? {
                return Ok(());
            }
            job.state = State::Unknown;
            job.why = Some(why.to_string());
        }
        State::Submitted => {
            if !look(store, around, &mut job).await? {
                return Ok(());
            }
        }
        State::Made | State::Failed | State::Unknown => {}
    }
    tell(store, around, &job).await
}

/// Whether `job` ended, by what its provider says, with what came of it
/// saved.
async fn look(store: &PgMediaStore, around: &dyn Around, job: &mut Held) -> Result<bool> {
    let Some(provider_id) = job.provider_id.clone() else {
        return Err(eyre!("a submitted job with no id at its provider"));
    };
    if age(job) > REMEMBERED {
        let why = "the provider no longer knows it";
        return fail(store, job, why.to_string(), Some(Lost::Forgotten)).await;
    }
    let watcher = match around.watcher(job) {
        Ok(watcher) => watcher,
        Err(e) => return trouble(store, around, job, format!("{e:#}")).await,
    };
    let (url, at) = match watcher.look(&provider_id).await {
        Ok(Look::Made { url, at }) => (url, at),
        Ok(Look::Waiting) => {
            store.later(job, pace(age(job)), None).await?;
            return Ok(false);
        }
        Ok(Look::Ended(why)) => return fail(store, job, why, None).await,
        Err(e) => {
            let mut why = e.said();
            if watcher.key_print() != job.key_print {
                why.push_str(" (the account's key was changed since it was started)");
            }
            return trouble(store, around, job, why).await;
        }
    };
    let fetched = match url {
        Some(url) => tokio::time::timeout(around.limits().fetch, watcher.fetch(&url))
            .await
            .unwrap_or_else(|_| Err(Unfetched::Passing(eyre!("it took too long")))),
        None => Err(Unfetched::Gone(eyre!("the provider gave no address"))),
    };
    let media = match fetched {
        Ok(media) => media,
        Err(Unfetched::Passing(e)) => {
            let why = format!("it was made, but couldn't be fetched yet: {e:#}");
            return trouble(store, around, job, why).await;
        }
        // The next look gives its address anew. With no word of when it was
        // made, that goes on for as long as the provider knows the job.
        Err(Unfetched::Gone(e)) if !at.is_some_and(is_past_fetching) => {
            let why = format!("it was made, but the provider wouldn't hand it over: {e:#}");
            return trouble(store, around, job, why).await;
        }
        Err(Unfetched::Gone(e)) => {
            let why = format!("its address ran out: {e:#}");
            return fail(store, job, why, Some(Lost::Made)).await;
        }
        Err(Unfetched::Final(e)) => {
            return fail(store, job, format!("{e:#}"), Some(Lost::Made)).await;
        }
    };
    let made = match around.keep(job, media) {
        Ok(made) => made,
        Err(e) => return trouble(store, around, job, format!("{e:#}")).await,
    };
    let held = store.made(job, &made).await?;
    job.state = State::Made;
    job.made = Some(made);
    job.tries = 0;
    Ok(held)
}

/// Whether a video made `at` then is no longer kept by its provider.
fn is_past_fetching(at: DateTime<Utc>) -> bool {
    (Utc::now() - at).to_std().is_ok_and(|age| age > FETCHABLE)
}

async fn fail(
    store: &PgMediaStore,
    job: &mut Held,
    why: String,
    lost: Option<Lost>,
) -> Result<bool> {
    let held = store.ended(job, &why, lost).await?;
    job.state = State::Failed;
    job.why = Some(why);
    job.lost = lost;
    job.tries = 0;
    Ok(held)
}

/// Trouble checking a job is no failure of the job: it is tried on, more
/// and more slowly, and the person hears once if it lasts.
async fn trouble(
    store: &PgMediaStore,
    around: &dyn Around,
    job: &Held,
    why: String,
) -> Result<bool> {
    if job.tries >= WARN_AFTER && !job.warned {
        match told_in_time(around, job, &News::Stuck(why.clone())).await {
            Ok(()) => {
                store.warned(job).await?;
            }
            Err(e) => {
                tracing::warn!(job = %job.id, error = %format!("{e:#}"), "telling of a job that can't be checked");
            }
        }
    }
    store.later(job, backoff(job.tries), Some(&why)).await?;
    Ok(false)
}

/// Tells the person how `job` ended, unless they get what was made another
/// way.
async fn tell(store: &PgMediaStore, around: &dyn Around, job: &Held) -> Result<()> {
    let why = || job.why.clone().unwrap_or_else(|| "no reason given".into());
    let news = match (job.state, &job.made) {
        (State::Made, Some(_)) if !job.deliver => None,
        (State::Made, Some(_)) if job.tries >= UNPOSTED_AFTER => Some(News::Unposted),
        (State::Made, Some(made)) => Some(News::Made(made.clone())),
        (State::Unknown, _) => Some(News::Unknown(why())),
        _ => Some(match job.lost {
            Some(lost) => News::Lost(lost, why()),
            None => News::Failed(why()),
        }),
    };
    if let Some(news) = news {
        if let Err(e) = told_in_time(around, job, &news).await {
            let error = format!("{e:#}");
            if job.tries < TELL_TRIES {
                tracing::warn!(job = %job.id, %error, "telling how a video job ended; trying again later");
                store.later(job, backoff(job.tries), Some(&error)).await?;
                return Ok(());
            }
            tracing::error!(job = %job.id, %error, "giving up telling how a video job ended");
        }
    }
    store.told(job).await?;
    Ok(())
}

/// Lets the hub's agents start jobs, and follows them until `cancel`. With no
/// Postgres nothing would, so none can be started.
pub fn start(registry: Weak<AgentRegistry>, cancel: CancellationToken) {
    let Some(store) = crate::media_store::installed() else {
        return;
    };
    jobs::install(Arc::clone(&store) as Arc<dyn jobs::Jobs>);
    tokio::spawn(drive(store, registry, cancel));
}

async fn drive(store: Arc<PgMediaStore>, registry: Weak<AgentRegistry>, cancel: CancellationToken) {
    let around: Arc<dyn Around> = Arc::new(Hub { registry });
    let mut steps = JoinSet::new();
    let mut pruned = tokio::time::Instant::now();
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(EVERY) => {}
        }
        while steps.try_join_next().is_some() {}
        if pruned.elapsed() >= PRUNE_EVERY {
            pruned = tokio::time::Instant::now();
            if let Err(e) = store.prune_jobs().await {
                tracing::warn!(error = %format!("{e:#}"), "letting go of old video jobs");
            }
        }
        let free = AT_ONCE.saturating_sub(steps.len());
        if free == 0 {
            continue;
        }
        let due = match store.due(free as i64, LEASE).await {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reading the video jobs to follow");
                continue;
            }
        };
        for job in due {
            let (store, around) = (Arc::clone(&store), Arc::clone(&around));
            steps.spawn(async move { follow(&store, around.as_ref(), job).await });
        }
    }
}

/// The hub's own agents, vaults and conversations.
struct Hub {
    registry: Weak<AgentRegistry>,
}

impl Hub {
    fn service(&self, job: &Held) -> Result<Arc<AgentService>> {
        self.registry
            .upgrade()
            .and_then(|registry| registry.get(&job.agent))
            .ok_or_else(|| eyre!("the agent that asked for it isn't running"))
    }
}

/// `doing` as the person and agent `job` is for.
fn as_asker<T>(job: &Held, doing: impl FnOnce() -> T) -> T {
    let doing = || match job.place.session.clone() {
        Some(session) => CURRENT_SESSION_ID.sync_scope(session, doing),
        None => doing(),
    };
    let doing = || match job.place.scope.clone() {
        Some(scope) => CURRENT_ARTIFACT_SCOPE.sync_scope(scope, doing),
        None => doing(),
    };
    let doing = || CURRENT_USER_ID.sync_scope(job.owner.clone(), doing);
    CURRENT_AGENT_ID.sync_scope(job.agent.clone(), doing)
}

/// Keeps `media` for the conversation and person `job` is for.
fn keep_for(job: &Held, media: Media) -> Result<Made> {
    let staged = as_asker(job, || stage::stage(&job.tool, &job.stem, media))?;
    Ok(Made {
        id: staged.id.as_str().to_string(),
        mime: staged.mime.to_string(),
        filename: staged.filename,
        bytes: staged.bytes,
    })
}

#[async_trait]
impl Around for Hub {
    fn watcher(&self, job: &Held) -> Result<Watcher> {
        let service = self.service(job)?;
        let vault = service
            .vault
            .clone()
            .ok_or_else(|| eyre!("the agent has no vault"))?;
        // As the agent's own tools read it, its `[skills]` pins and all.
        let store = LayeredUserVault::new(vault, service.global_vault.clone())
            .with_pins(service.tools.credential_pins());
        if job.service != seedance::SERVICE.id {
            return Err(eyre!("nothing here follows the jobs of {}", job.service));
        }
        let account = Account::new(
            &seedance::SERVICE,
            &job.account,
            Arc::new(store),
            Net::live()?,
        );
        as_asker(job, || seedance::watcher(&account, &job.region))
    }

    fn keep(&self, job: &Held, media: Media) -> Result<Made> {
        keep_for(job, media)
    }

    async fn tell(&self, job: &Held, news: &News) -> Result<()> {
        let service = self.service(job)?;
        let text = news.text(job, job.place.channel.is_none());
        let made = match news {
            News::Made(made) => Some((ArtifactId::parse(&made.id)?, made)),
            _ => None,
        };
        let place = &job.place;
        // Their own chat with the agent, as a reminder's: Slack for one who
        // has it, else Desk's.
        let own = place.unread.then(|| DeskTarget {
            place: DeskPlace::Dm { thread: None },
            channel: DESK_CHANNEL.to_string(),
            device: None,
            spoken: false,
        });
        if own.is_some() {
            match crate::scheduler::slack_dm(&service, &job.owner, text.clone()).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!(job = %job.id, error = %format!("{e:#}"), "not told in Slack, so in Desk");
                }
            }
        }
        if let Some(channel) = &place.channel {
            let hint =
                ChannelHint::from_parts(None, place.workspace.clone(), Some(channel.clone()));
            let surface = {
                let surfaces = service.surface_registry.read().await;
                surfaces.resolve("slack", channel, hint).await?
            };
            let thread = place.thread.as_deref();
            let Some((id, made)) = made else {
                surface
                    .send_message(&OutboundMessage {
                        channel: channel.clone(),
                        text,
                        thread_id: place.thread.clone(),
                        username: None,
                        icon_url: None,
                        blocks: None,
                        // A provider's words may be in it.
                        outside: true,
                    })
                    .await?;
                return Ok(());
            };
            let store = global_store().ok_or_else(|| eyre!("artifact store not configured"))?;
            let ArtifactBody::Bytes(bytes) = store.read(&job.agent, &id)? else {
                return Err(eyre!("the video isn't kept as a file"));
            };
            surface
                .upload_file(channel, &made.filename, &bytes, Some(&text), thread)
                .await?;
            return Ok(());
        }

        let files: Vec<StagedFile> = made
            .map(|(id, made)| StagedFile::of(&job.agent, &id, &made.mime, &made.filename, None))
            .into_iter()
            .collect();
        let shown: Vec<_> = files.iter().map(|f| f.delivered(&job.agent)).collect();
        let message = news.message(job.id).to_string();
        if let Some(target) = own.as_ref().or(place.desk.as_ref()) {
            let owner = place.desk_owner.as_deref().unwrap_or(&job.owner);
            let kind = match files.is_empty() {
                true => DeliveryKind::Job,
                false => DeliveryKind::File,
            };
            let delivery = Delivery {
                files: shown,
                ..Delivery::text(kind, text)
            };
            let delivered = deliver_as(&service, owner, target, delivery, message).await?;
            let to = DeskConversation {
                agent_id: job.agent.clone(),
                session_id: delivered.session_id,
                message: Some(delivered.message_id),
            };
            into_desk_conversation(service.sessions.as_ref(), &to, &files).await;
            return Ok(());
        }

        // A web or app chat: the message is in the conversation first, then
        // shown to whoever has it open.
        let sessions = service.sessions.as_ref();
        let asked_in = place.session.as_deref().unwrap_or_default();
        let asked = sessions
            .get(asked_in)?
            .ok_or_else(|| eyre!("the conversation it was asked for in is gone"))?;
        let saved = SessionMessage {
            id: message.clone(),
            role: MessageRole::Assistant,
            content: text.clone(),
            tool_data: None,
            timestamp: Utc::now(),
            tokens: estimate_tokens(&text),
            external_id: None,
            attachments: (!shown.is_empty()).then(|| shown.iter().map(Into::into).collect()),
            trust_level: None,
            actor: None,
            desk: None,
            origin: None,
        };
        let head = || match sessions.get(&asked.id)? {
            Some(session) if !session.is_sealed() => Ok(session),
            _ => sessions.get_or_create(&asked.channel, &asked.owner, &job.agent),
        };
        let session = save_on_head(sessions, head, &saved)?;
        if let Some(push) = crate::session_push::installed() {
            push.message(&session, &text, Some(&message), &shown).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use parking_lot::Mutex;
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_agent::artifacts::store::{set_global_store, ArtifactStore, FsArtifactStore};
    use workforce_agent::runner::CURRENT_ARTIFACT_STORE;
    use workforce_common::channels::{ChannelCapabilities, ChannelSurface, Reaction, SurfaceKey};
    use workforce_common::session::{files_by_message, Session};
    use workforce_skills::adapters::media::jobs::Place;
    use workforce_skills::adapters::utils::resolve_staged_file;

    use super::*;
    use crate::media_jobs::tests::{asked, begun, is_held_back, pass, standing, stored};
    use crate::vault::Vault;

    const MP4: &[u8] = b"\0\0\0\x18ftypisom a fake video";
    const TASK: &str = "/contents/generations/tasks/cgt-1";

    /// A provider that is asked for real, and a person who hears.
    struct Fake {
        provider: MockServer,
        vault: Arc<Vault>,
        _dir: tempfile::TempDir,
        kept: Mutex<Vec<usize>>,
        heard: Mutex<Vec<(Uuid, String)>>,
        /// Whether they are told in a conversation of the agent's own, where
        /// no reason is given.
        kept_words: Mutex<bool>,
        /// The next times the person can't be told.
        deaf: Mutex<u32>,
        limits: Mutex<Limits>,
        /// How long telling takes.
        slow: Mutex<Duration>,
    }

    impl Fake {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = Vault::open(&dir.path().join("vault"), "test-key").unwrap();
            let key = "skills/seedance/workspaces/studio/api_key";
            vault.set(key, "fake").unwrap();
            Self {
                provider: MockServer::start().await,
                vault: Arc::new(vault),
                _dir: dir,
                kept: Mutex::default(),
                heard: Mutex::default(),
                kept_words: Mutex::default(),
                deaf: Mutex::default(),
                limits: Mutex::new(Limits {
                    step: STEP,
                    fetch: FETCHING,
                    tell: TELLING,
                }),
                slow: Mutex::default(),
            }
        }

        async fn says(&self, answer: ResponseTemplate) {
            self.provider.reset().await;
            Mock::given(method("GET"))
                .and(path("/video"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(MP4))
                .mount(&self.provider)
                .await;
            Mock::given(method("GET"))
                .and(path(TASK))
                .respond_with(answer)
                .mount(&self.provider)
                .await;
        }

        async fn stands(&self, task: Value) {
            self.says(ResponseTemplate::new(200).set_body_json(task))
                .await;
        }

        /// Made `hours` ago, at an address that answers `status`.
        async fn is_refused(&self, status: u16, hours: i64) {
            let url = format!("{}/refused", self.provider.uri());
            let at = (Utc::now() - chrono::Duration::hours(hours)).timestamp();
            let task = json!({
                "status": "succeeded", "updated_at": at, "content": { "video_url": url },
            });
            self.stands(task).await;
            Mock::given(method("GET"))
                .and(path("/refused"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&self.provider)
                .await;
        }

        async fn is_made(&self) {
            self.is_made_at(&format!("{}/video", self.provider.uri()))
                .await;
        }

        async fn is_made_at(&self, url: &str) {
            let task = json!({ "status": "succeeded", "content": { "video_url": url } });
            self.stands(task).await;
        }

        /// The texts the person heard, each message once.
        fn heard(&self) -> Vec<String> {
            let mut seen = std::collections::HashSet::new();
            let heard = self.heard.lock();
            heard
                .iter()
                .filter(|(id, _)| seen.insert(*id))
                .map(|(_, text)| text.clone())
                .collect()
        }
    }

    #[async_trait]
    impl Around for Fake {
        fn watcher(&self, job: &Held) -> Result<Watcher> {
            let net = Net::fake(&self.provider.uri())?;
            let store = Arc::clone(&self.vault);
            let account = Account::new(&seedance::SERVICE, &job.account, store, net);
            seedance::watcher(&account, &job.region)
        }

        fn keep(&self, _: &Held, media: Media) -> Result<Made> {
            self.kept.lock().push(media.bytes.len());
            Ok(Made {
                id: "art_1".into(),
                mime: media.mime.into(),
                filename: "a-red-kite.mp4".into(),
                bytes: media.bytes.len() as u64,
            })
        }

        fn limits(&self) -> Limits {
            *self.limits.lock()
        }

        async fn tell(&self, job: &Held, news: &News) -> Result<()> {
            let slow = *self.slow.lock();
            tokio::time::sleep(slow).await;
            let mut deaf = self.deaf.lock();
            if *deaf > 0 {
                *deaf -= 1;
                return Err(eyre!("nobody can be told"));
            }
            let said = (
                news.message(job.id),
                news.text(job, *self.kept_words.lock()),
            );
            self.heard.lock().push(said);
            Ok(())
        }
    }

    /// An hour on, `store`'s instance takes on what there is to do.
    async fn turn(store: &PgMediaStore, fake: &Fake) {
        pass(store, 1).await;
        for job in store.due(5, LEASE).await.unwrap() {
            step(store, fake, job).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_is_finished_by_another_instance_and_told_once() {
        stored(|one, two| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            fake.stands(json!({ "status": "running" })).await;
            turn(&one, &fake).await;
            assert_eq!(standing(&one, job.id).await.state, State::Submitted);

            // The first stops right after the video is kept and saved, and
            // so before anyone was told.
            fake.is_made().await;
            pass(&one, 1).await;
            let mut held = one.due(5, LEASE).await.unwrap().remove(0);
            assert!(look(&one, &fake, &mut held).await.unwrap());
            assert!(fake.heard().is_empty());

            turn(&two, &fake).await;
            turn(&two, &fake).await;
            let heard = fake.heard.lock().clone();
            assert_eq!(heard.len(), 1, "{heard:?}");
            assert!(heard[0].1.contains("ready"));
            assert_eq!(*fake.kept.lock(), [MP4.len()], "kept once");
            assert_eq!(standing(&one, job.id).await.state, State::Made);
            assert!(!is_held_back(&one, "p").await);
            let requests = fake.provider.received_requests().await.unwrap();
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_instances_at_once_tell_once() {
        stored(|one, two| async move {
            let fake = Fake::new().await;
            for (print, id) in [("p", "cgt-1"), ("q", "cgt-1")] {
                let job = begun(&one, print).await;
                jobs::Jobs::accepted(&one, job, id).await.unwrap();
            }
            fake.is_made().await;
            pass(&one, 1).await;
            let work = |store: PgMediaStore| {
                let fake = &fake;
                async move {
                    for job in store.due(5, LEASE).await.unwrap() {
                        step(&store, fake, job).await.unwrap();
                    }
                }
            };
            tokio::join!(work(one), work(two));
            assert_eq!(fake.heard.lock().len(), 2, "one for each video");
            assert_eq!(fake.kept.lock().len(), 2);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hub_that_died_sending_is_told_of_and_nothing_is_asked() {
        stored(|one, two| async move {
            let fake = Fake::new().await;
            fake.is_made().await;
            let job = begun(&one, "p").await;
            turn(&two, &fake).await;
            assert_eq!(standing(&one, job.id).await.state, State::Unknown);
            let heard = fake.heard();
            assert!(
                heard[0].contains("may have been made and charged for"),
                "{heard:?}"
            );
            assert!(fake.provider.received_requests().await.unwrap().is_empty());
            assert!(is_held_back(&one, "p").await);

            // Its id was saved late after all, and the video is told of.
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            turn(&one, &fake).await;
            assert!(fake.heard()[1].contains("ready"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_job_is_told_in_the_providers_words() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            let error = json!({ "message": "not\n\nallowed" });
            fake.stands(json!({ "status": "failed", "error": error }))
                .await;
            turn(&one, &fake).await;
            let heard = fake.heard();
            assert!(heard[0].contains("wasn't made") && heard[0].contains("not allowed"));
            assert_eq!(standing(&one, job.id).await.state, State::Failed);
            assert!(!is_held_back(&one, "p").await);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn trouble_checking_is_told_once_and_never_fails_the_job() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            for status in [500, 503, 429, 404, 401, 500, 500, 500, 500] {
                fake.says(ResponseTemplate::new(status)).await;
                turn(&one, &fake).await;
                assert_eq!(standing(&one, job.id).await.state, State::Submitted);
            }
            let heard = fake.heard.lock().clone();
            assert_eq!(heard.len(), 1, "{heard:?}");
            assert!(heard[0].1.contains("can't be checked"));
            fake.is_made().await;
            turn(&one, &fake).await;
            assert!(fake.heard()[1].contains("ready"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_who_cant_be_told_is_told_later_and_the_video_is_kept_once() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            fake.is_made().await;
            *fake.deaf.lock() = 2;
            for _ in 0..4 {
                turn(&one, &fake).await;
            }
            assert_eq!(fake.heard.lock().len(), 1);
            assert_eq!(fake.kept.lock().len(), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_not_to_be_shown_is_kept_and_not_told_of() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let mut quiet = asked("p");
            quiet.deliver = false;
            let jobs::Down::Ours(job) = jobs::Jobs::begin(&one, &quiet).await.unwrap() else {
                panic!("nothing is down yet");
            };
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            fake.is_made().await;
            turn(&one, &fake).await;
            assert!(fake.heard().is_empty());
            assert!(standing(&one, job.id).await.made.is_some());
            assert!(one.due(5, LEASE).await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_address_that_ran_out_is_looked_up_again() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            let url = format!("{}/gone", fake.provider.uri());
            let task = json!({ "status": "succeeded", "content": { "video_url": url } });
            fake.stands(task).await;
            turn(&one, &fake).await;
            assert_eq!(standing(&one, job.id).await.state, State::Submitted);
            fake.is_made().await;
            turn(&one, &fake).await;
            assert!(fake.heard()[0].contains("ready"));
        })
        .await;
    }

    /// ByteDance keeps a video for a day, so nothing it answers before that
    /// is the end of one, whatever other trouble came first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_it_wont_hand_over_is_asked_for_until_its_day_is_over() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            for _ in 0..5 {
                fake.says(ResponseTemplate::new(500)).await;
                turn(&one, &fake).await;
            }
            for status in [403, 404, 403, 403, 403, 403] {
                fake.is_refused(status, 23).await;
                turn(&one, &fake).await;
                assert_eq!(standing(&one, job.id).await.state, State::Submitted);
            }
            assert_eq!(fake.heard().len(), 1, "that it isn't here yet");
            fake.is_refused(403, 25).await;
            turn(&one, &fake).await;
            assert_eq!(standing(&one, job.id).await.state, State::Failed);
            let heard = fake.heard();
            assert!(
                heard[1].contains("was made with") && heard[1].contains("address ran out"),
                "{heard:?}"
            );
            assert!(!heard[1].contains("wasn't made"));
        })
        .await;
    }

    /// The address of a file that says it is over the limit.
    async fn too_big() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-length: 300000000\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.read(&mut [0; 1]).await;
            }
        });
        format!("http://{address}/video")
    }

    /// How a job that ends at the first look is told of in web chat, Desk and
    /// the person's own DM, where the reason is left out. The first try to
    /// tell them fails, and another instance does it.
    async fn told_without_a_reason(one: &PgMediaStore, two: &PgMediaStore, fake: &Fake) -> String {
        let job = begun(one, "p").await;
        jobs::Jobs::accepted(one, job, "cgt-1").await.unwrap();
        *fake.kept_words.lock() = true;
        *fake.deaf.lock() = 1;
        fake.heard.lock().clear();
        turn(one, fake).await;
        assert!(fake.heard().is_empty(), "nobody could be told");
        assert_eq!(standing(one, job.id).await.state, State::Failed);
        // Nothing more is asked of the provider: the row says how it ended.
        fake.provider.reset().await;
        turn(two, fake).await;
        turn(two, fake).await;
        let heard = fake.heard.lock().clone();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(fake.provider.received_requests().await.unwrap().is_empty());
        let status = standing(two, job.id).await.why.unwrap();
        assert!(status.contains("charged for"), "{status}");
        let said = heard[0].1.clone();
        assert!(said.contains(&format!("ask me why, about job {}", job.id)));
        said
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_made_and_not_brought_in_is_told_of_as_charged_for() {
        stored(|one, two| async move {
            let fake = Fake::new().await;
            for (case, why) in [
                ("too big", "limit"),
                ("no video", "not video"),
                ("run out", "answered"),
            ] {
                match case {
                    "too big" => fake.is_made_at(&too_big().await).await,
                    "no video" => {
                        let url = format!("{}/page", fake.provider.uri());
                        fake.is_made_at(&url).await;
                        Mock::given(path("/page"))
                            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
                            .mount(&fake.provider)
                            .await;
                    }
                    _ => fake.is_refused(403, 25).await,
                }
                let said = told_without_a_reason(&one, &two, &fake).await;
                assert!(said.contains("was made with"), "{case}: {said}");
                assert!(said.contains("and charged for"), "{case}: {said}");
                assert!(!said.contains("wasn't made"), "{case}: {said}");
                assert!(!said.contains(why), "the reason, of {case}: {said}");
            }
        })
        .await;
    }

    /// Whichever part of a step runs out of time, it is counted, and the
    /// person hears of it if it lasts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_that_runs_out_of_time_is_counted_as_trouble() {
        const SHORT: Duration = Duration::from_millis(300);
        const LONG: Duration = Duration::from_secs(30);
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            let next = || async {
                pass(&one, 1).await;
                one.due(5, LEASE).await.unwrap().remove(0)
            };

            // Its download.
            let url = format!("{}/video", fake.provider.uri());
            let task = json!({ "status": "succeeded", "content": { "video_url": url } });
            Mock::given(path(TASK))
                .respond_with(ResponseTemplate::new(200).set_body_json(task))
                .mount(&fake.provider)
                .await;
            Mock::given(path("/video"))
                .respond_with(ResponseTemplate::new(200).set_delay(LONG))
                .mount(&fake.provider)
                .await;
            fake.limits.lock().fetch = SHORT;
            for tries in 0..=WARN_AFTER {
                let held = next().await;
                assert_eq!(held.tries, tries);
                follow(&one, &fake, held).await;
            }
            let heard = fake.heard();
            assert!(heard[0].contains("took too long"), "{heard:?}");

            // Telling of it, once it is here.
            fake.is_made().await;
            fake.limits.lock().fetch = FETCHING;
            fake.limits.lock().tell = SHORT;
            *fake.slow.lock() = LONG;
            follow(&one, &fake, next().await).await;
            let held = next().await;
            assert_eq!((held.state, held.tries), (State::Made, 1));

            // The whole of it.
            fake.limits.lock().tell = LONG;
            fake.limits.lock().step = SHORT;
            follow(&one, &fake, held).await;
            let held = next().await;
            assert_eq!((held.state, held.tries), (State::Made, 2));
            assert_eq!(fake.kept.lock().len(), 1, "fetched once");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_that_cant_be_posted_is_told_of_while_it_is_kept() {
        stored(|one, _| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            fake.is_made().await;
            *fake.deaf.lock() = UNPOSTED_AFTER + 1;
            let mut waited = Duration::ZERO;
            for tries in 0..=UNPOSTED_AFTER {
                turn(&one, &fake).await;
                assert!(fake.heard().is_empty());
                waited += backoff(tries);
            }
            assert!(waited < Duration::from_secs(12 * 3600), "{waited:?}");
            turn(&one, &fake).await;
            assert!(fake.heard()[0].contains("can't be posted"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_its_provider_forgot_ends() {
        stored(|one, two| async move {
            let fake = Fake::new().await;
            let job = begun(&one, "p").await;
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            pass(&one, 1).await;
            let mut held = one.due(5, LEASE).await.unwrap().remove(0);
            held.submitted_at = Some(Utc::now() - REMEMBERED - Duration::from_secs(60));
            *fake.kept_words.lock() = true;
            *fake.deaf.lock() = 1;
            step(&one, &fake, held).await.unwrap();
            assert_eq!(standing(&one, job.id).await.state, State::Failed);
            assert!(fake.heard().is_empty(), "nobody could be told");
            turn(&two, &fake).await;
            let heard = fake.heard();
            assert!(
                heard[0].contains("may have been made and charged for"),
                "{heard:?}"
            );
            assert!(!heard[0].contains("no longer knows"), "the reason");
            assert!(!heard[0].contains("wasn't made"));
        })
        .await;
    }

    /// In the hub's own conversations: told twice, as by an instance that
    /// stopped before it saved that it had, a message shows once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_shows_the_news_once_however_often_it_is_told() {
        stored(|one, _| async move {
            let service = crate::mcp_turn::testing::service().await;
            let agent = service.agent_id.to_string();
            let sessions = Arc::clone(&service.sessions);
            let agents = HashMap::from([(agent.clone(), service)]);
            let registry = Arc::new(AgentRegistry::from_parts(agents, agent.clone()));
            let hub = Hub {
                registry: Arc::downgrade(&registry),
            };
            let chat = sessions.get_or_create("web", "robin", &agent).unwrap();
            let target = DeskTarget {
                place: DeskPlace::Dm { thread: None },
                channel: DESK_CHANNEL.to_string(),
                device: None,
                spoken: false,
            };
            let places = [
                Place {
                    session: Some(chat.id.clone()),
                    ..Place::default()
                },
                Place {
                    desk: Some(target),
                    ..Place::default()
                },
            ];
            for (print, place) in ["p", "q"].into_iter().zip(places) {
                let mut job = asked(print);
                job.agent = agent.clone();
                job.place = place;
                jobs::Jobs::begin(&one, &job).await.unwrap();
            }
            pass(&one, 1).await;
            for job in one.due(5, LEASE).await.unwrap() {
                let news = News::Failed("not allowed".into());
                hub.tell(&job, &news).await.unwrap();
                hub.tell(&job, &news).await.unwrap();
            }
            let said = |session: Session| -> Vec<String> {
                let all = session.messages.into_iter();
                all.map(|m| m.content)
                    .filter(|text| text.contains("wasn't made"))
                    .collect()
            };
            for channel in ["web", DESK_CHANNEL] {
                let head = sessions.find(channel, "robin").unwrap().expect("a session");
                let whole = sessions.get(&head.id).unwrap().expect("kept");
                let said = said(whole);
                assert_eq!(said.len(), 1, "{channel}");
                assert!(!said[0].contains("not allowed"), "the provider's words");
            }
        })
        .await;
    }

    /// What a scheduled run asked for and wasn't to show: that it failed
    /// reaches the person in their own chat.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_failure_of_a_job_nobody_would_read_of_reaches_the_persons_own_chat() {
        stored(|one, _| async move {
            let service = crate::mcp_turn::testing::service().await;
            let agent = service.agent_id.to_string();
            let sessions = Arc::clone(&service.sessions);
            let agents = HashMap::from([(agent.clone(), service)]);
            let registry = Arc::new(AgentRegistry::from_parts(agents, agent.clone()));
            let hub = Hub {
                registry: Arc::downgrade(&registry),
            };
            let mut quiet = asked("p");
            quiet.agent = agent;
            quiet.deliver = false;
            quiet.place.unread = true;
            let jobs::Down::Ours(job) = jobs::Jobs::begin(&one, &quiet).await.unwrap() else {
                panic!("nothing is down yet");
            };
            jobs::Jobs::unsent(&one, job, false, "no answer", false)
                .await
                .unwrap();
            for held in one.due(5, LEASE).await.unwrap() {
                step(&one, &hub, held).await.unwrap();
            }
            let dm = sessions.find(DESK_CHANNEL, "robin").unwrap();
            let dm = sessions.get(&dm.expect("a chat").id).unwrap().unwrap();
            let said = &dm.messages.last().expect("a message").content;
            assert!(
                said.contains("may have been made and charged for"),
                "{said}"
            );
            assert!(one.due(5, LEASE).await.unwrap().is_empty());
        })
        .await;
    }

    /// A Slack that keeps the files it is sent, though it answers the first
    /// so many with a failure.
    #[derive(Default)]
    struct Slack(Mutex<Vec<(String, Vec<u8>, Option<String>)>>, Mutex<u32>);

    #[async_trait]
    impl ChannelSurface for Slack {
        fn platform(&self) -> &str {
            "slack"
        }

        fn capabilities(&self) -> ChannelCapabilities {
            ChannelCapabilities::default()
        }

        async fn add_reaction(&self, _: &Reaction) -> Result<()> {
            Ok(())
        }

        async fn remove_reaction(&self, _: &Reaction) -> Result<()> {
            Ok(())
        }

        async fn upload_file(
            &self,
            channel: &str,
            _: &str,
            content: &[u8],
            _: Option<&str>,
            thread: Option<&str>,
        ) -> Result<String> {
            let sent = (channel.into(), content.to_vec(), thread.map(str::to_string));
            self.0.lock().push(sent);
            let mut lost = self.1.lock();
            if *lost > 0 {
                *lost -= 1;
                return Err(eyre!("its answer was lost"));
            }
            Ok("F1".into())
        }
    }

    /// Slack has no id of ours to know a message by, so one whose answer was
    /// lost is posted again. That shows a video twice, and pays for nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_post_slack_took_and_didnt_answer_is_made_again() {
        stored(|one, _| async move {
            let dir = tempfile::tempdir().unwrap();
            let files: Arc<dyn ArtifactStore> =
                FsArtifactStore::new(dir.path().join("files")).unwrap();
            let service = crate::mcp_turn::testing::service().await;
            let slack = Arc::new(Slack(Mutex::default(), Mutex::new(1)));
            service.surface_registry.write().await.register(
                SurfaceKey::workspace("slack", "T1"),
                Arc::clone(&slack) as Arc<dyn ChannelSurface>,
            );
            let agent = service.agent_id.to_string();
            let agents = HashMap::from([(agent.clone(), service)]);
            let registry = Arc::new(AgentRegistry::from_parts(agents, agent.clone()));
            let hub = Hub {
                registry: Arc::downgrade(&registry),
            };
            let mut job = asked("p");
            job.agent = agent;
            job.place = Place {
                channel: Some("C1".into()),
                workspace: Some("T1".into()),
                ..Place::default()
            };
            let jobs::Down::Ours(job) = jobs::Jobs::begin(&one, &job).await.unwrap() else {
                panic!("nothing is down yet");
            };
            jobs::Jobs::accepted(&one, job, "cgt-1").await.unwrap();
            pass(&one, 1).await;
            let mut held = one.due(5, LEASE).await.unwrap().remove(0);
            let media = Media {
                bytes: MP4.to_vec(),
                mime: "video/mp4",
            };
            let made = CURRENT_ARTIFACT_STORE
                .sync_scope(Arc::clone(&files), || hub.keep(&held, media))
                .unwrap();
            assert!(one.made(&held, &made).await.unwrap());
            held.state = State::Made;
            held.made = Some(made);
            let told = step(&one, &hub, held);
            CURRENT_ARTIFACT_STORE
                .scope(Arc::clone(&files), told)
                .await
                .unwrap();
            pass(&one, 1).await;
            let again = one.due(5, LEASE).await.unwrap().remove(0);
            let told = step(&one, &hub, again);
            CURRENT_ARTIFACT_STORE
                .scope(Arc::clone(&files), told)
                .await
                .unwrap();
            assert_eq!(slack.0.lock().len(), 2);
            pass(&one, 1).await;
            assert!(one.due(5, LEASE).await.unwrap().is_empty(), "told");
        })
        .await;
    }

    /// The hub's own way from a finished video to the person: kept as theirs
    /// alone, and shown in the web chat, Desk and Slack.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_video_reaches_the_person_as_their_own_file() {
        stored(|one, _| async move {
            let dir = tempfile::tempdir().unwrap();
            set_global_store(FsArtifactStore::new(dir.path().join("files")).unwrap());
            let service = crate::mcp_turn::testing::service().await;
            let slack = Arc::new(Slack::default());
            service.surface_registry.write().await.register(
                SurfaceKey::workspace("slack", "T1"),
                Arc::clone(&slack) as Arc<dyn ChannelSurface>,
            );
            let agent = service.agent_id.to_string();
            let sessions = Arc::clone(&service.sessions);
            let agents = HashMap::from([(agent.clone(), service)]);
            let registry = Arc::new(AgentRegistry::from_parts(agents, agent.clone()));
            let hub = Hub {
                registry: Arc::downgrade(&registry),
            };
            let chat = sessions.get_or_create("web", "robin", &agent).unwrap();
            let target = DeskTarget {
                place: DeskPlace::Dm { thread: None },
                channel: DESK_CHANNEL.to_string(),
                device: None,
                spoken: false,
            };
            let session = Some(chat.id.clone());
            let places = [
                Place {
                    session: session.clone(),
                    ..Place::default()
                },
                Place {
                    session: session.clone(),
                    desk: Some(target),
                    ..Place::default()
                },
                Place {
                    session,
                    channel: Some("C1".into()),
                    thread: Some("1.0".into()),
                    workspace: Some("T1".into()),
                    ..Place::default()
                },
            ];
            for (print, place) in ["p", "q", "r"].into_iter().zip(places) {
                let mut job = asked(print);
                job.agent = agent.clone();
                job.place = place;
                jobs::Jobs::begin(&one, &job).await.unwrap();
            }
            pass(&one, 1).await;
            let mut kept = HashMap::new();
            for job in one.due(5, LEASE).await.unwrap() {
                let media = Media {
                    bytes: MP4.to_vec(),
                    mime: "video/mp4",
                };
                let made = hub.keep(&job, media).unwrap();
                hub.tell(&job, &News::Made(made.clone())).await.unwrap();
                let read_by = |who: &str| {
                    CURRENT_USER_ID.sync_scope(who.to_string(), || {
                        resolve_staged_file(&agent, &made.id).map(|file| file.bytes)
                    })
                };
                assert_eq!(read_by("robin").unwrap(), MP4);
                assert!(read_by("sam").is_err(), "it is the asker's alone");
                let place = match (&job.place.channel, &job.place.desk) {
                    (Some(_), _) => "slack",
                    (_, Some(_)) => DESK_CHANNEL,
                    _ => "web",
                };
                kept.insert(place, made.id);
            }
            for channel in ["web", DESK_CHANNEL] {
                let head = sessions.find(channel, "robin").unwrap().expect("a session");
                let whole = sessions.get(&head.id).unwrap().expect("kept");
                let files: Vec<String> = files_by_message(&whole.messages)
                    .into_values()
                    .flatten()
                    .filter_map(|file| file.artifact_id)
                    .collect();
                assert_eq!(files, [kept[channel].clone()], "{channel}");
            }
            let sent = slack.0.lock().clone();
            assert_eq!(sent, [("C1".to_string(), MP4.to_vec(), Some("1.0".into()))]);
        })
        .await;
    }
}
