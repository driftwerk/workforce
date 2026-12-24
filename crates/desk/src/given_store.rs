//! Who gave a session's prompts, in Postgres (`session_prompts`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;

use crate::charge::How;
use crate::crew::{Kind, PartyKind};
use crate::given::{Given, Giver, Givers, Started};
use crate::store::DeskStore;

impl DeskStore {
    /// Keeps that `given` goes into `session`; one going in again, from when
    /// it first did.
    pub async fn put_given(&self, session: Uuid, given: &Given) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_prompts \
                 (id, session, at, digest, giver, lead, tail) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (id) DO UPDATE SET session = EXCLUDED.session, \
                 digest = EXCLUDED.digest, giver = EXCLUDED.giver, \
                 lead = EXCLUDED.lead, tail = EXCLUDED.tail, heard_at = NULL",
                &[
                    &given.id,
                    &session,
                    &given.at,
                    &given.digest,
                    &given.giver.as_str(),
                    &given.lead,
                    &given.tail,
                ],
            )
            .await?;
        Ok(())
    }

    /// The prompt `id` never went in.
    pub async fn drop_given(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute("DELETE FROM session_prompts WHERE id = $1", &[&id])
            .await?;
        Ok(())
    }

    /// `session` was seen at `at` to have the prompt `digest`.
    pub async fn given_heard(&self, session: Uuid, digest: &[u8], at: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE session_prompts SET heard_at = $3 WHERE id = \
                 (SELECT id FROM session_prompts WHERE session = $1 AND digest = $2 \
                  AND heard_at IS NULL AND at <= $3 ORDER BY at LIMIT 1)",
                &[&session, &digest, &at],
            )
            .await?;
        Ok(())
    }

    /// What is known of who gave `session`'s prompts, but where its record's
    /// first one starts.
    pub async fn givers(&self, session: Uuid) -> Result<Givers> {
        let client = self.pool().get().await?;
        let id = session.to_string();
        let given = client
            .query(
                "SELECT id, at, digest, giver, lead, tail, heard_at \
                 FROM session_prompts WHERE session = $1 ORDER BY at",
                &[&session],
            )
            .await?
            .iter()
            .map(|row| {
                Ok(Given {
                    id: row.try_get("id")?,
                    at: row.try_get("at")?,
                    digest: row.try_get("digest")?,
                    giver: Giver::parse(row.try_get("giver")?)?,
                    lead: row.try_get("lead")?,
                    tail: row.try_get("tail")?,
                    heard_at: row.try_get("heard_at")?,
                })
            })
            .collect::<Result<_>>()?;
        let marks = client
            .query(
                "SELECT id, sender -> 'kind', words FROM line_messages \
                   WHERE recipient ->> 'id' = $1 \
                 UNION ALL \
                 SELECT id, sender -> 'kind', NULL FROM typed_prompts WHERE session = $2",
                &[&id, &session],
            )
            .await?
            .iter()
            .map(|row| {
                let giver = match row.try_get::<_, Option<&str>>(2)? {
                    Some(words) => Giver::parse(words)?,
                    None => serde_json::from_value::<PartyKind>(row.try_get(1)?)?.into(),
                };
                Ok((crate::line::mark(row.try_get(0)?), giver))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        let mut restarts = Vec::new();
        let mut starter = None;
        for row in client
            .query(
                "SELECT at, kind, actor -> 'kind', suggestion_id IS NOT NULL, text \
                 FROM activity WHERE subject ->> 'id' = $1 AND kind = ANY($2)",
                &[
                    &id,
                    &[Kind::Started, Kind::Resumed, Kind::Restarted]
                        .map(Kind::as_str)
                        .as_slice(),
                ],
            )
            .await?
        {
            let kind: &str = row.try_get(1)?;
            let acting: PartyKind = serde_json::from_value(row.try_get(2)?)?;
            let suggested: bool = row.try_get(3)?;
            let giver = match (kind == Kind::Restarted.as_str(), acting) {
                // The person's own restart takes no prompt: one with it is
                // Desk's, moving the session to another login.
                (true, PartyKind::You) if !suggested => Giver::Desk,
                _ => Giver::acting(acting, suggested),
            };
            match kind == Kind::Started.as_str() {
                true => starter = Some(giver).filter(|g| *g == Giver::Agent),
                false => restarts.push(Started {
                    at: row.try_get(0)?,
                    giver,
                    text: row.try_get(4)?,
                }),
            }
        }
        let unkept = client
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND NOT prompts_kept",
                &[&session],
            )
            .await?
            .is_some();
        // Its own connection, given back first.
        drop(client);
        let starter = match (unkept, starter) {
            (false, _) => None,
            (true, None) => self
                .charge(session)
                .await?
                .is_some_and(|c| c.how == How::Started)
                .then_some(Giver::Agent),
            (true, starter) => starter,
        };
        Ok(Givers {
            given,
            marks,
            restarts,
            starter,
            first: None,
        })
    }
}
