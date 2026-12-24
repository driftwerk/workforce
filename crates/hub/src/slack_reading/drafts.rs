//! Where a person's Slack drafts and sending rules are kept (schema
//! `slackrules`, `V002__sending.sql`). A draft moves on only by a write
//! that names the state it leaves, so two replicas, or two clicks, move it
//! once; a send that outlived [`SENDING_FOR_SECS`] reads as unsure, never
//! as held.

use eyre::Result;
use tokio_postgres::Row;
use uuid::Uuid;

use super::sending::{Draft, DraftState, Rule, SendRule, Voice, SENDING_FOR_SECS};
use super::store::PgSlackRules;

/// The columns a draft is read with, a send that outlived its time read as
/// unsure.
const DRAFT: &str = "id, person, agent, voice, team, workspace, bot, boss, channel, target, \
     target_name, direct, thread_ts, quote, text, why, sent_ts, permalink, created_at, \
     updated_at, CASE WHEN state = 'sending' AND updated_at < now() - make_interval(secs => $1) \
     THEN 'unsure' ELSE state END AS state";

fn draft_of(row: &Row) -> Result<Draft> {
    let voice: String = row.try_get("voice")?;
    let state: String = row.try_get("state")?;
    Ok(Draft {
        id: row.try_get("id")?,
        person: row.try_get("person")?,
        agent: row.try_get("agent")?,
        voice: Voice::of(&voice).ok_or_else(|| eyre::eyre!("a draft's voice {voice}"))?,
        team: row.try_get("team")?,
        workspace: row.try_get("workspace")?,
        bot: row.try_get("bot")?,
        boss: row.try_get("boss")?,
        channel: row.try_get("channel")?,
        target: row.try_get("target")?,
        target_name: row.try_get("target_name")?,
        direct: row.try_get("direct")?,
        thread_ts: row.try_get("thread_ts")?,
        quote: row.try_get("quote")?,
        text: row.try_get("text")?,
        state: DraftState::of(&state).ok_or_else(|| eyre::eyre!("a draft's state {state}"))?,
        why: row.try_get("why")?,
        sent_ts: row.try_get("sent_ts")?,
        permalink: row.try_get("permalink")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn rule_of(row: &Row) -> Result<SendRule> {
    let voice: String = row.try_get("voice")?;
    let rule: String = row.try_get("rule")?;
    Ok(SendRule {
        team: row.try_get("team")?,
        target: row.try_get("target")?,
        target_name: row.try_get("target_name")?,
        voice: Voice::of(&voice).ok_or_else(|| eyre::eyre!("a rule's voice {voice}"))?,
        rule: Rule::of(&rule).ok_or_else(|| eyre::eyre!("a rule {rule}"))?,
    })
}

impl PgSlackRules {
    /// What `person` lets agents do posting to `target` in `team` as
    /// `voice`: ask, when they said nothing.
    pub async fn rule(&self, person: &str, team: &str, target: &str, voice: Voice) -> Result<Rule> {
        let conn = self.pool.get().await?;
        conn.query_opt(
            "SELECT rule FROM sending WHERE person = $1 AND team = $2 AND target = $3 AND voice = $4",
            &[&person, &team, &target, &voice.as_str()],
        )
        .await?
        .map_or(Ok(Rule::Ask), |row| {
            let rule: String = row.try_get(0)?;
            Rule::of(&rule).ok_or_else(|| eyre::eyre!("a rule {rule}"))
        })
    }

    /// Every rule `person` keeps, by workspace and place.
    pub async fn rules(&self, person: &str) -> Result<Vec<SendRule>> {
        let conn = self.pool.get().await?;
        conn.query(
            "SELECT team, target, target_name, voice, rule FROM sending WHERE person = $1 \
             ORDER BY team, target_name, voice",
            &[&person],
        )
        .await?
        .iter()
        .map(rule_of)
        .collect()
    }

    /// Keeps `rule` for `person`; asking, the default, is kept as no rule.
    pub async fn keep_rule(&self, person: &str, rule: &SendRule) -> Result<()> {
        let conn = self.pool.get().await?;
        match rule.rule {
            Rule::Ask => {
                conn.execute(
                    "DELETE FROM sending WHERE person = $1 AND team = $2 AND target = $3 AND voice = $4",
                    &[&person, &rule.team, &rule.target, &rule.voice.as_str()],
                )
                .await?
            }
            kept => {
                conn.execute(
                    "INSERT INTO sending (person, team, target, voice, target_name, rule, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, now()) \
                     ON CONFLICT (person, team, target, voice) DO UPDATE SET \
                         target_name = EXCLUDED.target_name, rule = EXCLUDED.rule, \
                         updated_at = EXCLUDED.updated_at",
                    &[
                        &person,
                        &rule.team,
                        &rule.target,
                        &rule.voice.as_str(),
                        &rule.target_name,
                        &kept.as_str(),
                    ],
                )
                .await?
            }
        };
        Ok(())
    }

    /// How many drafts wait on `person` now.
    pub async fn held_drafts(&self, person: &str) -> Result<i64> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query_one(
                "SELECT count(*) FROM drafts WHERE person = $1 AND state = 'held'",
                &[&person],
            )
            .await?
            .try_get(0)?)
    }

    /// The drafts waiting on `person` now, oldest first.
    pub async fn waiting_drafts(&self, person: &str) -> Result<Vec<Draft>> {
        let conn = self.pool.get().await?;
        conn.query(
            &format!(
                "SELECT {DRAFT} FROM drafts WHERE person = $2 AND state = 'held' \
                 ORDER BY created_at"
            ),
            &[&SENDING_FOR_SECS, &person],
        )
        .await?
        .iter()
        .map(draft_of)
        .collect()
    }

    /// Keeps `draft`, as it stands.
    pub async fn keep_draft(&self, draft: &Draft) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO drafts (id, person, agent, voice, team, workspace, bot, boss, channel, \
                 target, target_name, direct, thread_ts, quote, text, state, why, sent_ts, \
                 permalink, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
                 $18, $19, now(), now())",
            &[
                &draft.id,
                &draft.person,
                &draft.agent,
                &draft.voice.as_str(),
                &draft.team,
                &draft.workspace,
                &draft.bot,
                &draft.boss,
                &draft.channel,
                &draft.target,
                &draft.target_name,
                &draft.direct,
                &draft.thread_ts,
                &draft.quote,
                &draft.text,
                &draft.state.as_str(),
                &draft.why,
                &draft.sent_ts,
                &draft.permalink,
            ],
        )
        .await?;
        Ok(())
    }

    /// `person`'s draft `id`.
    pub async fn draft(&self, person: &str, id: Uuid) -> Result<Option<Draft>> {
        let conn = self.pool.get().await?;
        conn.query_opt(
            &format!("SELECT {DRAFT} FROM drafts WHERE id = $2 AND person = $3"),
            &[&SENDING_FOR_SECS, &id, &person],
        )
        .await?
        .as_ref()
        .map(draft_of)
        .transpose()
    }

    /// Moves `person`'s draft `id` from `from` to `to`, its text `text`
    /// when one is given and its why cleared: the draft as it is then, or
    /// none when it wasn't at `from`.
    async fn moved(
        &self,
        person: &str,
        id: Uuid,
        from: DraftState,
        to: DraftState,
        text: Option<&str>,
    ) -> Result<Option<Draft>> {
        let conn = self.pool.get().await?;
        conn.query_opt(
            &format!(
                "UPDATE drafts SET state = $4, text = COALESCE($5, text), why = NULL, \
                     updated_at = now() \
                 WHERE id = $2 AND person = $3 AND state = $6 RETURNING {DRAFT}"
            ),
            &[
                &SENDING_FOR_SECS,
                &id,
                &person,
                &to.as_str(),
                &text,
                &from.as_str(),
            ],
        )
        .await?
        .as_ref()
        .map(draft_of)
        .transpose()
    }

    /// Claims `person`'s held draft `id` to send, as `text` when they
    /// edited it: none when it isn't held, so only one claim sends it.
    pub async fn claim(&self, person: &str, id: Uuid, text: Option<&str>) -> Result<Option<Draft>> {
        self.moved(person, id, DraftState::Held, DraftState::Sending, text)
            .await
    }

    /// The person won't send their held draft `id`.
    pub async fn discard(&self, person: &str, id: Uuid) -> Result<Option<Draft>> {
        self.moved(person, id, DraftState::Held, DraftState::Discarded, None)
            .await
    }

    /// The person wants their discarded draft `id` back.
    pub async fn restore(&self, person: &str, id: Uuid) -> Result<Option<Draft>> {
        self.moved(person, id, DraftState::Discarded, DraftState::Held, None)
            .await
    }

    /// Draft `id`, being sent, ended `to`, with `why`, and where Slack put it
    /// when it went. A send that outlived its time writes nothing.
    pub async fn settle(
        &self,
        id: Uuid,
        to: DraftState,
        why: Option<&str>,
        sent: Option<(&str, &str)>,
    ) -> Result<Option<Draft>> {
        let conn = self.pool.get().await?;
        let (ts, permalink) = sent.unzip();
        conn.query_opt(
            &format!(
                "UPDATE drafts SET state = $3, why = $4, sent_ts = $5, permalink = $6, \
                     updated_at = now() \
                 WHERE id = $2 AND state = 'sending' \
                     AND updated_at >= now() - make_interval(secs => $1) \
                 RETURNING {DRAFT}"
            ),
            &[&SENDING_FOR_SECS, &id, &to.as_str(), &why, &ts, &permalink],
        )
        .await?
        .as_ref()
        .map(draft_of)
        .transpose()
    }

    /// Draft `id`, being sent, goes to `channel`: a direct message Slack
    /// just opened.
    pub async fn opened(&self, id: Uuid, channel: &str) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "UPDATE drafts SET channel = $2 WHERE id = $1 AND state = 'sending'",
            &[&id, &channel],
        )
        .await?;
        Ok(())
    }
}
