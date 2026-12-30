//! A machine's sessions' exchanges carried to the person's own computer
//! ([`crate::memory::carried`]): on a machine, what is still to be carried
//! and what was; on the person's own computer, what it keeps of them.

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use uuid::Uuid;

use crate::engine::Engine;
use crate::memory::carried::{Kept, ToCarry, KEPT_BYTES, MOST_KEPT};
use crate::memory::record::{Asker, Exchange};
use crate::store::DeskStore;

/// A machine's session's exchanges, as the person's own computer keeps
/// them.
pub struct CarriedWrite<'a> {
    pub session: Uuid,
    pub engine: Engine,
    /// What it is called, as Desk lists it, with its machine.
    pub name: &'a str,
    pub cli_session_id: Option<&'a str>,
    pub source: Option<&'a str>,
    /// Its group here (none: ungrouped), and its project here.
    pub group: Option<&'a str>,
    pub project: &'a str,
    /// Its folder on its machine.
    pub folder: &'a str,
    /// Each ended, redacted here.
    pub exchanges: &'a [Exchange],
}

impl DeskStore {
    /// On a machine: the ended exchanges of one session not yet carried,
    /// oldest first, within [`MOST_KEPT`] and [`KEPT_BYTES`]; none when no
    /// session but those in `skip` has any. An exchange too large to carry
    /// alone is noted as carried, and never carried.
    pub async fn to_carry(&self, skip: &[Uuid]) -> Result<Option<ToCarry>> {
        loop {
            let client = self.pool().get().await?;
            let Some(row) = client
                .query_opt(
                    "SELECT session FROM memory_exchanges \
                     WHERE carried_at IS NULL AND ended IS NOT NULL \
                       AND NOT (session = ANY($1)) \
                     ORDER BY session, seq LIMIT 1",
                    &[&skip],
                )
                .await?
            else {
                return Ok(None);
            };
            let session: Uuid = row.try_get(0)?;
            let most = i64::try_from(MOST_KEPT).unwrap_or(i64::MAX);
            let rows = client
                .query(
                    "SELECT e.engine, e.project, e.folder, e.key, e.at, e.ended, e.asker, \
                       e.ask, e.answer, e.steps, e.files, e.commands, e.errors, e.compaction, \
                       e.redacted, e.flagged, m.cli_session_id, m.sources[1] \
                     FROM memory_exchanges e \
                     LEFT JOIN memory_sessions m ON m.session = e.session \
                     WHERE e.session = $1 AND e.carried_at IS NULL AND e.ended IS NOT NULL \
                     ORDER BY e.seq LIMIT $2",
                    &[&session, &most],
                )
                .await
                .context("reading exchanges to carry")?;
            // Not held while one too large is noted as carried on another.
            drop(client);
            let Some(first) = rows.first() else {
                continue;
            };
            let engine = Engine::parse(first.try_get(0)?)?;
            let mut kept = Kept {
                engine,
                cli_session_id: first.try_get(16)?,
                source: first.try_get(17)?,
                folder: first.try_get(2)?,
                exchanges: Vec::new(),
            };
            let project: String = first.try_get(1)?;
            let mut bytes = 0;
            for r in &rows {
                if Engine::parse(r.try_get(0)?)? != engine {
                    break;
                }
                let x = Exchange {
                    key: r.try_get(3)?,
                    at: r.try_get(4)?,
                    ended: r.try_get(5)?,
                    asker: Asker::parse(r.try_get(6)?)?,
                    ask: r.try_get(7)?,
                    answer: r.try_get(8)?,
                    steps: serde_json::from_value(r.try_get(9)?).unwrap_or_default(),
                    files: r.try_get::<_, Vec<String>>(10)?.into_iter().collect(),
                    commands: r.try_get(11)?,
                    errors: r.try_get(12)?,
                    compaction: r.try_get(13)?,
                    redacted: u32::try_from(r.try_get::<_, i32>(14)?).unwrap_or(0),
                    flagged: r.try_get::<_, Vec<String>>(15)?.into_iter().collect(),
                };
                let size = serde_json::to_vec(&x).map_or(usize::MAX, |b| b.len());
                if bytes + size > KEPT_BYTES {
                    if kept.exchanges.is_empty() {
                        tracing::warn!(session = %session, size, "an exchange is too large to carry to the person's computer; it stays on this machine");
                        self.carried(session, engine, std::slice::from_ref(&x.key))
                            .await?;
                    }
                    break;
                }
                bytes += size;
                kept.exchanges.push(x);
            }
            if kept.exchanges.is_empty() {
                continue;
            }
            return Ok(Some(ToCarry {
                session,
                project,
                kept,
            }));
        }
    }

    /// On a machine: `session`'s exchanges `keys` were carried.
    pub async fn carried(&self, session: Uuid, engine: Engine, keys: &[String]) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE memory_exchanges SET carried_at = now() \
                 WHERE session = $1 AND engine = $2 AND key = ANY($3) AND ended IS NOT NULL",
                &[&session, &engine.as_str(), &keys],
            )
            .await
            .context("noting exchanges carried")?;
        Ok(())
    }

    /// On the person's own computer: what it keeps of a machine's session
    /// `session`: its name and engine, and the folder and project of its
    /// latest exchange; none when it keeps nothing of it.
    pub async fn machine_source(
        &self,
        session: Uuid,
    ) -> Result<Option<(String, Engine, String, String)>> {
        let client = self.pool().get().await?;
        let row = client
            .query_opt(
                "SELECT m.name, m.engine, e.folder, e.project FROM memory_sessions m \
                 JOIN memory_exchanges e ON e.session = m.session \
                 WHERE m.session = $1 ORDER BY e.seq DESC LIMIT 1",
                &[&session],
            )
            .await?;
        row.map(|r| {
            Ok((
                r.try_get(0)?,
                Engine::parse(r.try_get(1)?)?,
                r.try_get(2)?,
                r.try_get(3)?,
            ))
        })
        .transpose()
    }

    /// On the person's own computer: a machine's session's exchanges kept,
    /// in one transaction, as [`DeskStore::record_write`] keeps a session's
    /// here: each once by its key, never one forgotten, the first session
    /// to keep a key keeping it. How many were kept or completed.
    pub async fn keep_carried(&self, w: &CarriedWrite<'_>) -> Result<usize> {
        if w.exchanges.is_empty() {
            return Ok(0);
        }
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.execute(
            "INSERT INTO memory_sessions (session, engine, name, cli_session_id, sources, \
               updated_at) VALUES ($1, $2, $3, $4, \
               CASE WHEN $5::text IS NULL THEN '{}'::text[] ELSE ARRAY[$5::text] END, now()) \
             ON CONFLICT (session) DO UPDATE SET name = $3, \
               cli_session_id = COALESCE($4, memory_sessions.cli_session_id), \
               sources = CASE WHEN $5::text IS NULL OR $5::text = ANY(memory_sessions.sources) \
                 THEN memory_sessions.sources ELSE memory_sessions.sources || $5::text END, \
               updated_at = now()",
            &[
                &w.session,
                &w.engine.as_str(),
                &w.name,
                &w.cli_session_id,
                &w.source,
            ],
        )
        .await
        .context("naming a machine's session's memory")?;
        let keys: Vec<&str> = w.exchanges.iter().map(|x| x.key.as_str()).collect();
        tx.execute(
            "SELECT 1 FROM memory_exchanges WHERE engine = $1 AND key = ANY($2) \
             ORDER BY id FOR UPDATE",
            &[&w.engine.as_str(), &keys],
        )
        .await?;
        let base: i32 = tx
            .query_one(
                "SELECT COALESCE(MAX(seq), 0) FROM memory_exchanges WHERE session = $1",
                &[&w.session],
            )
            .await?
            .try_get(0)?;
        let insert = "INSERT INTO memory_exchanges (id, engine, key, session, group_id, project, \
               folder, seq, at, ended, asker, ask, answer, steps, files, commands, errors, \
               compaction, redacted, flagged) \
             SELECT gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, \
               $13, $14, $15, $16, $17, $18, $19 \
             WHERE NOT EXISTS (SELECT 1 FROM memory_forgotten f \
               WHERE f.engine = $1 AND f.ref = 'key:' || $2) \
             ON CONFLICT (engine, key) DO UPDATE SET ended = EXCLUDED.ended, \
               ask = EXCLUDED.ask, answer = EXCLUDED.answer, steps = EXCLUDED.steps, \
               files = EXCLUDED.files, commands = EXCLUDED.commands, \
               errors = EXCLUDED.errors, redacted = EXCLUDED.redacted, \
               flagged = EXCLUDED.flagged, \
               indexed_at = CASE WHEN (memory_exchanges.ask, memory_exchanges.answer, \
                 memory_exchanges.steps) IS DISTINCT FROM (EXCLUDED.ask, EXCLUDED.answer, \
                 EXCLUDED.steps) THEN NULL ELSE memory_exchanges.indexed_at END, \
               index_tries = CASE WHEN (memory_exchanges.ask, memory_exchanges.answer, \
                 memory_exchanges.steps) IS DISTINCT FROM (EXCLUDED.ask, EXCLUDED.answer, \
                 EXCLUDED.steps) THEN 0 ELSE memory_exchanges.index_tries END \
             WHERE memory_exchanges.session = EXCLUDED.session";
        let mut kept = 0;
        for (i, x) in w.exchanges.iter().enumerate() {
            let seq = base + i32::try_from(i).unwrap_or(i32::MAX - base) + 1;
            let steps = serde_json::to_value(&x.steps)?;
            let files: Vec<&str> = x.files.iter().map(String::as_str).collect();
            let flagged: Vec<&str> = x.flagged.iter().map(String::as_str).collect();
            let at: DateTime<Utc> = x.at;
            kept += tx
                .execute(
                    insert,
                    &[
                        &w.engine.as_str(),
                        &x.key,
                        &w.session,
                        &w.group,
                        &w.project,
                        &w.folder,
                        &seq,
                        &at,
                        &x.ended,
                        &x.asker.as_str(),
                        &x.ask,
                        &x.answer,
                        &steps,
                        &files,
                        &x.commands,
                        &x.errors,
                        &x.compaction,
                        &i32::try_from(x.redacted).unwrap_or(i32::MAX),
                        &flagged,
                    ],
                )
                .await
                .context("keeping a machine's session's exchange")?;
        }
        let at: Vec<DateTime<Utc>> = w.exchanges.iter().map(|x| x.at).collect();
        tx.execute(
            "INSERT INTO memory_record_keys (session, engine, key, at) \
             SELECT $1, $2, k, a FROM unnest($3::text[], $4::timestamptz[]) AS t(k, a) \
             ON CONFLICT DO NOTHING",
            &[&w.session, &w.engine.as_str(), &keys, &at],
        )
        .await
        .context("noting which exchanges a machine's session's record holds")?;
        tx.commit().await?;
        Ok(usize::try_from(kept).unwrap_or(usize::MAX))
    }
}
