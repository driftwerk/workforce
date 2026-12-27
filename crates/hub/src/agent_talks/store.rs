use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use deadpool_postgres::{GenericClient, Transaction};
use eyre::Context;
use tokio_postgres::types::Json;
use tokio_postgres::Row;
use tracing::warn;
use uuid::Uuid;
use workforce_common::settings::WorkforceConfig;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{
    backoff, clipped, message_of, refusal, scope_of, By, Choice, Counts, Grant, GrantView, Heard,
    Message, NewTalk, Passing, Scope, Settings, Speaker, Stop, Talk, TalkState, TalkView,
    ASKING_LASTS, MESSAGES_MAX, REFUSED_FOR, RESTORE_WITHIN,
};

// Own directory, never a subdir of another embed root: refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_talks");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

/// Why a talk's change was refused, or failed.
#[derive(Debug, thiserror::Error)]
pub enum TalkError {
    #[error("{0}")]
    Refused(&'static str),
    #[error("no such talk or grant")]
    NotFound,
    #[error("the talk is {} already", .0.as_str())]
    Settled(TalkState),
    #[error("the hub isn't linked to this one")]
    Unlinked,
    #[error("{}", .0.words())]
    NotOffered(super::NotOffered),
    #[error(transparent)]
    Pg(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Pool(#[from] PostgresError),
    #[error(transparent)]
    Internal(#[from] eyre::Report),
}

type Result<T, E = TalkError> = std::result::Result<T, E>;

const TALK: &str = "SELECT t.*, g.scope AS grant_scope, g.until AS grant_until \
     FROM talks t LEFT JOIN grants g ON g.id = t.grant_id";

const VIEW: &str = "SELECT t.*, g.scope AS grant_scope, g.until AS grant_until, \
     (SELECT count(*) FROM messages m WHERE m.talk = t.id) AS messages, \
     l.seq AS last_seq, l.speaker AS last_speaker, l.text AS last_text, \
     l.state AS last_state, l.at AS last_at \
     FROM talks t LEFT JOIN grants g ON g.id = t.grant_id \
     LEFT JOIN LATERAL (SELECT * FROM messages m WHERE m.talk = t.id \
         ORDER BY m.seq DESC LIMIT 1) l ON TRUE";

/// The most talks the person's list shows.
const LISTED: i64 = 100;

fn talk_of(row: &Row) -> Result<Talk> {
    Ok(Talk {
        id: row.try_get("id")?,
        person: row.try_get("person")?,
        agent: row.try_get("agent")?,
        hub: row.try_get("hub")?,
        origin: row.try_get("origin")?,
        peer: row.try_get("peer")?,
        purpose: row.try_get("purpose")?,
        shares: row.try_get::<_, Json<Vec<String>>>("shares")?.0,
        state: TalkState::parse(row.try_get("state")?)?,
        why: row.try_get("why")?,
        grant_id: row.try_get("grant_id")?,
        scope: row
            .try_get::<_, Option<&str>>("grant_scope")?
            .map(Scope::parse)
            .transpose()?,
        until: row.try_get("grant_until")?,
        ends_at: row.try_get("ends_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        boss: row.try_get("boss")?,
        remote_session: row.try_get("remote_session")?,
        remote_turn: row.try_get("remote_turn")?,
        failures: row.try_get("failures")?,
        lease_until: row.try_get("lease_until")?,
    })
}

fn message_row(row: &Row) -> Result<Message> {
    Ok(Message {
        seq: row.try_get("seq")?,
        speaker: Speaker::parse(row.try_get("speaker")?)?,
        text: row.try_get("text")?,
        passing: Passing::parse(row.try_get("state")?)?,
        at: row.try_get("at")?,
    })
}

fn view_of(row: &Row) -> Result<TalkView> {
    let last = match row.try_get::<_, Option<i32>>("last_seq")? {
        Some(seq) => Some(Message {
            seq,
            speaker: Speaker::parse(row.try_get("last_speaker")?)?,
            text: row.try_get("last_text")?,
            passing: Passing::parse(row.try_get("last_state")?)?,
            at: row.try_get("last_at")?,
        }),
        None => None,
    };
    Ok(TalkView {
        talk: talk_of(row)?,
        messages: row.try_get("messages")?,
        last,
    })
}

fn grant_of(row: &Row) -> Result<Grant> {
    Ok(Grant {
        id: row.try_get("id")?,
        person: row.try_get("person")?,
        agent: row.try_get("agent")?,
        hub: row.try_get("hub")?,
        origin: row.try_get("origin")?,
        peer: row.try_get("peer")?,
        scope: Scope::parse(row.try_get("scope")?)?,
        until: row.try_get("until")?,
        talk: row.try_get("talk")?,
        created_at: row.try_get("created_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

fn settings_of(row: &Row) -> Result<Settings> {
    Ok(Settings {
        stop_after_minutes: row.try_get("stop_after_minutes")?,
        tell_on_start: row.try_get("tell_on_start")?,
        show_in_chat: row.try_get("show_in_chat")?,
        own_hubs_free: row.try_get("own_hubs_free")?,
        own_hubs: row.try_get("own_hubs")?,
    })
}

/// Holds `person`'s talks still until the transaction ends, so two
/// replicas count their limits one after the other.
async fn lock(tx: &Transaction<'_>, person: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&format!("talks:{person}")],
    )
    .await?;
    Ok(())
}

async fn settings_in(client: &impl GenericClient, person: &str) -> Result<Settings> {
    client
        .query_opt("SELECT * FROM settings WHERE person = $1", &[&person])
        .await?
        .as_ref()
        .map_or(Ok(Settings::default()), settings_of)
}

async fn talk_in(client: &impl GenericClient, person: &str, id: Uuid) -> Result<Talk> {
    client
        .query_opt(
            &format!("{TALK} WHERE t.id = $1 AND t.person = $2"),
            &[&id, &person],
        )
        .await?
        .as_ref()
        .map_or(Err(TalkError::NotFound), talk_of)
}

/// `person`'s talk `id`, held for this transaction.
async fn held(tx: &Transaction<'_>, person: &str, id: Uuid) -> Result<Talk> {
    tx.query_opt(
        &format!("{TALK} WHERE t.id = $1 AND t.person = $2 FOR UPDATE OF t"),
        &[&id, &person],
    )
    .await?
    .as_ref()
    .map_or(Err(TalkError::NotFound), talk_of)
}

/// The talk `id` `by` may speak in, held for this transaction.
async fn held_by(tx: &Transaction<'_>, by: By<'_>, id: Uuid) -> Result<Talk> {
    let talk = held(tx, by.person(), id).await?;
    match by.may_speak_in(&talk) {
        true => Ok(talk),
        false => Err(TalkError::NotFound),
    }
}

/// `column` of open talk `talk`, held for this transaction while the step
/// that read it still holds its lease: none once the talk stopped or
/// another replica took it on.
async fn stepping(tx: &Transaction<'_>, talk: &Talk, column: &str) -> Result<Option<Row>> {
    Ok(tx
        .query_opt(
            &format!(
                "SELECT {column} FROM talks WHERE id = $1 AND state = 'open' \
                 AND lease_until IS NOT DISTINCT FROM $2 FOR UPDATE"
            ),
            &[&talk.id, &talk.lease_until],
        )
        .await?)
}

/// Lapses `person`'s requests unanswered for [`ASKING_LASTS`] by `now`,
/// and stops their open talks whose time ran out, idle ones included.
async fn lapse(client: &impl GenericClient, person: &str, now: DateTime<Utc>) -> Result<()> {
    let lapsed: Vec<Uuid> = client
        .query(
            "UPDATE talks SET \
                 state = CASE state WHEN 'asking' THEN 'lapsed' ELSE 'stopped' END, \
                 why = CASE state WHEN 'asking' THEN why ELSE $4::text END, \
                 next_at = NULL, updated_at = $2 \
             WHERE person = $1 AND ((state = 'asking' AND created_at <= $3) \
                 OR (state = 'open' AND ends_at <= $2)) RETURNING id",
            &[&person, &now, &(now - ASKING_LASTS), &Stop::Time.as_str()],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    drop_queued(client, &lapsed).await
}

async fn drop_queued(client: &impl GenericClient, talks: &[Uuid]) -> Result<()> {
    if !talks.is_empty() {
        client
            .execute(
                "UPDATE messages SET state = 'dropped' WHERE talk = ANY($1) AND state = 'queued'",
                &[&talks],
            )
            .await?;
    }
    Ok(())
}

async fn append(
    tx: &Transaction<'_>,
    talk: Uuid,
    speaker: Speaker,
    text: &str,
    passing: Passing,
    now: DateTime<Utc>,
) -> Result<Message> {
    let row = tx
        .query_one(
            "INSERT INTO messages (talk, seq, speaker, text, state, at) \
             SELECT $1::uuid, COALESCE(max(seq), 0) + 1, $2::text, $3::text, $4::text, \
                 $5::timestamptz FROM messages WHERE talk = $1 \
             RETURNING *",
            &[&talk, &speaker.as_str(), &text, &passing.as_str(), &now],
        )
        .await?;
    tx.execute(
        "UPDATE talks SET updated_at = $2 WHERE id = $1",
        &[&talk, &now],
    )
    .await?;
    message_row(&row)
}

async fn counts_in(tx: &Transaction<'_>, new: &NewTalk, now: DateTime<Utc>) -> Result<Counts> {
    let hour_ago = now - TimeDelta::hours(1);
    let refused_since = now - REFUSED_FOR;
    let row = tx
        .query_one(
            "SELECT \
                 count(*) FILTER (WHERE state IN ('open', 'asking')) AS live, \
                 count(*) FILTER (WHERE state = 'asking') AS asking, \
                 count(*) FILTER (WHERE created_at > $2) AS started, \
                 bool_or(state = 'declined' AND agent = $3 AND hub = $4 AND peer = $5 \
                     AND updated_at > $6) AS refused \
             FROM talks WHERE person = $1 \
                 AND (state IN ('open', 'asking') OR updated_at > LEAST($2, $6))",
            &[
                &new.person,
                &hour_ago,
                &new.agent,
                &new.hub,
                &new.peer,
                &refused_since,
            ],
        )
        .await?;
    Ok(Counts {
        live: row.try_get("live")?,
        asking: row.try_get("asking")?,
        started_last_hour: row.try_get("started")?,
        refused_lately: row.try_get::<_, Option<bool>>("refused")?.unwrap_or(false),
    })
}

/// The grant that lets `person`'s `agent` talk with `peer` at `origin` now,
/// for a new talk.
async fn covering(
    tx: &Transaction<'_>,
    new: &NewTalk,
    origin: &str,
    now: DateTime<Utc>,
) -> Result<Option<Grant>> {
    Ok(tx
        .query(
            "SELECT * FROM grants WHERE person = $1 AND agent = $2 AND origin = $3 \
             AND peer = $4 AND revoked_at IS NULL AND scope <> 'once'",
            &[&new.person, &new.agent, &origin, &new.peer],
        )
        .await?
        .iter()
        .map(grant_of)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .find(|g| g.covers(None, now)))
}

/// How a new talk its person's limits allow starts: `opens` at once, or
/// asking them.
struct Startable {
    settings: Settings,
    grant: Option<Grant>,
    opens: bool,
}

/// How `new` starts at `now`, its person's talks held for this transaction;
/// refused past their limits.
async fn startable(
    tx: &Transaction<'_>,
    new: &NewTalk,
    origin: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Startable> {
    lock(tx, &new.person).await?;
    lapse(tx, &new.person, now).await?;
    let settings = settings_in(tx, &new.person).await?;
    let grant = match origin {
        Some(origin) => covering(tx, new, origin, now).await?,
        None => None,
    };
    let opens = origin.is_some() && (grant.is_some() || settings.frees(&new.hub));
    match refusal(counts_in(tx, new, now).await?, !opens) {
        Some(why) => Err(TalkError::Refused(why)),
        None => Ok(Startable {
            settings,
            grant,
            opens,
        }),
    }
}

/// Whether `talk` may run at `now`: its grant lets it, or it needs none
/// (an own hub the person frees).
async fn allowed(
    tx: &Transaction<'_>,
    talk: &Talk,
    settings: &Settings,
    now: DateTime<Utc>,
) -> Result<bool> {
    let grant = match talk.grant_id {
        Some(id) => tx
            .query_opt("SELECT * FROM grants WHERE id = $1", &[&id])
            .await?
            .as_ref()
            .map(grant_of)
            .transpose()?,
        None => None,
    };
    Ok(match grant {
        Some(g) => g.covers(Some(talk.id), now),
        None => talk.grant_id.is_none() && settings.frees(&talk.hub),
    })
}

/// Makes the grant `scope` for `talk`'s pair at `origin`: a pair's OK
/// replaces the one it had, and the talks that ran on that one run on it.
async fn grant(
    tx: &Transaction<'_>,
    talk: &Talk,
    origin: &str,
    (scope, until): (Scope, Option<DateTime<Utc>>),
    now: DateTime<Utc>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let replaced: Vec<Uuid> = match scope {
        Scope::Once => Vec::new(),
        Scope::Always | Scope::Until => tx
            .query(
                "UPDATE grants SET revoked_at = $5 WHERE person = $1 AND agent = $2 \
                 AND origin = $3 AND peer = $4 AND revoked_at IS NULL AND scope <> 'once' \
                 RETURNING id",
                &[&talk.person, &talk.agent, &origin, &talk.peer, &now],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?,
    };
    tx.execute(
        "INSERT INTO grants (id, person, agent, hub, origin, peer, scope, until, talk, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        &[
            &id,
            &talk.person,
            &talk.agent,
            &talk.hub,
            &origin,
            &talk.peer,
            &scope.as_str(),
            &until,
            &(scope == Scope::Once).then_some(talk.id),
            &now,
        ],
    )
    .await?;
    if !replaced.is_empty() {
        tx.execute(
            "UPDATE talks SET grant_id = $1 WHERE grant_id = ANY($2)",
            &[&id, &replaced],
        )
        .await?;
    }
    Ok(id)
}

pub struct PgTalks {
    pool: PostgresPool,
}

impl PgTalks {
    pub const SCHEMA: &'static str = "talks";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &["SET search_path TO talks, public"],
        )
    }

    pub async fn new(config: &PostgresConfig) -> eyre::Result<Self> {
        let pool = Self::build_pool(config).context("building the talks pool")?;
        Self::with_pool(pool).await
    }

    pub async fn with_pool(pool: PostgresPool) -> eyre::Result<Self> {
        MigrationRunner::run(
            &pool,
            &[MigrationSet::new(
                Self::SCHEMA,
                Box::new(Migrations) as Box<dyn MigrationRun>,
            )],
        )
        .await
        .context("running the talks migrations")?;
        Ok(Self { pool })
    }

    /// Whether [`Self::start`] would refuse `new` at `now` for its person's
    /// limits, without starting it.
    pub async fn may_start(
        &self,
        new: &NewTalk,
        origin: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        startable(&tx, new, origin, now).await?;
        Ok(tx.commit().await?)
    }

    /// Starts `new` at `now`, with its hub's `origin` when it is linked: open
    /// when a grant lets its pair talk (or the person frees their own hub),
    /// else asking the person. Its message waits to be sent either way.
    pub async fn start(
        &self,
        new: NewTalk,
        origin: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Talk> {
        let new = new.checked().map_err(TalkError::Refused)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Startable {
            settings,
            grant,
            opens,
        } = startable(&tx, &new, origin, now).await?;
        let id = Uuid::new_v4();
        let state = match opens {
            true => TalkState::Open,
            false => TalkState::Asking,
        };
        tx.execute(
            "INSERT INTO talks (id, person, agent, hub, origin, peer, purpose, shares, state, \
                 grant_id, ends_at, created_at, updated_at, boss, next_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12, $13, $14)",
            &[
                &id,
                &new.person,
                &new.agent,
                &new.hub,
                &origin.filter(|_| opens),
                &new.peer,
                &new.purpose,
                &Json(&new.shares),
                &state.as_str(),
                &grant.as_ref().map(|g| g.id),
                &settings
                    .ends_at(now, grant.as_ref().and_then(|g| g.until))
                    .filter(|_| opens),
                &now,
                &new.boss,
                &opens.then_some(now),
            ],
        )
        .await?;
        append(&tx, id, Speaker::Agent, &new.message, Passing::Queued, now).await?;
        let talk = talk_in(&tx, &new.person, id).await?;
        tx.commit().await?;
        Ok(talk)
    }

    /// The person's answer to their request `id`, at `now`, its hub's
    /// `origin` when it is linked: allowing needs it.
    pub async fn decide(
        &self,
        person: &str,
        id: Uuid,
        choice: Choice,
        until: Option<DateTime<Utc>>,
        origin: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Talk> {
        let scope = scope_of(choice, until, now).map_err(TalkError::Refused)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        lock(&tx, person).await?;
        lapse(&tx, person, now).await?;
        let talk = held(&tx, person, id).await?;
        if talk.state != TalkState::Asking {
            tx.commit().await?;
            return Err(TalkError::Settled(talk.state));
        }
        match scope {
            None => {
                tx.execute(
                    "UPDATE talks SET state = 'declined', updated_at = $2 WHERE id = $1",
                    &[&id, &now],
                )
                .await?;
                drop_queued(&tx, &[id]).await?;
            }
            Some(scope) => {
                let origin = origin.ok_or(TalkError::Unlinked)?;
                let settings = settings_in(&tx, person).await?;
                let grant_id = grant(&tx, &talk, origin, scope, now).await?;
                tx.execute(
                    "UPDATE talks SET state = 'open', origin = $2, grant_id = $3, ends_at = $4, \
                         updated_at = $5, next_at = $5 WHERE id = $1",
                    &[
                        &id,
                        &origin,
                        &grant_id,
                        &settings.ends_at(now, scope.1),
                        &now,
                    ],
                )
                .await?;
            }
        }
        let talk = talk_in(&tx, person, id).await?;
        tx.commit().await?;
        Ok(talk)
    }

    /// `by` says `text` in their open talk `id`: queued to be sent, as
    /// theirs.
    pub async fn say(
        &self,
        by: By<'_>,
        id: Uuid,
        text: &str,
        now: DateTime<Utc>,
    ) -> Result<Message> {
        let text = message_of(text).map_err(TalkError::Refused)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        lapse(&tx, by.person(), now).await?;
        let talk = held_by(&tx, by, id).await?;
        if talk.state != TalkState::Open {
            tx.commit().await?;
            return Err(TalkError::Settled(talk.state));
        }
        let said: i64 = tx
            .query_one("SELECT count(*) FROM messages WHERE talk = $1", &[&id])
            .await?
            .try_get(0)?;
        if said >= MESSAGES_MAX {
            return Err(TalkError::Refused(
                "This talk has reached 60 messages: end it, and start another if needed.",
            ));
        }
        let message = append(&tx, id, by.speaker(), &text, Passing::Queued, now).await?;
        tx.execute(
            "UPDATE talks SET next_at = LEAST(COALESCE(next_at, $2), $2) WHERE id = $1",
            &[&id, &now],
        )
        .await?;
        tx.commit().await?;
        Ok(message)
    }

    /// The agent of `by` ends its open talk `id` at `now`: what waited to be
    /// sent is dropped.
    pub async fn end(&self, by: By<'_>, id: Uuid, now: DateTime<Utc>) -> Result<Talk> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let talk = held_by(&tx, by, id).await?;
        if talk.state != TalkState::Open {
            return Err(TalkError::Settled(talk.state));
        }
        tx.execute(
            "UPDATE talks SET state = 'ended', next_at = NULL, updated_at = $2 WHERE id = $1",
            &[&id, &now],
        )
        .await?;
        drop_queued(&tx, &[id]).await?;
        let talk = talk_in(&tx, by.person(), id).await?;
        tx.commit().await?;
        Ok(talk)
    }

    /// Stops `person`'s open talk `id` at `now`, as `why` says: what waited
    /// to be sent is dropped, and nothing more is sent or kept.
    pub async fn stop(
        &self,
        person: &str,
        id: Uuid,
        why: Stop,
        now: DateTime<Utc>,
    ) -> Result<Talk> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let talk = held(&tx, person, id).await?;
        if talk.state != TalkState::Open {
            return Err(TalkError::Settled(talk.state));
        }
        tx.execute(
            "UPDATE talks SET state = 'stopped', why = $2, updated_at = $3 WHERE id = $1",
            &[&id, &why.as_str(), &now],
        )
        .await?;
        drop_queued(&tx, &[id]).await?;
        let talk = talk_in(&tx, person, id).await?;
        tx.commit().await?;
        Ok(talk)
    }

    /// Lets `person`'s talk `id`, stopped by them or by time, carry on at
    /// `now`, while its pair may still talk.
    pub async fn resume(&self, person: &str, id: Uuid, now: DateTime<Utc>) -> Result<Talk> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let talk = held(&tx, person, id).await?;
        let resumable = talk.state == TalkState::Stopped
            && matches!(
                talk.why.as_deref().map(Stop::parse),
                Some(Ok(Stop::Person | Stop::Time))
            );
        if !resumable {
            return Err(TalkError::Settled(talk.state));
        }
        let settings = settings_in(&tx, person).await?;
        if !allowed(&tx, &talk, &settings, now).await? {
            return Err(TalkError::Refused(
                "Its OK has ended: the agent has to ask again.",
            ));
        }
        tx.execute(
            "UPDATE talks SET state = 'open', why = NULL, ends_at = $2, updated_at = $3, \
                 next_at = $3, remote_turn = NULL, failures = 0, lease_until = NULL \
             WHERE id = $1",
            &[&id, &settings.ends_at(now, talk.until), &now],
        )
        .await?;
        let talk = talk_in(&tx, person, id).await?;
        tx.commit().await?;
        Ok(talk)
    }

    /// Revokes `person`'s grant `id` at `now`, stopping its pair's open
    /// talks; how many it stopped.
    pub async fn revoke(&self, person: &str, id: Uuid, now: DateTime<Utc>) -> Result<u64> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let revoked = tx
            .execute(
                "UPDATE grants SET revoked_at = $3 WHERE id = $1 AND person = $2 \
                 AND revoked_at IS NULL",
                &[&id, &person, &now],
            )
            .await?;
        if revoked == 0 {
            return Err(TalkError::NotFound);
        }
        let stopped: Vec<Uuid> = tx
            .query(
                "UPDATE talks SET state = 'stopped', why = $2, updated_at = $3 \
                 WHERE grant_id = $1 AND state = 'open' RETURNING id",
                &[&id, &Stop::Revoked.as_str(), &now],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        drop_queued(&tx, &stopped).await?;
        tx.commit().await?;
        Ok(stopped.len() as u64)
    }

    /// Takes back `person`'s revoke of grant `id`, made within
    /// [`RESTORE_WITHIN`] of `now`: the pair allowed again as it was, unless
    /// its date has passed or it has been allowed anew since. The talks the
    /// revoke stopped stay stopped, so a once grant isn't taken back.
    pub async fn restore(&self, person: &str, id: Uuid, now: DateTime<Utc>) -> Result<Grant> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        lock(&tx, person).await?;
        let grant = tx
            .query_opt(
                "SELECT * FROM grants WHERE id = $1 AND person = $2 \
                 AND revoked_at >= $3",
                &[&id, &person, &(now - RESTORE_WITHIN)],
            )
            .await?
            .as_ref()
            .map(grant_of)
            .transpose()?
            .ok_or(TalkError::NotFound)?;
        if grant.scope == Scope::Once {
            return Err(TalkError::Refused(
                "An OK for one talk can't be taken back: its talk has stopped.",
            ));
        }
        if grant.until.is_some_and(|until| until <= now) {
            return Err(TalkError::Refused("That OK's date has passed."));
        }
        let allowed_since = tx
            .query_opt(
                "SELECT 1 FROM grants WHERE person = $1 AND agent = $2 AND origin = $3 \
                 AND peer = $4 AND scope <> 'once' AND created_at >= $5 AND id <> $6",
                &[
                    &person,
                    &grant.agent,
                    &grant.origin,
                    &grant.peer,
                    &grant.revoked_at,
                    &id,
                ],
            )
            .await?
            .is_some();
        if allowed_since {
            return Err(TalkError::Refused("The pair has been allowed anew since."));
        }
        let restored = tx
            .query_one(
                "UPDATE grants SET revoked_at = NULL WHERE id = $1 RETURNING *",
                &[&id],
            )
            .await
            .map_err(TalkError::from)
            .and_then(|row| grant_of(&row))?;
        tx.commit().await?;
        Ok(restored)
    }

    /// `person`'s grants not revoked, newest first, as of `now`.
    pub async fn grants(&self, person: &str, now: DateTime<Utc>) -> Result<Vec<GrantView>> {
        self.pool
            .get()
            .await?
            .query(
                "SELECT g.*, \
                     (SELECT max(m.at) FROM talks t JOIN messages m ON m.talk = t.id \
                         WHERE t.grant_id = g.id) AS last_talked_at, \
                     ARRAY(SELECT t.purpose FROM talks t WHERE t.grant_id = g.id \
                         ORDER BY t.created_at DESC LIMIT 3) AS topics \
                 FROM grants g WHERE g.person = $1 AND g.revoked_at IS NULL \
                 ORDER BY g.created_at DESC",
                &[&person],
            )
            .await?
            .iter()
            .map(|row| -> Result<GrantView> {
                let grant = grant_of(row)?;
                Ok(GrantView {
                    active: grant.covers(None, now),
                    last_talked_at: row.try_get("last_talked_at")?,
                    topics: row.try_get("topics")?,
                    grant,
                })
            })
            .collect()
    }

    /// `person`'s talks, newest first: those open or asking alone when
    /// `live`.
    pub async fn talks(
        &self,
        person: &str,
        live: bool,
        now: DateTime<Utc>,
    ) -> Result<Vec<TalkView>> {
        let client = self.pool.get().await?;
        lapse(&client, person, now).await?;
        client
            .query(
                &format!(
                    "{VIEW} WHERE t.person = $1 AND (NOT $2 OR t.state IN ('open', 'asking')) \
                     ORDER BY t.created_at DESC LIMIT $3"
                ),
                &[&person, &live, &LISTED],
            )
            .await?
            .iter()
            .map(view_of)
            .collect()
    }

    /// `person`'s talk `id` and its messages after `after`.
    pub async fn talk(
        &self,
        person: &str,
        id: Uuid,
        after: i32,
        now: DateTime<Utc>,
    ) -> Result<(Talk, Vec<Message>)> {
        let client = self.pool.get().await?;
        lapse(&client, person, now).await?;
        let talk = talk_in(&client, person, id).await?;
        let messages = client
            .query(
                "SELECT * FROM messages WHERE talk = $1 AND seq > $2 ORDER BY seq",
                &[&id, &after],
            )
            .await?
            .iter()
            .map(message_row)
            .collect::<Result<_>>()?;
        Ok((talk, messages))
    }

    /// What `person` keeps here, by name: their pairs' OKs, and how many
    /// talks.
    pub async fn held(&self, person: &str) -> Result<Vec<String>> {
        let client = self.pool.get().await?;
        let grants = client
            .query(
                "SELECT * FROM grants WHERE person = $1 AND revoked_at IS NULL",
                &[&person],
            )
            .await?
            .iter()
            .map(|row| {
                grant_of(row).map(|g| format!("lets {} talk with {} on {}", g.agent, g.peer, g.hub))
            })
            .collect::<Result<Vec<_>>>()?;
        let talks: i64 = client
            .query_one("SELECT count(*) FROM talks WHERE person = $1", &[&person])
            .await?
            .try_get(0)?;
        Ok(grants
            .into_iter()
            .chain((talks > 0).then(|| format!("{talks} talks between agents")))
            .collect())
    }

    /// For everyone with OKs or talks here, how many.
    pub async fn holders(&self) -> Result<std::collections::BTreeMap<String, usize>> {
        self.pool
            .get()
            .await?
            .query(
                "SELECT person, count(*) FROM (SELECT person FROM grants WHERE revoked_at IS NULL \
                     UNION ALL SELECT person FROM talks) held GROUP BY person",
                &[],
            )
            .await?
            .iter()
            .map(|row| -> Result<(String, usize)> {
                let held: i64 = row.try_get(1)?;
                Ok((row.try_get(0)?, usize::try_from(held).unwrap_or_default()))
            })
            .collect()
    }

    /// Removes everything of `person`'s: their talks, OKs and settings.
    pub async fn forget(&self, person: &str) -> Result<u64> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let mut gone = 0;
        for table in ["talks", "grants", "settings"] {
            gone += tx
                .execute(
                    &format!("DELETE FROM {table} WHERE person = $1"),
                    &[&person],
                )
                .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    /// Ends everything of the agent `agent`'s, now gone: its OKs go, its
    /// open talks stop and its requests lapse, at `now`.
    pub async fn forget_agent(&self, agent: &str, now: DateTime<Utc>) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        tx.execute("DELETE FROM grants WHERE agent = $1", &[&agent])
            .await?;
        let ended: Vec<Uuid> = tx
            .query(
                "UPDATE talks SET state = CASE state WHEN 'open' THEN 'stopped' ELSE 'lapsed' END, \
                     why = CASE state WHEN 'open' THEN $2::text END, updated_at = $3 \
                 WHERE agent = $1 AND state IN ('open', 'asking') RETURNING id",
                &[&agent, &Stop::Revoked.as_str(), &now],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        drop_queued(&tx, &ended).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Claims up to `limit` open talks due by `now` for this replica until
    /// `lease`: no other replica takes them before. The claim is marked as one
    /// held to the other hub's limits (`held_lease`): the database skips any
    /// other, a replica's from before the limits.
    pub async fn due(
        &self,
        now: DateTime<Utc>,
        lease: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<Talk>> {
        let client = self.pool.get().await?;
        let ids: Vec<Uuid> = client
            .query(
                "UPDATE talks SET lease_until = $2, held_lease = $2 WHERE id IN (SELECT id FROM talks \
                     WHERE state = 'open' AND next_at <= $1 \
                     AND (lease_until IS NULL OR lease_until <= $1) \
                     ORDER BY next_at LIMIT $3 FOR UPDATE SKIP LOCKED) RETURNING id",
                &[&now, &lease, &limit],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        client
            .query(&format!("{TALK} WHERE t.id = ANY($1)"), &[&ids])
            .await?
            .iter()
            .map(talk_of)
            .collect()
    }

    /// The first message of talk `id` waiting to be sent.
    pub async fn queued(&self, id: Uuid) -> Result<Option<Message>> {
        self.pool
            .get()
            .await?
            .query_opt(
                "SELECT * FROM messages WHERE talk = $1 AND state = 'queued' \
                 ORDER BY seq LIMIT 1",
                &[&id],
            )
            .await?
            .as_ref()
            .map(message_row)
            .transpose()
    }

    /// The last reply kept in talk `id`.
    pub async fn kept_reply(&self, id: Uuid) -> Result<Option<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT text FROM messages WHERE talk = $1 AND speaker = 'peer' \
                 ORDER BY seq DESC LIMIT 1",
                &[&id],
            )
            .await?
            .map(|row| row.try_get(0))
            .transpose()?)
    }

    /// What a step of open talk `talk` heard at `now`, its message `sent`
    /// (if it sent one) in the remote session `session`: a turn still
    /// running is looked at again at `again`. The message it kept, if any;
    /// nothing when the talk stopped or its lease passed meanwhile.
    pub async fn heard(
        &self,
        talk: &Talk,
        sent: Option<i32>,
        session: &str,
        heard: Heard<'_>,
        again: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<Message>> {
        let id = talk.id;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(row) = stepping(&tx, talk, "waiting_said").await? else {
            return Ok(None);
        };
        let waiting_said: bool = row.try_get(0)?;
        if let Some(seq) = sent {
            tx.execute(
                "UPDATE messages SET state = 'sent' WHERE talk = $1 AND seq = $2 \
                 AND state = 'queued'",
                &[&id, &seq],
            )
            .await?;
        }
        let (turn, next_at, waiting, kept) = match heard {
            Heard::Reply(text) => (None, now, false, Some((Speaker::Peer, clipped(text)))),
            Heard::Lost(line) => (None, now, false, Some((Speaker::Hub, line.to_string()))),
            Heard::Running(turn) => (Some(turn), again, false, None),
            Heard::Waiting { turn, line } => (
                Some(turn),
                again,
                true,
                (!waiting_said).then(|| (Speaker::Hub, line.to_string())),
            ),
        };
        tx.execute(
            "UPDATE talks SET remote_session = $2, remote_turn = $3, next_at = $4, \
                 waiting_said = $5, failures = 0, lease_until = NULL WHERE id = $1",
            &[&id, &session, &turn, &next_at, &waiting],
        )
        .await?;
        let kept = match kept {
            Some((speaker, text)) => {
                Some(append(&tx, id, speaker, &text, Passing::Kept, now).await?)
            }
            None => None,
        };
        tx.commit().await?;
        Ok(kept)
    }

    /// A step of open talk `talk` failed at `now` for `why`: tried again
    /// after a [`backoff`], or failed for good once `most` have in a row, with
    /// the line kept that says so.
    pub async fn failed(
        &self,
        talk: &Talk,
        why: &str,
        most: i32,
        now: DateTime<Utc>,
    ) -> Result<Option<Message>> {
        let id = talk.id;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(row) = stepping(&tx, talk, "failures").await? else {
            return Ok(None);
        };
        let failures = row.try_get::<_, i32>(0)? + 1;
        let line = match failures >= most {
            true => {
                tx.execute(
                    "UPDATE talks SET state = 'failed', why = $2, failures = $3, next_at = NULL, \
                         lease_until = NULL, updated_at = $4 WHERE id = $1",
                    &[&id, &why, &failures, &now],
                )
                .await?;
                drop_queued(&tx, &[id]).await?;
                let line = format!("The talk failed: {why}.");
                Some(append(&tx, id, Speaker::Hub, &line, Passing::Kept, now).await?)
            }
            false => {
                tx.execute(
                    "UPDATE talks SET failures = $2, next_at = $3, lease_until = NULL \
                     WHERE id = $1",
                    &[&id, &failures, &(now + backoff(failures))],
                )
                .await?;
                None
            }
        };
        tx.commit().await?;
        Ok(line)
    }

    /// Open talk `talk` waits on nothing: it isn't looked at again till
    /// something is queued in it, or its time runs out. Its lease ends
    /// either way, so what was queued meanwhile is sent at once.
    pub async fn idle(&self, talk: &Talk) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        if stepping(&tx, talk, "id").await?.is_none() {
            return Ok(());
        }
        tx.execute(
            "UPDATE talks SET lease_until = NULL, next_at = CASE \
                 WHEN remote_turn IS NULL AND NOT EXISTS \
                     (SELECT 1 FROM messages WHERE talk = $1 AND state = 'queued') \
                 THEN ends_at ELSE next_at END \
             WHERE id = $1",
            &[&talk.id],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Stops open talk `talk` when its time ran out by `now`, with the
    /// line kept that says so.
    pub async fn timed_out(&self, talk: &Talk, now: DateTime<Utc>) -> Result<Option<Message>> {
        let id = talk.id;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let stopped = tx
            .execute(
                "UPDATE talks SET state = 'stopped', why = $2, next_at = NULL, \
                     lease_until = NULL, updated_at = $3 \
                 WHERE id = $1 AND state = 'open' AND ends_at <= $3 \
                     AND lease_until IS NOT DISTINCT FROM $4",
                &[&id, &Stop::Time.as_str(), &now, &talk.lease_until],
            )
            .await?;
        let line = match stopped {
            0 => None,
            _ => {
                drop_queued(&tx, &[id]).await?;
                let line = "The talk stopped: its time ran out.";
                Some(append(&tx, id, Speaker::Hub, line, Passing::Kept, now).await?)
            }
        };
        tx.commit().await?;
        Ok(line)
    }

    pub async fn settings(&self, person: &str) -> Result<Settings> {
        settings_in(&self.pool.get().await?, person).await
    }

    /// Keeps `settings` as `person`'s, checked.
    pub async fn put_settings(&self, person: &str, settings: Settings) -> Result<Settings> {
        let s = settings.checked().map_err(TalkError::Refused)?;
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO settings (person, stop_after_minutes, tell_on_start, show_in_chat, \
                     own_hubs_free, own_hubs) VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (person) DO UPDATE SET stop_after_minutes = $2, \
                     tell_on_start = $3, show_in_chat = $4, own_hubs_free = $5, own_hubs = $6",
                &[
                    &person,
                    &s.stop_after_minutes,
                    &s.tell_on_start,
                    &s.show_in_chat,
                    &s.own_hubs_free,
                    &s.own_hubs,
                ],
            )
            .await?;
        Ok(s)
    }
}

static INSTALLED: OnceLock<Arc<PgTalks>> = OnceLock::new();

/// The hub's talks, once [`install`] opened them.
pub fn installed() -> Option<Arc<PgTalks>> {
    INSTALLED.get().cloned()
}

/// Opens the talks once when the hub has Postgres.
pub async fn install(config: &WorkforceConfig) {
    static OPENED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    OPENED
        .get_or_init(|| async {
            let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) else {
                return;
            };
            match PgTalks::new(pg).await {
                Ok(store) => {
                    let _ = INSTALLED.set(Arc::new(store));
                }
                Err(e) => warn!(
                    error = %format!("{e:#}"),
                    "talks between agents unavailable; agents can't talk to other hubs' agents"
                ),
            }
        })
        .await;
}
