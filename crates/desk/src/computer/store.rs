//! The kill switch, grants, what each agent does on its own (V091) and
//! activity in Postgres (`desk` schema, V020).
//!
//! `arguments` reach here already tokenised by the caller
//! (`redact::tokenize_secrets` on the hub): nothing in this crate sees a
//! secret to strip. `person` and `arguments` are personal, erased with the
//! person by [`DeskStore::erase_access_person`].

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use serde::Serialize;
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;
use workforce_core::computer::{Ability, ActionKind, Level, Scope};

use super::on_its_own::OnItsOwn;
use super::policy::{Grant, RunOf};
use crate::store::DeskStore;

/// How long activity is kept.
pub const ACTIVITY_KEPT_DAYS: i64 = 90;
/// Most rows one page of activity holds.
pub const PAGE: i64 = 200;

/// A grant to keep, as an answer from Desk gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct NewGrant {
    pub hub: String,
    pub agent: String,
    pub person: String,
    pub ability: Ability,
    pub folder: Option<PathBuf>,
    pub connector: Option<String>,
    pub session_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub run: Option<RunOf>,
    /// The job's name, as Settings shows the grant.
    pub run_name: Option<String>,
}

/// A grant as Settings lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeptGrant {
    pub grant: Grant,
    pub run_name: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// One level or override, as Settings lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OnItsOwnRow {
    pub kind: ActionKind,
    pub scope: Scope,
    pub level: Level,
    pub created_at: DateTime<Utc>,
}

/// Why a level can't be kept as asked, in the person's words.
pub fn level_refusal(kind: ActionKind, scope: &Scope, level: Option<Level>) -> Option<String> {
    match (scope, level) {
        _ if !scope.fits(kind) => Some(
            "A host goes with other machines, a site with the browser, and a folder with commands, files or the Trash."
                .into(),
        ),
        (Scope::Whole, Some(Level::InFolders)) if !kind.takes_folders() => Some(
            "Other machines and the browser are allowed one by one, or everywhere.".into(),
        ),
        (Scope::Folder(_) | Scope::Host(_) | Scope::Site(_), Some(Level::InFolders)) => {
            Some("An override for one folder, host or site lets it do that there.".into())
        }
        _ => None,
    }
}

/// One decided call, to record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Activity {
    pub hub: String,
    pub agent: String,
    pub person: Option<String>,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    /// read | write | delete | exec | session | connector
    pub kind: String,
    /// What it did, as the person reads it: a path, a command, "Linear ·
    /// create issue".
    pub doing: String,
    pub folder: Option<String>,
    pub connector: Option<String>,
    pub tool: String,
    pub vault_source: Option<String>,
    /// rule | grant | session | person | classifier | on_its_own
    pub decided_by: String,
    pub outcome: Value,
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<i32>,
    /// What the call was given, as the gate summarised it: its tool, its
    /// targets and a short redacted line, never file contents.
    pub arguments: Value,
    /// The paired device whose answer decided it, where a person answered.
    pub device: Option<String>,
}

/// A recorded call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivityRow {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub activity: Activity,
}

/// Which activity a page is of, and where it starts: after `before`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityFilter {
    pub agent: Option<String>,
    pub kind: Option<String>,
    /// How it was decided: `on_its_own` for what the agent did on its own.
    pub decided_by: Option<String>,
    pub before: Option<(DateTime<Utc>, Uuid)>,
}

const GRANT_COLUMNS: &str = "id, hub, agent, person, ability, folder, connector, session_id, \
     run_kind, run_id, run_name, expires_at, created_at";

fn kept_grant(row: &Row) -> Result<KeptGrant> {
    let ability: String = row.try_get("ability")?;
    let run = match (
        row.try_get::<_, Option<String>>("run_kind")?,
        row.try_get::<_, Option<String>>("run_id")?,
    ) {
        (Some(kind), Some(id)) => Some(RunOf { kind, id }),
        _ => None,
    };
    Ok(KeptGrant {
        grant: Grant {
            id: row.try_get("id")?,
            hub: row.try_get("hub")?,
            agent: row.try_get("agent")?,
            person: row.try_get("person")?,
            ability: Ability::parse(&ability).ok_or_else(|| eyre!("unknown ability {ability}"))?,
            folder: row
                .try_get::<_, Option<String>>("folder")?
                .map(PathBuf::from),
            connector: row.try_get("connector")?,
            session_id: row.try_get("session_id")?,
            run,
        },
        run_name: row.try_get("run_name")?,
        expires_at: row.try_get("expires_at")?,
        created_at: row.try_get("created_at")?,
    })
}

fn activity_row(row: &Row) -> Result<ActivityRow> {
    Ok(ActivityRow {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        activity: Activity {
            hub: row.try_get("hub")?,
            agent: row.try_get("agent")?,
            person: row.try_get("person")?,
            session_id: row.try_get("session_id")?,
            request_id: row.try_get("request_id")?,
            kind: row.try_get("kind")?,
            doing: row.try_get("doing")?,
            folder: row.try_get("folder")?,
            connector: row.try_get("connector")?,
            tool: row.try_get("tool")?,
            vault_source: row.try_get("vault_source")?,
            decided_by: row.try_get("decided_by")?,
            outcome: row.try_get("outcome")?,
            reason: row.try_get("reason")?,
            exit_code: row.try_get("exit_code")?,
            duration_ms: row.try_get("duration_ms")?,
            arguments: row.try_get("arguments")?,
            device: row.try_get("device")?,
        },
    })
}

fn path_text(path: &Option<PathBuf>) -> Option<String> {
    path.as_ref().map(|p| p.to_string_lossy().into_owned())
}

impl DeskStore {
    /// Which state of the kill switch and grants is current: changes with
    /// every write to them through this store.
    pub fn access_version(&self) -> u64 {
        self.access_version
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn access_changed(&self) {
        self.access_version
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Whether the person stopped all access to this computer. No row yet
    /// is not stopped.
    pub async fn access_stopped(&self) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt("SELECT stopped FROM access_settings WHERE id", &[])
            .await?
            .map(|r| r.try_get(0))
            .transpose()?
            .unwrap_or(false))
    }

    pub async fn set_access_stopped(&self, stopped: bool) -> Result<()> {
        let client = self.pool().get().await?;
        self.access_changed();
        client
            .execute(
                "INSERT INTO access_settings (id, stopped, updated_at) VALUES (true, $1, now())
                 ON CONFLICT (id) DO UPDATE SET stopped = EXCLUDED.stopped, updated_at = now()",
                &[&stopped],
            )
            .await?;
        Ok(())
    }

    /// The grants that hold now for `agent` on `hub`: expired ones are left
    /// out, so the verdict needs no clock.
    pub async fn live_grants(&self, hub: &str, agent: &str) -> Result<Vec<Grant>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {GRANT_COLUMNS} FROM access_grants
                     WHERE hub = $1 AND agent = $2 AND (expires_at IS NULL OR expires_at > now())"
                ),
                &[&hub, &agent],
            )
            .await?;
        rows.iter().map(|r| Ok(kept_grant(r)?.grant)).collect()
    }

    /// Every live grant, or one agent's, newest first, as Settings lists them.
    pub async fn grants(&self, agent: Option<&str>) -> Result<Vec<KeptGrant>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {GRANT_COLUMNS} FROM access_grants
                     WHERE ($1::text IS NULL OR agent = $1)
                       AND (expires_at IS NULL OR expires_at > now())
                     ORDER BY created_at DESC, id"
                ),
                &[&agent],
            )
            .await?;
        rows.iter().map(kept_grant).collect()
    }

    pub async fn add_grant(&self, new: &NewGrant) -> Result<Grant> {
        let id = Uuid::new_v4();
        let client = self.pool().get().await?;
        self.access_changed();
        client
            .execute(
                "INSERT INTO access_grants
                   (id, hub, agent, person, ability, folder, connector, session_id, expires_at,
                    run_kind, run_id, run_name)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                &[
                    &id,
                    &new.hub,
                    &new.agent,
                    &new.person,
                    &new.ability.as_str(),
                    &path_text(&new.folder),
                    &new.connector,
                    &new.session_id,
                    &new.expires_at,
                    &new.run.as_ref().map(|r| r.kind.clone()),
                    &new.run.as_ref().map(|r| r.id.clone()),
                    &new.run_name,
                ],
            )
            .await?;
        Ok(Grant {
            id,
            hub: new.hub.clone(),
            agent: new.agent.clone(),
            person: new.person.clone(),
            ability: new.ability,
            folder: new.folder.clone(),
            connector: new.connector.clone(),
            session_id: new.session_id.clone(),
            run: new.run.clone(),
        })
    }

    /// What `agent` on `hub` does on its own.
    pub async fn on_its_own(&self, hub: &str, agent: &str) -> Result<OnItsOwn> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT kind, scope, level FROM access_on_its_own WHERE hub = $1 AND agent = $2",
                &[&hub, &agent],
            )
            .await?;
        let rows: Vec<(String, String, String)> = rows
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
            .collect::<Result<_>>()?;
        Ok(OnItsOwn::from_rows(
            rows.iter()
                .map(|(k, s, l)| (k.as_str(), s.as_str(), l.as_str())),
        ))
    }

    /// `agent`'s levels and overrides on `hub`, kinds first, as Settings
    /// lists them; one this hub can't read is left out.
    pub async fn on_its_own_rows(&self, hub: &str, agent: &str) -> Result<Vec<OnItsOwnRow>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT kind, scope, level, created_at FROM access_on_its_own
                  WHERE hub = $1 AND agent = $2 ORDER BY kind, scope",
                &[&hub, &agent],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let (kind, scope, level): (String, String, String) =
                    (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
                OnItsOwn::row(&kind, &scope, &level)
                    .map(|(kind, scope, level)| {
                        Ok(OnItsOwnRow {
                            kind,
                            scope,
                            level,
                            created_at: r.try_get(3)?,
                        })
                    })
                    .transpose()
            })
            .filter_map(Result::transpose)
            .collect()
    }

    /// Sets what `agent` does on its own for `kind` in `scope`: `None` asks
    /// each time again, never refused. Refused, in the person's words,
    /// where a level doesn't fit ([`level_refusal`]). Whether there was a row to change:
    /// `false` only for asking again where it already asked.
    pub async fn set_on_its_own(
        &self,
        hub: &str,
        agent: &str,
        kind: ActionKind,
        scope: &Scope,
        level: Option<Level>,
    ) -> Result<bool> {
        if let Some(why) = level.and_then(|_| level_refusal(kind, scope, level)) {
            eyre::bail!("{why}");
        }
        let client = self.pool().get().await?;
        let changed = match level {
            None => {
                client
                    .execute(
                        "DELETE FROM access_on_its_own
                          WHERE hub = $1 AND agent = $2 AND kind = $3 AND scope = $4",
                        &[&hub, &agent, &kind.as_str(), &scope.text()],
                    )
                    .await?
            }
            Some(level) => {
                client
                    .execute(
                        "INSERT INTO access_on_its_own (hub, agent, kind, scope, level)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT (hub, agent, kind, scope)
                         DO UPDATE SET level = EXCLUDED.level, created_at = now()",
                        &[&hub, &agent, &kind.as_str(), &scope.text(), &level.as_str()],
                    )
                    .await?
            }
        };
        self.access_changed();
        Ok(changed > 0)
    }

    /// "Ask me again": forgets everything `agent` on `hub` does on its own
    /// and every grant it holds, standing and for a session, at once. How
    /// many were forgotten.
    pub async fn ask_again(&self, hub: &str, agent: &str) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let levels = tx
            .execute(
                "DELETE FROM access_on_its_own WHERE hub = $1 AND agent = $2",
                &[&hub, &agent],
            )
            .await?;
        let grants = tx
            .execute(
                "DELETE FROM access_grants WHERE hub = $1 AND agent = $2",
                &[&hub, &agent],
            )
            .await?;
        tx.commit().await?;
        self.access_changed();
        Ok(levels + grants)
    }

    /// Whether there was such a grant.
    pub async fn revoke_grant(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        self.access_changed();
        Ok(client
            .execute("DELETE FROM access_grants WHERE id = $1", &[&id])
            .await?
            > 0)
    }

    /// Drops a session's allowances: it rolled over, or the person pressed
    /// "Forget".
    pub async fn forget_session_grants(&self, session_id: &str) -> Result<u64> {
        let client = self.pool().get().await?;
        self.access_changed();
        Ok(client
            .execute(
                "DELETE FROM access_grants WHERE session_id = $1",
                &[&session_id],
            )
            .await?)
    }

    /// Drops every "Allow for this session" a browser holds, for `agent` or
    /// for every agent: the person pressed Stop on it.
    pub async fn forget_browser_grants(&self, agent: Option<&str>) -> Result<u64> {
        let client = self.pool().get().await?;
        self.access_changed();
        Ok(client
            .execute(
                "DELETE FROM access_grants
                  WHERE session_id IS NOT NULL
                    AND (connector IN ('browser', 'chrome')
                         OR connector LIKE 'browser:%'
                         OR connector LIKE 'chrome:%'
                         OR connector LIKE 'chrome-visit:%')
                    AND ($1::TEXT IS NULL OR agent = $1)",
                &[&agent],
            )
            .await?)
    }

    pub async fn record_activity(&self, a: &Activity) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO access_activity
                   (id, hub, agent, person, session_id, request_id, kind, doing, folder, connector,
                    tool, vault_source, decided_by, outcome, reason, exit_code, duration_ms,
                    arguments, device)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                         $17, $18, $19)",
                &[
                    &id,
                    &a.hub,
                    &a.agent,
                    &a.person,
                    &a.session_id,
                    &a.request_id,
                    &a.kind,
                    &a.doing,
                    &a.folder,
                    &a.connector,
                    &a.tool,
                    &a.vault_source,
                    &a.decided_by,
                    &a.outcome,
                    &a.reason,
                    &a.exit_code,
                    &a.duration_ms,
                    &a.arguments,
                    &a.device,
                ],
            )
            .await?;
        Ok(id)
    }

    /// A page of activity, newest first.
    pub async fn activity(&self, filter: &ActivityFilter) -> Result<Vec<ActivityRow>> {
        let client = self.pool().get().await?;
        let (before_at, before_id) = filter.before.unzip();
        let rows = client
            .query(
                "SELECT * FROM access_activity
                 WHERE ($1::text IS NULL OR agent = $1)
                   AND ($2::text IS NULL OR kind = $2)
                   AND ($3::timestamptz IS NULL OR (at, id) < ($3, $4))
                   AND ($6::text IS NULL OR decided_by = $6)
                 ORDER BY at DESC, id DESC
                 LIMIT $5",
                &[
                    &filter.agent,
                    &filter.kind,
                    &before_at,
                    &before_id,
                    &PAGE,
                    &filter.decided_by,
                ],
            )
            .await?;
        rows.iter().map(activity_row).collect()
    }

    /// Drops activity older than `before` and grants that have expired: at
    /// start and daily, with `before` [`ACTIVITY_KEPT_DAYS`] ago.
    pub async fn prune_access(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut client = self.pool().get().await?;
        self.access_changed();
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let activity = tx
            .execute("DELETE FROM access_activity WHERE at < $1", &[&before])
            .await?;
        let grants = tx
            .execute(
                "DELETE FROM access_grants WHERE expires_at IS NOT NULL AND expires_at <= now()",
                &[],
            )
            .await?;
        let kept = tx.commit().await;
        // Whoever read the grants meanwhile read them as they were.
        self.access_changed();
        kept?;
        Ok(activity + grants)
    }

    /// Drops the browser's "Allow for this session" answers `agent` holds in
    /// the conversation keyed `session`: the person pressed Stop there.
    pub async fn forget_browser_grants_in(&self, agent: &str, session: &str) -> Result<u64> {
        let client = self.pool().get().await?;
        self.access_changed();
        Ok(client
            .execute(
                "DELETE FROM access_grants
                  WHERE agent = $1 AND session_id = $2
                    AND (connector IN ('browser', 'chrome')
                         OR connector LIKE 'browser:%'
                         OR connector LIKE 'chrome:%'
                         OR connector LIKE 'chrome-visit:%')",
                &[&agent, &session],
            )
            .await?)
    }

    /// Everyone [`Self::erase_access_person`] would erase something of,
    /// with how many rows each (activity and grants): what the identity
    /// lifecycle diffs against the people it knows.
    pub async fn access_people(&self) -> Result<Vec<(String, u64)>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let rows = tx
            .query(
                "SELECT person, count(*) FROM (
                     SELECT person FROM access_activity WHERE person IS NOT NULL
                     UNION ALL
                     SELECT person FROM access_grants
                 ) held GROUP BY person ORDER BY person",
                &[],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let held: i64 = r.try_get(1)?;
                Ok((r.try_get(0)?, u64::try_from(held).unwrap_or(0)))
            })
            .collect()
    }

    /// How many rows [`Self::erase_access_person`] would erase of `person`:
    /// their activity and their grants.
    pub async fn access_of(&self, person: &str) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let held: i64 = tx
            .query_one(
                "SELECT (SELECT count(*) FROM access_activity WHERE person = $1)
                      + (SELECT count(*) FROM access_grants WHERE person = $1)",
                &[&person],
            )
            .await?
            .try_get(0)?;
        Ok(u64::try_from(held).unwrap_or(0))
    }

    /// How many rows of activity name `person`.
    pub async fn activity_of(&self, person: &str) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let held: i64 = tx
            .query_one(
                "SELECT count(*) FROM access_activity WHERE person = $1",
                &[&person],
            )
            .await?
            .try_get(0)?;
        Ok(u64::try_from(held).unwrap_or(0))
    }

    /// Names `into` on the activity that named `from`: one person merged
    /// into another.
    pub async fn move_activity_person(&self, from: &str, into: &str) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let moved = tx
            .execute(
                "UPDATE access_activity SET person = $2 WHERE person = $1",
                &[&from, &into],
            )
            .await?;
        tx.commit().await?;
        Ok(moved)
    }

    /// The screenshots `person`'s browser activity names, for erasing with
    /// it ([`Self::erase_access_person`]).
    pub async fn browser_shots_of(&self, person: &str) -> Result<Vec<String>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let rows = tx
            .query(
                "SELECT arguments->>'screenshot' FROM access_activity
                  WHERE person = $1 AND kind = 'browser' AND arguments ? 'screenshot'",
                &[&person],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| r.try_get::<_, Option<String>>(0).ok().flatten())
            .collect())
    }

    /// Erases what is kept of `person`: the activity of their turns, and
    /// their grants too. A grant names the one person whose Desk this is,
    /// so erasing that person leaves nobody for it to stand for; the
    /// identity lifecycle's tally counts both ([`Self::access_of`]).
    pub async fn erase_access_person(&self, person: &str) -> Result<u64> {
        let mut client = self.pool().get().await?;
        self.access_changed();
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        // Activity first, as the prune: in the other order the two could each
        // hold rows the other waits for.
        let activity = tx
            .execute("DELETE FROM access_activity WHERE person = $1", &[&person])
            .await?;
        let grants = tx
            .execute("DELETE FROM access_grants WHERE person = $1", &[&person])
            .await?;
        let erased = tx.commit().await;
        // Whoever read the grants meanwhile read them as they were.
        self.access_changed();
        erased?;
        Ok(grants + activity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::build_pool;
    use crate::store::tests::{brief_pool, slowed, still_brief};
    use chrono::Duration;
    use serde_json::json;
    use workforce_postgres::test_support::with_test_pool;

    fn new_grant(agent: &str, session: Option<&str>, expires: Option<DateTime<Utc>>) -> NewGrant {
        NewGrant {
            hub: "local".into(),
            agent: agent.into(),
            person: "sarah".into(),
            ability: Ability::Run,
            folder: Some(PathBuf::from("/Users/sarah/dev/acme-web")),
            connector: None,
            session_id: session.map(str::to_string),
            expires_at: expires,
            run: None,
            run_name: None,
        }
    }

    fn activity(agent: &str, kind: &str, person: &str) -> Activity {
        Activity {
            hub: "local".into(),
            agent: agent.into(),
            person: Some(person.into()),
            session_id: Some("s1".into()),
            request_id: None,
            kind: kind.into(),
            doing: "npm test".into(),
            folder: Some("~/dev/acme-web".into()),
            connector: None,
            tool: "exec.run".into(),
            vault_source: None,
            decided_by: "person".into(),
            outcome: json!({"ran": true}),
            reason: None,
            exit_code: Some(0),
            duration_ms: Some(12),
            arguments: json!({"command": "npm test"}),
            device: Some("desk-device".into()),
        }
    }

    /// DW-1311: merging a person, erasing one and the daily prune outlast
    /// the statement limit their pool sets, which holds again after.
    #[tokio::test]
    async fn a_whole_persons_access_work_outlasts_the_statement_limit() {
        with_test_pool(brief_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            store
                .add_grant(&new_grant("allan", None, None))
                .await
                .unwrap();
            slowed(&pool, "UPDATE", &["access_activity"]).await;
            slowed(&pool, "DELETE", &["access_activity", "access_grants"]).await;

            assert_eq!(store.move_activity_person("tom", "sarah").await.unwrap(), 0);
            assert_eq!(store.prune_access(Utc::now()).await.unwrap(), 0);
            assert_eq!(store.erase_access_person("sarah").await.unwrap(), 1);
            still_brief(&pool).await;
        })
        .await;
    }

    /// DW-1311: what merging and erasing a person read first goes through all
    /// the activity kept, so it outlasts the statement limit too.
    #[tokio::test]
    async fn finding_a_persons_activity_outlasts_the_statement_limit() {
        with_test_pool(brief_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let mut shot = activity("allan", "browser", "sarah");
            shot.arguments = json!({"screenshot": "a.png"});
            store.record_activity(&shot).await.unwrap();
            let client = pool.get().await.unwrap();
            client
                .batch_execute(
                    "ALTER TABLE desk.access_activity RENAME TO access_activity_kept; \
                     CREATE VIEW desk.access_activity AS \
                     WITH slow AS MATERIALIZED (SELECT pg_sleep(1)) \
                     SELECT k.* FROM desk.access_activity_kept k, slow",
                )
                .await
                .unwrap();
            let count = "SELECT count(*) FROM access_activity WHERE person = 'sarah'";
            assert!(client.query_one(count, &[]).await.is_err(), "slow enough");
            drop(client);

            assert_eq!(store.activity_of("sarah").await.unwrap(), 1);
            assert_eq!(store.access_of("sarah").await.unwrap(), 1);
            assert_eq!(store.browser_shots_of("sarah").await.unwrap(), ["a.png"]);
            let people = store.access_people().await.unwrap();
            assert_eq!(people, [("sarah".to_string(), 1)]);
            still_brief(&pool).await;
        })
        .await;
    }

    #[tokio::test]
    async fn the_kill_switch_starts_off_and_holds_what_was_set() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            assert!(!store.access_stopped().await.unwrap());
            store.set_access_stopped(true).await.unwrap();
            assert!(store.access_stopped().await.unwrap());
            store.set_access_stopped(false).await.unwrap();
            assert!(!store.access_stopped().await.unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn grants_round_trip_and_only_live_ones_reach_the_verdict() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let mut standing = new_grant("allan", None, None);
            standing.run = Some(RunOf {
                kind: "job".into(),
                id: "j1".into(),
            });
            standing.run_name = Some("Morning build".into());
            let kept = store.add_grant(&standing).await.unwrap();
            let session = store
                .add_grant(&new_grant(
                    "allan",
                    Some("s1"),
                    Some(Utc::now() + Duration::hours(12)),
                ))
                .await
                .unwrap();
            store
                .add_grant(&new_grant(
                    "allan",
                    Some("s0"),
                    Some(Utc::now() - Duration::minutes(1)),
                ))
                .await
                .unwrap();
            store
                .add_grant(&new_grant("ben", None, None))
                .await
                .unwrap();

            let mut live = store.live_grants("local", "allan").await.unwrap();
            live.sort_by_key(|g| g.session_id.clone());
            assert_eq!(live, vec![kept.clone(), session.clone()]);
            assert!(store.live_grants("acme", "allan").await.unwrap().is_empty());

            let listed = store.grants(Some("allan")).await.unwrap();
            assert_eq!(listed.len(), 2);
            let job = listed.iter().find(|g| g.grant.id == kept.id).unwrap();
            assert_eq!(job.run_name.as_deref(), Some("Morning build"));
            assert_eq!(store.grants(None).await.unwrap().len(), 3);

            assert_eq!(store.forget_session_grants("s1").await.unwrap(), 1);
            assert!(store.revoke_grant(kept.id).await.unwrap());
            assert!(!store.revoke_grant(kept.id).await.unwrap());
            assert!(store
                .live_grants("local", "allan")
                .await
                .unwrap()
                .is_empty());
            // The expired one is still there until pruned.
            assert_eq!(
                store
                    .prune_access(Utc::now() - Duration::days(90))
                    .await
                    .unwrap(),
                1
            );
        })
        .await;
    }

    #[tokio::test]
    async fn stopping_the_browser_forgets_its_session_allowances_only() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let site = |agent: &str, connector: &str, session: Option<&str>| NewGrant {
                ability: Ability::ConnectorWrite,
                folder: None,
                connector: Some(connector.into()),
                ..new_grant(agent, session, Some(Utc::now() + Duration::hours(12)))
            };
            store
                .add_grant(&site("allan", "browser:shop.example", Some("s1")))
                .await
                .unwrap();
            store
                .add_grant(&site("ben", "browser:docs.example", Some("s2")))
                .await
                .unwrap();
            for theirs in ["chrome", "chrome-visit:bank.test"] {
                store
                    .add_grant(&site("ben", theirs, Some("s2")))
                    .await
                    .unwrap();
            }
            let linear = store
                .add_grant(&site("allan", "linear", Some("s1")))
                .await
                .unwrap();
            let standing = store
                .add_grant(&new_grant("allan", None, None))
                .await
                .unwrap();

            assert_eq!(store.forget_browser_grants(Some("allan")).await.unwrap(), 1);
            assert_eq!(store.forget_browser_grants(None).await.unwrap(), 3);
            let mut left: Vec<Uuid> = store
                .live_grants("local", "allan")
                .await
                .unwrap()
                .into_iter()
                .map(|g| g.id)
                .collect();
            left.sort();
            let mut kept = vec![linear.id, standing.id];
            kept.sort();
            assert_eq!(left, kept, "another connector and standing grants stay");
        })
        .await;
    }

    /// A turn's own Stop drops what that conversation allowed the browser,
    /// and nothing else; a person's browser screenshots are found to erase.
    #[tokio::test]
    async fn a_turns_stop_forgets_its_conversations_browser_allowances_only() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let site = |agent: &str, connector: &str, session: &str| NewGrant {
                ability: Ability::ConnectorWrite,
                folder: None,
                connector: Some(connector.into()),
                ..new_grant(agent, Some(session), Some(Utc::now() + Duration::hours(12)))
            };
            for g in [
                site("allan", "browser:https://shop.example", "desk:allan"),
                site("allan", "browser:https://shop.example", "desk:other"),
                site("allan", "linear", "desk:allan"),
                site("ben", "browser:https://shop.example", "desk:allan"),
            ] {
                store.add_grant(&g).await.unwrap();
            }
            assert_eq!(
                store
                    .forget_browser_grants_in("allan", "desk:allan")
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(store.live_grants("local", "allan").await.unwrap().len(), 2);
            assert_eq!(store.live_grants("local", "ben").await.unwrap().len(), 1);

            let mut shot = activity("allan", "browser", "sarah");
            shot.arguments = json!({"tool": "browser.click", "screenshot": "a.png"});
            store.record_activity(&shot).await.unwrap();
            store
                .record_activity(&activity("allan", "exec", "sarah"))
                .await
                .unwrap();
            assert_eq!(
                store.browser_shots_of("sarah").await.unwrap(),
                vec!["a.png".to_string()]
            );
            assert!(store.browser_shots_of("tom").await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn levels_round_trip_and_ask_again_forgets_them_with_every_grant() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let devbox = Scope::Host("devbox".into());
            let before = store.access_version();
            store
                .set_on_its_own(
                    "local",
                    "robin",
                    ActionKind::Commands,
                    &Scope::Whole,
                    Some(Level::InFolders),
                )
                .await
                .unwrap();
            assert!(store.access_version() > before);
            store
                .set_on_its_own(
                    "local",
                    "robin",
                    ActionKind::Network,
                    &devbox,
                    Some(Level::Anywhere),
                )
                .await
                .unwrap();
            store
                .set_on_its_own(
                    "local",
                    "robin",
                    ActionKind::Commands,
                    &Scope::Whole,
                    Some(Level::Anywhere),
                )
                .await
                .unwrap();
            store
                .set_on_its_own(
                    "local",
                    "ben",
                    ActionKind::Browser,
                    &Scope::Whole,
                    Some(Level::Anywhere),
                )
                .await
                .unwrap();
            let robin = store.on_its_own("local", "robin").await.unwrap();
            assert_eq!(
                robin.levels.into_iter().collect::<Vec<_>>(),
                vec![(ActionKind::Commands, Level::Anywhere)]
            );
            assert_eq!(robin.scoped, vec![(ActionKind::Network, devbox.clone())]);
            assert_eq!(
                store
                    .on_its_own_rows("local", "robin")
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.kind, r.scope, r.level))
                    .collect::<Vec<_>>(),
                vec![
                    (ActionKind::Commands, Scope::Whole, Level::Anywhere),
                    (ActionKind::Network, devbox.clone(), Level::Anywhere),
                ]
            );
            assert_eq!(
                store.on_its_own("acme", "robin").await.unwrap(),
                OnItsOwn::default()
            );

            // What doesn't fit is refused and nothing is written.
            for (kind, scope, level) in [
                (ActionKind::Network, Scope::Whole, Level::InFolders),
                (
                    ActionKind::Commands,
                    Scope::Host("devbox".into()),
                    Level::Anywhere,
                ),
                (
                    ActionKind::Files,
                    Scope::Folder(PathBuf::from("/x")),
                    Level::InFolders,
                ),
            ] {
                assert!(store
                    .set_on_its_own("local", "robin", kind, &scope, Some(level))
                    .await
                    .is_err());
            }

            assert!(store
                .set_on_its_own("local", "robin", ActionKind::Network, &devbox, None)
                .await
                .unwrap());
            assert!(
                !store
                    .set_on_its_own("local", "robin", ActionKind::Network, &devbox, None)
                    .await
                    .unwrap(),
                "a second removal finds nothing to remove"
            );
            assert!(store
                .on_its_own("local", "robin")
                .await
                .unwrap()
                .scoped
                .is_empty());

            store
                .add_grant(&new_grant("robin", None, None))
                .await
                .unwrap();
            store
                .add_grant(&new_grant("robin", Some("s1"), None))
                .await
                .unwrap();
            store
                .add_grant(&new_grant("ben", None, None))
                .await
                .unwrap();
            let before = store.access_version();
            assert_eq!(store.ask_again("local", "robin").await.unwrap(), 3);
            assert!(store.access_version() > before);
            assert_eq!(
                store.on_its_own("local", "robin").await.unwrap(),
                OnItsOwn::default()
            );
            assert!(store
                .live_grants("local", "robin")
                .await
                .unwrap()
                .is_empty());
            assert_eq!(store.live_grants("local", "ben").await.unwrap().len(), 1);
            assert_eq!(
                store.on_its_own("local", "ben").await.unwrap().levels.len(),
                1
            );

            store
                .record_activity(&activity("robin", "exec", "sarah"))
                .await
                .unwrap();
            let mut alone = activity("robin", "exec", "sarah");
            alone.decided_by = "on_its_own".into();
            let alone = store.record_activity(&alone).await.unwrap();
            let own = store
                .activity(&ActivityFilter {
                    agent: Some("robin".into()),
                    decided_by: Some("on_its_own".into()),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(own.iter().map(|r| r.id).collect::<Vec<_>>(), vec![alone]);
        })
        .await;
    }

    #[tokio::test]
    async fn activity_pages_newest_first_prunes_and_erases_by_person() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let mut ids = vec![];
            for (agent, kind, person) in [
                ("allan", "exec", "sarah"),
                ("allan", "write", "sarah"),
                ("ben", "exec", "tom"),
            ] {
                ids.push(
                    store
                        .record_activity(&activity(agent, kind, person))
                        .await
                        .unwrap(),
                );
            }
            let all = store.activity(&ActivityFilter::default()).await.unwrap();
            assert_eq!(all.len(), 3);
            assert!(all
                .windows(2)
                .all(|w| (w[0].at, w[0].id) > (w[1].at, w[1].id)));
            assert_eq!(all[0].activity.arguments, json!({"command": "npm test"}));

            let allan_exec = store
                .activity(&ActivityFilter {
                    agent: Some("allan".into()),
                    kind: Some("exec".into()),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(allan_exec.len(), 1);
            assert_eq!(allan_exec[0].id, ids[0]);

            let after_first = store
                .activity(&ActivityFilter {
                    before: Some((all[0].at, all[0].id)),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(after_first, all[1..].to_vec());

            store
                .add_grant(&new_grant("allan", None, None))
                .await
                .unwrap();
            assert_eq!(
                store.access_people().await.unwrap(),
                [("sarah".to_string(), 3), ("tom".to_string(), 1)],
                "sarah's two rows of activity and her grant"
            );
            assert_eq!(store.activity_of("sarah").await.unwrap(), 2);
            assert_eq!(store.access_of("sarah").await.unwrap(), 3);
            assert_eq!(
                store.move_activity_person("tom", "thomas").await.unwrap(),
                1
            );
            assert_eq!(store.activity_of("tom").await.unwrap(), 0);
            assert_eq!(
                store.move_activity_person("thomas", "tom").await.unwrap(),
                1
            );
            assert_eq!(store.erase_access_person("sarah").await.unwrap(), 3);
            assert_eq!(store.activity_of("sarah").await.unwrap(), 0);
            let left = store.activity(&ActivityFilter::default()).await.unwrap();
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].activity.person.as_deref(), Some("tom"));

            assert_eq!(
                store
                    .prune_access(Utc::now() + Duration::seconds(1))
                    .await
                    .unwrap(),
                1
            );
            assert!(store
                .activity(&ActivityFilter::default())
                .await
                .unwrap()
                .is_empty());
        })
        .await;
    }
}
