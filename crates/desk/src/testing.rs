//! Stand-ins for the hub's side of the desk routes.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};

use crate::api::Authorize;
use crate::boss_notice::{Addressed, BossNotices, Happened, Listening, Noticed};
use crate::realtime::{KeySource, Provider};
use crate::speech::{Audio, Speak, SpeakError, Speech};
use crate::store::DeskStore;

/// Lets in `Bearer hub-token` alone.
pub(crate) struct Bearer;

#[async_trait]
impl Authorize for Bearer {
    async fn authorize(
        &self,
        h: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        match h.get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer hub-token") => Ok(None),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    }

    fn is_hub_token(&self, h: &HeaderMap) -> bool {
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer hub-token")
    }
}

/// Hears, as the bosses' side does, what the person said into sessions.
#[derive(Clone, Default)]
pub(crate) struct Heard(Arc<Mutex<Vec<String>>>);

impl Heard {
    /// All it heard, once it has heard `last`.
    pub(crate) async fn up_to(&self, last: &str) -> Vec<String> {
        for _ in 0..500 {
            let heard = self.0.lock().unwrap().clone();
            if heard.iter().any(|said| said == last) {
                return heard;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never heard {last:?}");
    }
}

#[async_trait]
impl BossNotices for Heard {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        Some(Box::new(self.clone()))
    }
}

#[async_trait]
impl Listening for Heard {
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>> {
        if let Noticed::Session(change) = noticed {
            let said = change.happened.iter().filter_map(|h| match h {
                Happened::PersonSaid(said) => Some(said.clone()),
                _ => None,
            });
            self.0.lock().unwrap().extend(said);
        }
        None
    }
}

/// How long [`at_once`] gives its calls: less than a pool lets a borrower
/// wait, so calls that wait for one another's connections are caught.
const PROMPTLY: Duration = Duration::from_secs(10);

/// What each of `calls` comes to, when every one of them has a connection
/// of `store`'s pool, of `size` in all, before any can have a second. Each
/// is run until it waits for its first, all being held; they are then given
/// back at once, and the pool gives them out in the order asked for. So if
/// each call needs a second connection while it holds its first, none can
/// ever have it.
pub(crate) async fn at_once<T, F>(
    store: &DeskStore,
    size: usize,
    calls: impl IntoIterator<Item = F>,
) -> Vec<T>
where
    F: Future<Output = T>,
{
    let mut held = Vec::with_capacity(size);
    for _ in 0..size {
        held.push(store.pool().get().await.unwrap());
    }
    let mut calls: Vec<_> = calls.into_iter().map(Box::pin).collect();
    assert!(calls.len() >= size, "enough calls to hold every connection");
    for call in &mut calls {
        assert!(
            futures::poll!(call.as_mut()).is_pending(),
            "it waits for its first connection"
        );
    }
    drop(held);
    tokio::time::timeout(PROMPTLY, futures::future::join_all(calls))
        .await
        .expect("no call waits for a connection another holds")
}

/// Holds no voice keys.
pub(crate) struct NoKeys;

impl KeySource for NoKeys {
    fn api_key(&self, _: Provider) -> Option<String> {
        None
    }
    fn how_to_add(&self, provider: Provider) -> String {
        format!("add speech/{}/api_key", provider.name())
    }
}

/// Speaks nothing.
pub(crate) struct Mute;

#[async_trait]
impl Speech for Mute {
    async fn speak(&self, request: &Speak) -> Result<Audio, SpeakError> {
        Err(SpeakError::NoKey(request.provider))
    }
}

struct Fixed(Result<Option<String>, StatusCode>);

#[async_trait]
impl Authorize for Fixed {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        self.0.clone()
    }

    /// Everyone let in without a name stands for the hub's own token.
    fn is_hub_token(&self, _: &HeaderMap) -> bool {
        matches!(self.0, Ok(None))
    }
}

/// Lets in a signed-in administrator who isn't the person holding the hub:
/// what only the holder may do is refused.
struct NotHolder;

#[async_trait]
impl Authorize for NotHolder {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(Some("admin".into()))
    }

    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Err(StatusCode::FORBIDDEN)
    }
}

pub(crate) fn not_holder() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(NotHolder)
}

/// The hub's own token: an administrator, and no person.
struct HubTokenAlone;

#[async_trait]
impl Authorize for HubTokenAlone {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(None)
    }

    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Err(StatusCode::UNAUTHORIZED)
    }

    fn is_hub_token(&self, _: &HeaderMap) -> bool {
        true
    }
}

pub(crate) fn hub_token_alone() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(HubTokenAlone)
}

/// The Desk paired with the hub's holder: the holder, and no administrator.
struct PairedDesk;

#[async_trait]
impl Authorize for PairedDesk {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Err(StatusCode::FORBIDDEN)
    }

    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(Some("holder".into()))
    }

    async fn authorize_desk(&self, _: &HeaderMap) -> Result<String, StatusCode> {
        Ok("holder".into())
    }
}

/// Another device paired with the hub's holder, as a phone: theirs, and
/// neither their Desk nor an administrator.
struct PairedPhone;

#[async_trait]
impl Authorize for PairedPhone {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Err(StatusCode::FORBIDDEN)
    }

    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(Some("holder".into()))
    }
}

pub(crate) fn other_device() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(PairedPhone)
}

pub(crate) fn paired_desk() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(PairedDesk)
}

/// Lets everyone in.
pub(crate) fn allow_all() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(Fixed(Ok(None)))
}

/// Lets in as the person `name`, a signed-in administrator (not the hub's
/// own token).
pub(crate) fn identified(name: &str) -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(Fixed(Ok(Some(name.to_string()))))
}

/// A person's own Desk, or why the hub can't say it is.
struct AtDesk(Result<String, StatusCode>);

#[async_trait]
impl Authorize for AtDesk {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        self.0.clone().map(Some)
    }

    async fn authorize_desk(&self, _: &HeaderMap) -> Result<String, StatusCode> {
        self.0.clone()
    }
}

pub(crate) fn at_desk(name: &str) -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(AtDesk(Ok(name.to_string())))
}

/// Someone the hub couldn't look up.
pub(crate) fn not_looked_up() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(AtDesk(Err(StatusCode::SERVICE_UNAVAILABLE)))
}

/// A signed-in person who isn't an administrator: refused, as the hub
/// refuses them (403).
pub(crate) fn not_an_admin() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(Fixed(Err(StatusCode::FORBIDDEN)))
}

/// Lets no one in.
pub(crate) fn deny_all() -> std::sync::Arc<dyn Authorize> {
    std::sync::Arc::new(Fixed(Err(StatusCode::UNAUTHORIZED)))
}

pub(crate) use crate::phone_store::testing::paired as paired_phone;

/// Options for a desk whose CLIs never run.
pub(crate) fn options(dir: &std::path::Path) -> crate::service::Options {
    crate::service::Options {
        programs: crate::testing::programs("/bin/false".into(), "/bin/false".into()),
        env: Default::default(),
        run_dir: dir.join("run"),
        scrollback_bytes: 1024,
        approval_timeout: std::time::Duration::from_secs(30),
        restore: crate::service::RestorePolicy::Ask,
        adopt_every: None,
        read_usage_every: None,
        holder: None,
        hub_internal: Default::default(),
        account_keys: None,
        line_reach: crate::line::Reach::Group,
        memory: Default::default(),
        bosses: Default::default(),
        sight: Default::default(),
    }
}

/// A desk on `pool`, its migrations applied.
pub(crate) async fn desk_on(
    pool: workforce_postgres::PostgresPool,
    dir: &std::path::Path,
) -> crate::service::Desk {
    crate::store::DeskStore::migrate(&pool).await.unwrap();
    crate::service::Desk::start(
        crate::store::DeskStore::from_pool(pool),
        options(dir),
        Default::default(),
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
}

/// Programs for Claude Code and Codex, as a test's desk runs them.
pub(crate) fn programs(
    claude: std::path::PathBuf,
    codex: std::path::PathBuf,
) -> std::collections::BTreeMap<crate::model::Engine, std::path::PathBuf> {
    [
        (crate::model::Engine::Claude, claude),
        (crate::model::Engine::Codex, codex),
    ]
    .into()
}

/// Everything logged, as one string.
#[derive(Clone, Default)]
pub(crate) struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Captured {
    /// What this thread logs, at every level, while the guard lives: a
    /// desk on a current-thread runtime logs its tasks' here.
    pub(crate) fn on_this_thread() -> (Self, (tracing::subscriber::DefaultGuard, tracing::Dispatch))
    {
        let log = Self::default();
        let logging = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(log.clone())
                .finish(),
        );
        // Under `cargo test` other tests' threads share these callsites. A
        // second live subscriber keeps tracing from caching "off" for them
        // on a thread that listens to nothing; what is caught is still only
        // what this thread logs.
        let second = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::callsite::rebuild_interest_cache();
        (log, (logging, second))
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}
