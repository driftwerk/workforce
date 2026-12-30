//! What the hub keeps of the media connectors' work (schema `media`): the
//! paid requests whose outcome isn't known, so that no instance sends one
//! again by accident ([`Ledger`]). Its jobs are in [`crate::media_jobs`].

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tracing::warn;
use uuid::Uuid;
use workforce_common::settings::WorkforceConfig;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};
use workforce_skills::adapters::media::ledger::{Begun, Ledger, REMEMBERED};

// Own directory, never a subdir of another embed root: refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_media");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

pub struct PgMediaStore {
    pub(crate) pool: PostgresPool,
}

impl PgMediaStore {
    pub const SCHEMA: &'static str = "media";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &["SET search_path TO media, public"],
        )
    }

    pub async fn with_pool(pool: PostgresPool) -> Result<Self> {
        MigrationRunner::run(
            &pool,
            &[MigrationSet::new(
                Self::SCHEMA,
                Box::new(Migrations) as Box<dyn MigrationRun>,
            )],
        )
        .await
        .context("running the media migrations")?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Ledger for PgMediaStore {
    async fn begin(&self, print: &str) -> Result<Begun> {
        let conn = self.pool.get().await?;
        let kept = REMEMBERED.as_secs() as f64;
        conn.execute(
            "DELETE FROM paid_requests WHERE sent_at < now() - make_interval(secs => $1)",
            &[&kept],
        )
        .await?;
        let mark = Uuid::new_v4();
        // One that is down is left as it is; the update that changes nothing
        // gives its row back.
        let row = conn
            .query_one(
                "INSERT INTO paid_requests AS p (print, mark) VALUES ($1, $2) \
                 ON CONFLICT (print) DO UPDATE SET mark = p.mark \
                 RETURNING mark, sent_at",
                &[&print, &mark],
            )
            .await?;
        let down: Uuid = row.get(0);
        let sent: DateTime<Utc> = row.get(1);
        Ok(match down == mark {
            true => Begun::Ours(mark),
            false => Begun::Before(sent),
        })
    }

    async fn settle(&self, print: &str, mark: Uuid) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "DELETE FROM paid_requests WHERE print = $1 AND mark = $2",
            &[&print, &mark],
        )
        .await?;
        Ok(())
    }
}

static INSTALLED: std::sync::OnceLock<Arc<PgMediaStore>> = std::sync::OnceLock::new();

/// The hub's store, once [`open`] opened it.
pub fn installed() -> Option<Arc<PgMediaStore>> {
    INSTALLED.get().cloned()
}

/// The hub's store when it has Postgres. When it can't be opened, one that
/// refuses: a request that couldn't be written down is not sent.
pub async fn open(config: &WorkforceConfig) -> Option<Arc<dyn Ledger>> {
    let pg = config.postgres.as_ref().filter(|p| p.enabled)?;
    let opened = match PgMediaStore::build_pool(pg) {
        Ok(pool) => PgMediaStore::with_pool(pool).await,
        Err(e) => Err(e.into()),
    };
    let store: Arc<dyn Ledger> = match opened {
        Ok(store) => {
            let store = Arc::new(store);
            let _ = INSTALLED.set(Arc::clone(&store));
            store
        }
        Err(e) => {
            warn!(
                error = %format!("{e:#}"),
                "media store unavailable; the media connectors make nothing until the hub restarts with it"
            );
            Arc::new(Closed)
        }
    };
    Some(store)
}

struct Closed;

#[async_trait]
impl Ledger for Closed {
    async fn begin(&self, _: &str) -> Result<Begun> {
        eyre::bail!("this hub's database for media requests isn't open")
    }

    async fn settle(&self, _: &str, _: Uuid) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_agent::artifacts::store::FsArtifactStore;
    use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_ARTIFACT_STORE, CURRENT_USER_ID};
    use workforce_agent::tools::{Tool, ToolResult};
    use workforce_agent::turn_journal::{ToolCall, TurnJournal};
    use workforce_common::session::{JsonlSessionStore, SessionStore};
    use workforce_postgres::test_support::with_test_pool;
    use workforce_skills::adapters::elevenlabs;
    use workforce_skills::adapters::media::account::Net;
    use workforce_skills::adapters::media::ledger::{OnDisk, LEDGER};
    use workforce_skills::adapters::media::tools::MediaSkill;

    use super::*;
    use crate::turn_journal::SessionJournal;
    use crate::vault::Vault;

    /// One run of the hub on what `dir` keeps, with `ledger`.
    struct Hub {
        sessions: Arc<dyn SessionStore>,
        ledger: Arc<dyn Ledger>,
        files: Arc<FsArtifactStore>,
        music: Arc<dyn Tool>,
    }

    impl Hub {
        fn starts(dir: &Path, provider: &MockServer, ledger: Arc<dyn Ledger>) -> Self {
            let vault = Vault::open(&dir.join("vault"), "test-key").unwrap();
            let account = "skills/elevenlabs/workspaces/studio";
            vault.set(&format!("{account}/api_key"), "fake").unwrap();
            vault
                .set(&format!("{account}/music_model"), "song_2")
                .unwrap();
            let net = Net::fake(&provider.uri()).unwrap();
            let skill = MediaSkill::with_store(&elevenlabs::CONNECTOR, Arc::new(vault), None, net);
            let mut tools = skill.tools().into_iter();
            Self {
                sessions: Arc::new(JsonlSessionStore::new(&dir.join("sessions")).unwrap()),
                ledger,
                files: FsArtifactStore::new(dir.join("files")).unwrap(),
                music: tools.find(|t| t.name() == "elevenlabs.music").unwrap(),
            }
        }

        async fn run<F: std::future::Future>(&self, work: F) -> F::Output {
            let work = CURRENT_ARTIFACT_STORE.scope(self.files.clone(), work);
            let work = CURRENT_USER_ID.scope("robin".into(), work);
            let work = CURRENT_AGENT_ID.scope("composer".into(), work);
            LEDGER.scope(Arc::clone(&self.ledger), work).await
        }
    }

    async fn paid(provider: &MockServer) -> usize {
        let all = provider.received_requests().await.unwrap();
        all.iter().filter(|r| r.method.as_str() == "POST").count()
    }

    fn failed(result: &ToolResult) -> &str {
        assert!(!result.success, "{:?}", result.output);
        result.error.as_deref().unwrap_or_default()
    }

    /// The hub goes down while the provider is still making the music. The
    /// turn taken up again is told so, and nothing is paid for twice.
    async fn a_restart_midway(before: Arc<dyn Ledger>, after: Arc<dyn Ledger>) {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/music"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&provider)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let input = json!({ "workspace": "studio", "prompt": "slow piano" });

        let hub = Hub::starts(dir.path(), &provider, before);
        let mut session = hub
            .sessions
            .get_or_create("c", "robin", "composer")
            .unwrap();
        session.add_user_message("write me some music", None);
        hub.sessions.save(&session).unwrap();
        let (journal, _) = SessionJournal::open(Arc::clone(&hub.sessions), &mut session, None);
        let asked = input.clone();
        let turn = tokio::spawn(async move {
            let journal: Arc<dyn TurnJournal> = journal;
            let call = ToolCall::new(Some(journal), asked.clone());
            hub.run(call.scope(hub.music.execute(asked))).await
        });
        let sent = async {
            while paid(&provider).await == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), sent)
            .await
            .expect("the request is sent");
        turn.abort();
        assert!(turn.await.is_err());

        let hub = Hub::starts(dir.path(), &provider, after);
        let mut session = hub.sessions.get(&session.id).unwrap().expect("kept");
        let (_, left) = SessionJournal::open(Arc::clone(&hub.sessions), &mut session, None);
        assert_eq!(left.len(), 1, "the resumed turn is shown the call");
        assert_eq!(left[0].tool, "elevenlabs.music");
        let collected = hub
            .music
            .collect(left[0].input.clone(), left[0].plan.clone(), None);
        let told = hub.run(collected).await.unwrap();
        assert!(failed(&told).contains("may have been made and charged for"));
        assert!(failed(&told).contains("'studio'"));

        refused_since(&hub, input).await;
        assert_eq!(paid(&provider).await, 1);
    }

    /// The hub goes down once a request has ended with `answer` and is let go
    /// of, before the turn's record has the call's result: what the call
    /// gave, and what the turn taken up again is told.
    async fn a_restart_just_after(answer: ResponseTemplate) -> (ToolResult, String) {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/music"))
            .respond_with(answer)
            .mount(&provider)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(OnDisk::at(dir.path().join("paid")));
        let hub = Hub::starts(dir.path(), &provider, ledger);
        let mut session = hub
            .sessions
            .get_or_create("c", "robin", "composer")
            .unwrap();
        session.add_user_message("write me some music", None);
        hub.sessions.save(&session).unwrap();
        let (journal, _) = SessionJournal::open(Arc::clone(&hub.sessions), &mut session, None);
        let input = json!({ "workspace": "studio", "prompt": "slow piano" });
        let journal: Arc<dyn TurnJournal> = journal;
        let call = ToolCall::new(Some(journal), input.clone());
        let ended = hub.run(call.scope(hub.music.execute(input))).await.unwrap();

        let mut session = hub.sessions.get(&session.id).unwrap().expect("kept");
        let (_, left) = SessionJournal::open(Arc::clone(&hub.sessions), &mut session, None);
        assert_eq!(left.len(), 1, "the resumed turn is shown the call");
        let collected = hub.music.collect(
            left[0].input.clone(),
            left[0].plan.clone(),
            left[0].checkpoint.clone(),
        );
        let told = hub.run(collected).await.unwrap();
        assert_eq!(paid(&provider).await, 1);
        (ended, failed(&told).to_string())
    }

    #[tokio::test]
    async fn a_file_made_just_before_a_restart_is_told_of_and_not_asked_for_again() {
        let music = ResponseTemplate::new(200).set_body_bytes(&b"ID3\x04sound"[..]);
        let (made, told) = a_restart_just_after(music).await;
        assert!(made.success, "{:?}", made.error);
        let id = made.output["files"][0]["artifact_id"].as_str().unwrap();
        assert!(told.contains(id), "{told}");
        assert!(told.contains("charged for again"), "{told}");
    }

    #[tokio::test]
    async fn a_refusal_just_before_a_restart_is_told_of_as_one_with_no_file() {
        let refusal = json!({ "detail": { "status": "bad_prompt", "message": "Name no artist" } });
        let answer = ResponseTemplate::new(422).set_body_json(refusal);
        let (refused, told) = a_restart_just_after(answer).await;
        assert!(failed(&refused).contains("Name no artist"));
        assert!(told.contains("with no file"), "{told}");
        assert!(told.contains("'studio'"), "{told}");
        assert!(told.contains("isn't known to have been charged"), "{told}");
        assert!(!told.contains("refused for a day"), "{told}");
    }

    /// `input`, sent just now with no known outcome, is refused, says when
    /// it was sent, and an argument the tool doesn't have changes nothing.
    async fn refused_since(hub: &Hub, input: serde_json::Value) {
        let mut insisting = input.clone();
        insisting["again"] = json!(true);
        for input in [input, insisting] {
            let again = hub.run(hub.music.execute(input)).await.unwrap();
            let said = failed(&again);
            assert!(said.contains("wasn't sent again"), "{said}");
            assert!(
                said.contains("sent at 20") && said.contains("UTC"),
                "{said}"
            );
            assert!(said.contains("asked for again after 20"), "{said}");
            assert!(said.contains("usage page"), "{said}");
        }
    }

    /// The provider answers with an error that leaves it open.
    async fn an_unknown_outcome(ledger: Arc<dyn Ledger>) {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/music"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&provider)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let input = json!({ "workspace": "studio", "prompt": "slow piano" });
        let hub = Hub::starts(dir.path(), &provider, ledger);
        let first = hub.run(hub.music.execute(input.clone())).await.unwrap();
        assert!(failed(&first).contains("may have been made and charged for"));
        refused_since(&hub, input).await;
        assert_eq!(paid(&provider).await, 1);
    }

    #[tokio::test]
    async fn an_unknown_outcome_is_never_sent_again_without_postgres() {
        let dir = tempfile::tempdir().unwrap();
        an_unknown_outcome(Arc::new(OnDisk::at(dir.path()))).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_outcome_is_never_sent_again_with_postgres() {
        with_test_pool(PgMediaStore::build_pool, |pool| async move {
            let store = PgMediaStore::with_pool(pool).await.unwrap();
            an_unknown_outcome(Arc::new(store)).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_midway_never_pays_twice_without_postgres() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = || Arc::new(OnDisk::at(dir.path().join("paid"))) as Arc<dyn Ledger>;
        a_restart_midway(ledger(), ledger()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_midway_never_pays_twice_with_postgres() {
        with_test_pool(PgMediaStore::build_pool, |pool| async move {
            let before = PgMediaStore::with_pool(pool.clone()).await.unwrap();
            let after = PgMediaStore::with_pool(pool).await.unwrap();
            a_restart_midway(Arc::new(before), Arc::new(after)).await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_paid_request_is_down_for_every_instance_until_its_outcome_is_known() {
        with_test_pool(PgMediaStore::build_pool, |pool| async move {
            let one = PgMediaStore::with_pool(pool.clone()).await.unwrap();
            let two = PgMediaStore::with_pool(pool).await.unwrap();
            let Begun::Ours(first) = one.begin("p").await.unwrap() else {
                panic!("nothing is down yet");
            };
            for store in [&one, &two] {
                let Begun::Before(sent) = store.begin("p").await.unwrap() else {
                    panic!("it is down");
                };
                assert!((Utc::now() - sent).num_seconds().abs() < 60, "{sent}");
            }
            two.settle("p", Uuid::new_v4()).await.unwrap();
            assert!(matches!(one.begin("p").await, Ok(Begun::Before(_))));
            two.settle("p", first).await.unwrap();
            assert!(matches!(one.begin("p").await, Ok(Begun::Ours(_))));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_a_day_old_is_let_go() {
        with_test_pool(PgMediaStore::build_pool, |pool| async move {
            let store = PgMediaStore::with_pool(pool).await.unwrap();
            store.begin("p").await.unwrap();
            let conn = store.pool.get().await.unwrap();
            conn.execute(
                "UPDATE paid_requests SET sent_at = now() - interval '25 hours'",
                &[],
            )
            .await
            .unwrap();
            drop(conn);
            assert!(matches!(store.begin("p").await, Ok(Begun::Ours(_))));
        })
        .await;
    }
}
