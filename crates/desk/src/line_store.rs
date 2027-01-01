//! Desk's lines in Postgres (`line_messages`). A row is written whole on
//! every change; the moves two parties can race on (handing a row to
//! Desk's plugin, answering a question, the person editing a queued row)
//! are each one statement that checks the state it moves from.

use chrono::{DateTime, Utc};
use eyre::Result;
use tokio_postgres::types::ToSql;
use tokio_postgres::{GenericClient, Row, Transaction};
use uuid::Uuid;

use crate::boss_notice::{Addressed, Listening, Noticed};
use crate::crew::Party;
use crate::given::{Given, Giver};
use crate::line::{Asked, Delivery, LineKind, LineMessage, Urgency};
use crate::open_item_store::{ALONE, REOPEN};
use crate::store::{record_notices, DeskStore};

const COLUMNS: &str = "id, at, sender, recipient, kind, text, in_reply_to, hop, delivery, \
    asked, escalation, group_id, delivered_at, handed_at, updated_at, chose, about, why, details, \
    urgency, outside, via, words";

/// Whether a row's words may go in now: a phone's only while it is paired,
/// and those its session would act on only while it may run things
/// ([`LineMessage::acts`]).
const MAY_GO: &str = "(line_messages.via IS NULL OR EXISTS (\
    SELECT 1 FROM desk_phones p LEFT JOIN desk_phone_switches s USING (person) \
    WHERE p.id = line_messages.via AND p.removed_at IS NULL \
    AND (NOT line_messages.acts OR (p.may_run AND coalesce(s.may_run, true)))))";

/// A question waiting on the person: asked of them, or given to them by
/// the overseer (as [`crate::service`]'s `needs_you` reads a row).
const WAITS_ON_YOU: &str =
    "(asked = 'escalated' OR (asked = 'open' AND recipient ->> 'kind' = 'you'))";

/// Takes the waiting row `$1` as `$2`.
fn take() -> String {
    format!(
        "UPDATE line_messages SET delivery = $2, \
         handed_at = CASE WHEN $2 = 'handed' THEN now() ELSE handed_at END, \
         delivered_at = CASE WHEN $2 = 'delivered' THEN now() ELSE delivered_at END, \
         updated_at = now() \
         WHERE id = $1 AND delivery IN ('queued', 'held') AND {MAY_GO} RETURNING {COLUMNS}"
    )
}

fn message(row: &Row) -> Result<LineMessage> {
    let party = |c: &str| -> Result<Party> { Ok(serde_json::from_value(row.try_get(c)?)?) };
    let mut m = LineMessage {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        from: party("sender")?,
        to: party("recipient")?,
        kind: LineKind::parse(row.try_get("kind")?)?,
        text: row.try_get("text")?,
        in_reply_to: row.try_get("in_reply_to")?,
        hop: row.try_get("hop")?,
        delivery: Delivery::parse(row.try_get("delivery")?)?,
        asked: row
            .try_get::<_, Option<&str>>("asked")?
            .map(Asked::parse)
            .transpose()?,
        escalation: row
            .try_get::<_, Option<serde_json::Value>>("escalation")?
            .and_then(|v| serde_json::from_value(v).ok()),
        chose: row.try_get("chose")?,
        about: row.try_get("about")?,
        why: row.try_get("why")?,
        details: row.try_get("details")?,
        question: None,
        group: row.try_get("group_id")?,
        delivered_at: row.try_get("delivered_at")?,
        handed_at: row.try_get("handed_at")?,
        updated_at: row.try_get("updated_at")?,
        waiting: None,
        urgency: row
            .try_get::<_, Option<&str>>("urgency")?
            .map(Urgency::parse)
            .transpose()?,
        actions: Vec::new(),
        late: false,
        outside: row.try_get("outside")?,
        via: row.try_get("via")?,
        words: row
            .try_get::<_, Option<&str>>("words")?
            .map(Giver::parse)
            .transpose()?,
    };
    m.shape();
    Ok(m)
}

/// Why answering a question didn't take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAnswered {
    NoSuchAsk,
    /// Answered (or withdrawn) already: the first answer stands.
    Already,
}

/// A session's report to its boss, in a `line_messages` query.
const BOSS_REPORT: &str = "kind = 'tell' AND recipient ->> 'kind' = 'manager'";

/// Writes `m` whole, new or changed, on `client`.
async fn put_line_on(client: &(impl GenericClient + Sync), m: &LineMessage) -> Result<()> {
    client
        .execute(
            &format!(
                "INSERT INTO line_messages ({COLUMNS}, acts) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24) \
                 ON CONFLICT (id) DO UPDATE SET recipient = EXCLUDED.recipient, \
                 text = EXCLUDED.text, delivery = EXCLUDED.delivery, \
                 asked = EXCLUDED.asked, escalation = EXCLUDED.escalation, \
                 delivered_at = EXCLUDED.delivered_at, handed_at = EXCLUDED.handed_at, \
                 updated_at = EXCLUDED.updated_at, acts = EXCLUDED.acts"
            ),
            &[
                &m.id,
                &m.at,
                &serde_json::to_value(&m.from)?,
                &serde_json::to_value(&m.to)?,
                &m.kind.as_str(),
                &workforce_common::financial::masked_text(&m.text),
                &m.in_reply_to,
                &m.hop,
                &m.delivery.as_str(),
                &m.asked.map(|a| a.as_str()),
                &m.escalation
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
                &m.group,
                &m.delivered_at,
                &m.handed_at,
                &m.updated_at,
                &m.chose,
                &m.about,
                &m.why,
                &m.details,
                &m.urgency.map(Urgency::as_str),
                &m.outside,
                &m.via,
                &m.words.map(Giver::as_str),
                &(m.via.is_some() && m.acts()),
            ],
        )
        .await?;
    Ok(())
}

/// Records on `tx` the notices each of `rows`, as written there, makes for
/// the bosses `listening`; what it recorded, to say once `tx` commits.
async fn notice_lines(
    tx: &mut Transaction<'_>,
    listening: Option<&dyn Listening>,
    rows: &[LineMessage],
) -> Result<Vec<Box<dyn Addressed>>> {
    let Some(listening) = listening else {
        return Ok(Vec::new());
    };
    let mut recorded = Vec::new();
    for row in rows {
        if let Some(notices) = listening.address(Noticed::Line(row)).await {
            record_notices(tx, &*notices).await?;
            recorded.push(notices);
        }
    }
    Ok(recorded)
}

/// Says `notices` were committed, once their transaction has.
async fn committed(notices: &[Box<dyn Addressed>]) {
    for n in notices {
        n.committed().await;
    }
}

impl DeskStore {
    /// Writes `m` whole, new or changed, with the notices it makes for
    /// the bosses that hear of it.
    pub async fn put_line(&self, m: &LineMessage) -> Result<()> {
        match self.addressed(Some(Noticed::Line(m))).await {
            None => put_line_on(&**self.pool().get().await?, m).await,
            Some(notices) => {
                self.with_notices(&*notices, async |tx| put_line_on(tx, m).await)
                    .await
            }
        }
    }

    /// Runs `sql`, which changes line rows and returns them, with the
    /// notices each changed row makes for the bosses that hear of it.
    async fn lines_changed(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<LineMessage>> {
        let mut client = self.pool().get().await?;
        let Some(listening) = self.listening().await else {
            return client
                .query(sql, params)
                .await?
                .iter()
                .map(message)
                .collect();
        };
        let mut tx = client.transaction().await?;
        let rows = tx
            .query(sql, params)
            .await?
            .iter()
            .map(message)
            .collect::<Result<Vec<_>>>()?;
        let notices = notice_lines(&mut tx, Some(&*listening), &rows).await?;
        tx.commit().await?;
        committed(&notices).await;
        Ok(rows)
    }

    pub async fn line_message(&self, id: Uuid) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!("SELECT {COLUMNS} FROM line_messages WHERE id = $1"),
                &[&id],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The answer to `ask`, once there is one.
    pub async fn line_reply_to(&self, ask: Uuid) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE in_reply_to = $1 AND kind = 'answer' AND delivery <> 'withdrawn' \
                     ORDER BY at LIMIT 1"
                ),
                &[&ask],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The word on `ask` a call waiting on it takes: its answer, or with
    /// none yet the first message to who asked it in reply to it, which
    /// leaves it open (a boss's "wait" on what waits for the person).
    pub async fn line_word_on(&self, ask: Uuid) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE in_reply_to = $1 AND kind IN ('answer', 'tell') \
                     AND delivery <> 'withdrawn' \
                     ORDER BY (kind = 'answer') DESC, at LIMIT 1"
                ),
                &[&ask],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The message to `recipient` (a party's id) whose marker is `mark`
    /// (the first characters of its id), newest first.
    pub async fn line_marked(&self, recipient: &str, mark: &str) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        let like = format!("{}%", mark.to_lowercase());
        client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE recipient ->> 'id' = $1 AND id::text LIKE $2 ORDER BY at DESC LIMIT 1"
                ),
                &[&recipient, &like],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// What waits to go to `recipient` (a party's id), oldest first.
    pub async fn line_inbox(&self, recipient: &str) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE recipient ->> 'id' = $1 AND delivery IN ('queued', 'handed', 'held') \
                     ORDER BY at, id"
                ),
                &[&recipient],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Withdraws what the overseer said to the session `recipient` that
    /// hasn't gone in: it never will.
    pub async fn line_withdraw_overseers(&self, recipient: &str) -> Result<Vec<LineMessage>> {
        self.lines_changed(
            &format!(
                "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                 WHERE recipient ->> 'id' = $1 AND sender ->> 'kind' = 'manager' \
                 AND kind = 'tell' AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
            ),
            &[&recipient],
        )
        .await
    }

    /// Withdraws what a boss said in reply to the question `ask` that
    /// answered nothing and hasn't gone in: its answer is there, so it
    /// never will.
    pub async fn line_withdraw_waits(&self, ask: Uuid) -> Result<Vec<LineMessage>> {
        self.lines_changed(
            &format!(
                "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                 WHERE in_reply_to = $1 AND sender ->> 'kind' = 'manager' \
                 AND kind = 'tell' AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
            ),
            &[&ask],
        )
        .await
    }

    /// Withdraws what the boss `boss` said to any session that hasn't gone
    /// in: it is held by Desk's breaker, so it never will.
    pub async fn line_withdraw_from_boss(&self, boss: &str) -> Result<Vec<LineMessage>> {
        self.lines_changed(
            &format!(
                "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                 WHERE sender ->> 'kind' = 'manager' AND sender ->> 'id' = $1 \
                 AND recipient ->> 'kind' = 'session' \
                 AND kind = 'tell' AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
            ),
            &[&boss],
        )
        .await
    }

    /// Withdraws one row the overseer said to a session, while it waits in
    /// the queue: put back from a hand-off, it never goes in. The row as it
    /// now is, or `None` when it had moved on.
    pub async fn line_withdraw_queued(&self, id: Uuid) -> Result<Option<LineMessage>> {
        Ok(self
            .lines_changed(
                &format!(
                    "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                     WHERE id = $1 AND sender ->> 'kind' = 'manager' AND kind = 'tell' \
                     AND delivery = 'queued' RETURNING {COLUMNS}"
                ),
                &[&id],
            )
            .await?
            .pop())
    }

    /// Withdraws the one message `id` a boss sent a session (a tell, or its
    /// answer to the session's question) while it is queued or held: it
    /// never goes in. An answer taken back puts its question back with the
    /// person, as `escalation` says. The message as it now is, and the
    /// question put back; `None` when it had already gone in (or isn't a
    /// boss's).
    pub async fn line_withdraw_one(
        &self,
        id: Uuid,
        escalation: &crate::line::Escalation,
    ) -> Result<Option<(LineMessage, Option<LineMessage>)>> {
        let listening = self.listening().await;
        let mut client = self.pool().get().await?;
        let mut tx = client.transaction().await?;
        let Some(row) = tx
            .query_opt(
                &format!(
                    "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                     WHERE id = $1 AND sender ->> 'kind' = 'manager' AND kind IN ('tell', 'answer') \
                     AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
                ),
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        let withdrawn = message(&row)?;
        let notices = notice_lines(
            &mut tx,
            listening.as_deref(),
            std::slice::from_ref(&withdrawn),
        )
        .await?;
        let mut reopened = None;
        if let (LineKind::Answer, Some(ask)) = (withdrawn.kind, withdrawn.in_reply_to) {
            reopened = tx
                .query_opt(
                    &format!(
                        "UPDATE line_messages SET asked = 'escalated', escalation = $2, updated_at = now() \
                         WHERE id = $1 AND kind = 'ask' AND asked = 'answered' RETURNING {COLUMNS}"
                    ),
                    &[&ask, &serde_json::to_value(escalation)?],
                )
                .await?
                .as_ref()
                .map(message)
                .transpose()?;
        }
        tx.commit().await?;
        committed(&notices).await;
        Ok(Some((withdrawn, reopened)))
    }

    /// Withdraws what phones sent sessions that waits and they may no longer
    /// send, and asks again each question an answer of theirs didn't reach,
    /// its item in the person's Needs you with it: every row changed.
    pub async fn line_withdraw_phones(&self) -> Result<Vec<LineMessage>> {
        let listening = self.listening().await;
        let mut client = self.pool().get().await?;
        let mut tx = client.transaction().await?;
        let mut changed = tx
            .query(
                &format!(
                    "UPDATE line_messages SET delivery = 'withdrawn', updated_at = now() \
                     WHERE via IS NOT NULL AND delivery IN ('queued', 'held') AND NOT {MAY_GO} \
                     RETURNING {COLUMNS}"
                ),
                &[],
            )
            .await?
            .iter()
            .map(message)
            .collect::<Result<Vec<_>>>()?;
        let asks: Vec<Uuid> = changed
            .iter()
            .filter(|m| m.kind == LineKind::Answer)
            .filter_map(|m| m.in_reply_to)
            .collect();
        if !asks.is_empty() {
            let reopened = tx
                .query(
                    &format!(
                        "UPDATE line_messages SET updated_at = now(), \
                         asked = CASE WHEN escalation IS NULL THEN 'open' ELSE 'escalated' END \
                         WHERE id = ANY($1) AND kind = 'ask' AND asked = 'answered' \
                         RETURNING {COLUMNS}"
                    ),
                    &[&asks],
                )
                .await?;
            for row in &reopened {
                changed.push(message(row)?);
            }
            tx.execute(
                &format!(
                    "{REOPEN} WHERE line_message = ANY($1) AND state = 'closed' \
                     AND closed_by = 'person' AND {ALONE}"
                ),
                &[&asks],
            )
            .await?;
        }
        let notices = notice_lines(&mut tx, listening.as_deref(), &changed).await?;
        tx.commit().await?;
        committed(&notices).await;
        Ok(changed)
    }

    /// Gives what waits for the session `from` (queued, or held while it
    /// isn't running) to `to`, whose work it now is. The rows as they now
    /// are; what Desk's plugin already took stays.
    pub async fn line_readdress(&self, from: &str, to: &Party) -> Result<Vec<LineMessage>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let moved = tx
            .query(
                &format!(
                    "UPDATE line_messages SET recipient = $2, updated_at = now() \
                     WHERE recipient ->> 'kind' = 'session' AND recipient ->> 'id' = $1 \
                     AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
                ),
                &[&from, &serde_json::to_value(to)?],
            )
            .await?
            .iter()
            .map(message)
            .collect::<Result<Vec<_>>>()?;
        // Another engine may act on what this one only read.
        for m in moved.iter().filter(|m| m.via.is_some()) {
            put_line_on(&*tx, m).await?;
        }
        tx.commit().await?;
        Ok(moved)
    }

    /// Everything waiting to go to a session, by session: what the pump
    /// starts from after a restart.
    pub async fn line_waiting(&self) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE recipient ->> 'kind' = 'session' \
                     AND delivery IN ('queued', 'handed', 'held') ORDER BY at, id"
                ),
                &[],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Hands a waiting row on: `Handed` to Desk's plugin, or `Delivered`.
    /// The row, when this caller moved it: another may have first, or it is
    /// a phone's that may not send it now.
    pub async fn line_take(&self, id: Uuid, to: Delivery) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(&take(), &[&id, &to.as_str()])
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// [`Self::line_take`], keeping with it that `given` goes into its
    /// session: from when it first did, for one going in again.
    pub async fn line_take_given(
        &self,
        id: Uuid,
        to: Delivery,
        given: &Given,
    ) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "WITH taken AS ({}), \
                     kept AS (INSERT INTO session_prompts \
                     (id, session, at, digest, giver, lead, tail) \
                     SELECT id, (recipient ->> 'id')::uuid, $3::timestamptz, $4::bytea, \
                     $5::text, $6::int, $7::int FROM taken \
                     ON CONFLICT (id) DO UPDATE SET session = EXCLUDED.session, \
                     digest = EXCLUDED.digest, giver = EXCLUDED.giver, \
                     lead = EXCLUDED.lead, tail = EXCLUDED.tail, heard_at = NULL) \
                     SELECT * FROM taken",
                    take()
                ),
                &[
                    &id,
                    &to.as_str(),
                    &given.at,
                    &given.digest,
                    &given.giver.as_str(),
                    &given.lead,
                    &given.tail,
                ],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The handed row is in its session, on the word of what took it (one
    /// that carries no marker to show it). `None` when it wasn't handed (a
    /// second copy that already ran).
    pub async fn line_ack(&self, id: Uuid) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET delivery = 'delivered', delivered_at = now(), \
                     updated_at = now() WHERE id = $1 AND delivery = 'handed' RETURNING {COLUMNS}"
                ),
                &[&id],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The row shown to be in its session (its marker came back in a
    /// prompt, or is in its transcript), whatever Desk's plugin says of
    /// it: still handed, put back in the queue since, or given up on. With
    /// what it was. `None` when it had gone already, or never will.
    pub async fn line_went_in(&self, id: Uuid) -> Result<Option<(LineMessage, Delivery)>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "WITH was AS (SELECT delivery AS was FROM line_messages WHERE id = $1 FOR UPDATE) \
                     UPDATE line_messages SET delivery = 'delivered', delivered_at = now(), \
                     updated_at = now() FROM was WHERE id = $1 \
                     AND delivery IN ('queued', 'handed', 'held', 'unreceived') \
                     RETURNING {COLUMNS}, was.was"
                ),
                &[&id],
            )
            .await?
            .map(|r| Ok((message(&r)?, Delivery::parse(r.try_get("was")?)?)))
            .transpose()
    }

    /// The rows handed to Desk's plugin before `before` that it hasn't said
    /// went in, oldest first.
    pub async fn line_handed_before(&self, before: DateTime<Utc>) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE delivery = 'handed' AND handed_at < $1 ORDER BY at, id"
                ),
                &[&before],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Gives up on the row handed before `before`, never shown to have gone
    /// in: an ask it is is withdrawn with it. `None` when it isn't handed
    /// from then.
    pub async fn line_unreceived(
        &self,
        id: Uuid,
        before: DateTime<Utc>,
    ) -> Result<Option<LineMessage>> {
        Ok(self
            .lines_changed(
                &format!(
                    "UPDATE line_messages SET delivery = 'unreceived', updated_at = now(), \
                     asked = CASE WHEN asked IN ('open', 'escalated', 'lapsed') \
                     THEN 'withdrawn' ELSE asked END \
                     WHERE id = $1 AND delivery = 'handed' AND handed_at < $2 RETURNING {COLUMNS}"
                ),
                &[&id, &before],
            )
            .await?
            .pop())
    }

    /// The rows given up on ([`crate::line::Delivery::Unreceived`]) since
    /// `since`, oldest first.
    pub async fn line_unreceived_since(&self, since: DateTime<Utc>) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE delivery = 'unreceived' \
                     AND updated_at >= $1 ORDER BY updated_at"
                ),
                &[&since],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Puts handed rows back in the queue: one the plugin dropped (`id`, no
    /// `before`), or those handed before `before` (a plugin that died
    /// between taking and submitting one): one handed again since is left
    /// as it is. One no prompt was seen of goes in anew: who gave it is
    /// kept again then.
    pub async fn line_requeue(
        &self,
        id: Option<Uuid>,
        before: Option<DateTime<Utc>>,
    ) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "WITH back AS (UPDATE line_messages \
                     SET delivery = 'queued', handed_at = NULL, updated_at = now() \
                     WHERE delivery = 'handed' AND ($1::uuid IS NULL OR id = $1) \
                     AND ($2::timestamptz IS NULL OR handed_at < $2) \
                     RETURNING {COLUMNS}), \
                     unkept AS (DELETE FROM session_prompts \
                     WHERE id IN (SELECT id FROM back) AND heard_at IS NULL) \
                     SELECT * FROM back"
                ),
                &[&id, &before],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// A session's thread: what it sent and what it was sent, newest
    /// first, before `before`.
    pub async fn line_thread(
        &self,
        session: Uuid,
        before: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        let id = session.to_string();
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE ((sender ->> 'kind' = 'session' AND sender ->> 'id' = $1) \
                     OR (recipient ->> 'kind' = 'session' AND recipient ->> 'id' = $1)) \
                     AND ($2::timestamptz IS NULL OR at < $2) \
                     ORDER BY at DESC, id DESC LIMIT $3"
                ),
                &[&id, &before, &limit],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Questions still waiting on an answer, and the ones their session
    /// went ahead without (still answerable): asked of `recipient` (a
    /// party's id) when given, else all.
    pub async fn line_open_asks(&self, recipient: Option<&str>) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE kind = 'ask' AND asked IN ('open', 'escalated', 'lapsed') \
                     AND ($1::text IS NULL OR recipient ->> 'id' = $1) ORDER BY at"
                ),
                &[&recipient],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Each question still open to a party whose id starts with `prefix`,
    /// by its id, that party's and the session's that asked it (none when
    /// no session did): no more of it read.
    pub async fn line_open_asks_to(
        &self,
        prefix: &str,
    ) -> Result<Vec<(Uuid, String, Option<Uuid>)>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT id, recipient ->> 'id' AS party, \
                 CASE WHEN sender ->> 'kind' = 'session' THEN sender ->> 'id' END AS asker \
                 FROM line_messages WHERE kind = 'ask' AND asked = 'open' \
                 AND left(recipient ->> 'id', length($1)) = $1 ORDER BY at",
                &[&prefix],
            )
            .await?
            .iter()
            .map(|r| {
                let asker: Option<String> = r.try_get("asker")?;
                Ok((
                    r.try_get("id")?,
                    r.try_get("party")?,
                    asker.and_then(|a| a.parse().ok()),
                ))
            })
            .collect()
    }

    /// The asker stopped waiting for the answer to `ask` and went on
    /// without it. With `on_you`, only a question waiting on the person
    /// moves (asked of them, or given to them); else any still open. One
    /// statement, so an answer or a dismissal that came first stands. The
    /// row as it now is, or `None` when it didn't move.
    pub async fn line_went_ahead(&self, ask: Uuid, on_you: bool) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        let which = match on_you {
            true => WAITS_ON_YOU,
            false => "asked IN ('open', 'escalated')",
        };
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET asked = 'lapsed', updated_at = now() \
                     WHERE id = $1 AND kind = 'ask' AND {which} RETURNING {COLUMNS}"
                ),
                &[&ask],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The questions sessions asked before `before` that still wait on the
    /// person: no `ask` call can be waiting on them any more.
    pub async fn line_stale_asks(&self, before: DateTime<Utc>) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE kind = 'ask' \
                     AND sender ->> 'kind' = 'session' AND at < $1 AND {WAITS_ON_YOU} ORDER BY at"
                ),
                &[&before],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Withdraws the question `ask` when it is still in one of the states
    /// `from`: one statement, so an answer, a dismissal or a lapse that
    /// came first stands. The row as it now is, or `None` when it didn't
    /// move.
    pub async fn line_withdraw_ask(
        &self,
        ask: Uuid,
        from: &[Asked],
    ) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        let from: Vec<&str> = from.iter().map(|a| a.as_str()).collect();
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET asked = 'withdrawn', updated_at = now() \
                     WHERE id = $1 AND kind = 'ask' AND asked = ANY($2) RETURNING {COLUMNS}"
                ),
                &[&ask, &from],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// Gives the question `ask` to the person with `escalation`, while it
    /// is still open (or already given): one statement, so an answer, a
    /// dismissal or a lapse that came first stands. The row as it now is,
    /// or `None` when it didn't move.
    pub async fn line_escalate_ask(
        &self,
        ask: Uuid,
        escalation: &crate::line::Escalation,
    ) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET asked = 'escalated', escalation = $2, updated_at = now() \
                     WHERE id = $1 AND kind = 'ask' AND asked IN ('open', 'escalated') \
                     RETURNING {COLUMNS}"
                ),
                &[&ask, &serde_json::to_value(escalation)?],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// Moves a row still waiting for its session between `queued` and
    /// `held`: one statement, so a row taken, withdrawn or edited meanwhile
    /// is left as it is. The row as it now is, or `None` when it didn't
    /// move.
    pub async fn line_set_waiting(&self, id: Uuid, to: Delivery) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET delivery = $2, updated_at = now() \
                     WHERE id = $1 AND delivery IN ('queued', 'held') AND delivery <> $2 \
                     RETURNING {COLUMNS}"
                ),
                &[&id, &to.as_str()],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// How many urgent orders (stand-downs aside) went to `session` since
    /// `since`: what [`crate::line::URGENT_PER_SESSION`] holds.
    pub async fn line_urgent_since(&self, session: &str, since: DateTime<Utc>) -> Result<i64> {
        let client = self.pool().get().await?;
        Ok(client
            .query_one(
                "SELECT count(*) FROM line_messages \
                 WHERE urgency = 'order' AND recipient ->> 'kind' = 'session' \
                 AND recipient ->> 'id' = $1 AND at > $2",
                &[&session, &since],
            )
            .await?
            .get(0))
    }

    /// Holds the sessions' reports `ids` their boss heard for the boss's
    /// next turn: waiting again, so a restart before that turn gathers
    /// them again. Those that moved, as they are now.
    pub async fn line_wait_for_boss(&self, ids: &[Uuid]) -> Result<Vec<LineMessage>> {
        self.move_reports(
            ids,
            "delivery = 'queued', delivered_at = NULL",
            Delivery::Delivered,
        )
        .await
    }

    /// The reports `ids` that waited for their boss's turn, taken by it:
    /// delivered. Those that moved, as they are now.
    pub async fn line_reports_taken(&self, ids: &[Uuid]) -> Result<Vec<LineMessage>> {
        self.move_reports(
            ids,
            "delivery = 'delivered', delivered_at = now()",
            Delivery::Queued,
        )
        .await
    }

    /// Sets `set` on the sessions' reports to their bosses among `ids`
    /// that are `from` now.
    async fn move_reports(
        &self,
        ids: &[Uuid],
        set: &str,
        from: Delivery,
    ) -> Result<Vec<LineMessage>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "UPDATE line_messages SET {set}, updated_at = now() \
                     WHERE id = ANY($1) AND delivery = $2 AND {BOSS_REPORT} RETURNING {COLUMNS}"
                ),
                &[&ids, &from.as_str()],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// The sessions' reports that wait for their boss's next turn, oldest
    /// first.
    pub async fn line_waiting_for_bosses(&self) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE delivery = 'queued' \
                     AND {BOSS_REPORT} ORDER BY at, id"
                ),
                &[],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Every urgent message still queued for a session, oldest first: what
    /// a restart before its steer was taken steers again.
    pub async fn line_urgent_queued(&self) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE urgency IS NOT NULL \
                     AND delivery = 'queued' AND recipient ->> 'kind' = 'session' ORDER BY at"
                ),
                &[],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// The urgent messages still queued for `session`, oldest first: what
    /// its running turn held, let go when the turn ends.
    pub async fn line_urgent_queued_to(&self, session: &str) -> Result<Vec<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE urgency IS NOT NULL \
                     AND delivery = 'queued' AND recipient ->> 'kind' = 'session' \
                     AND recipient ->> 'id' = $1 ORDER BY at"
                ),
                &[&session],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Puts a row delivered to `session` back in its queue, as it was
    /// before: one statement, so a row that moved on meanwhile is left as
    /// it is. It never went in, so who gave it isn't kept. The row as it now
    /// is, or `None` when it didn't move.
    pub async fn line_untake(&self, id: Uuid, session: &str) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "WITH back AS (UPDATE line_messages \
                     SET delivery = 'queued', delivered_at = NULL, updated_at = now() \
                     WHERE id = $1 AND delivery = 'delivered' \
                     AND recipient ->> 'kind' = 'session' AND recipient ->> 'id' = $2 \
                     RETURNING {COLUMNS}), \
                     unkept AS (DELETE FROM session_prompts WHERE id IN (SELECT id FROM back)) \
                     SELECT * FROM back"
                ),
                &[&id, &session],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// The person sets `ask` aside unanswered: one waiting on them, or one
    /// its session went ahead without. The row as it now is, or `None`
    /// when it wasn't theirs to set aside (answered first, among others).
    pub async fn line_dismiss(&self, ask: Uuid) -> Result<Option<LineMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE line_messages SET asked = 'dismissed', updated_at = now() \
                     WHERE id = $1 AND kind = 'ask' \
                     AND ({WAITS_ON_YOU} OR asked = 'lapsed') RETURNING {COLUMNS}"
                ),
                &[&ask],
            )
            .await?
            .as_ref()
            .map(message)
            .transpose()
    }

    /// Answers `ask` with `answer`, in one transaction: the first answer
    /// stands, a second is refused.
    pub async fn line_answer(
        &self,
        ask: Uuid,
        answer: &LineMessage,
    ) -> Result<Result<LineMessage, NotAnswered>> {
        let listening = self.listening().await;
        let mut client = self.pool().get().await?;
        let mut tx = client.transaction().await?;
        let Some(row) = tx
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages WHERE id = $1 AND kind = 'ask' FOR UPDATE"
                ),
                &[&ask],
            )
            .await?
        else {
            return Ok(Err(NotAnswered::NoSuchAsk));
        };
        let mut asked = message(&row)?;
        // One the session went ahead without is still answered: late.
        if !matches!(
            asked.asked,
            Some(Asked::Open | Asked::Escalated | Asked::Lapsed)
        ) {
            return Ok(Err(NotAnswered::Already));
        }
        put_line_on(&*tx, answer).await?;
        tx.execute(
            "UPDATE line_messages SET asked = 'answered', updated_at = now() WHERE id = $1",
            &[&ask],
        )
        .await?;
        notice_lines(&mut tx, listening.as_deref(), std::slice::from_ref(answer)).await?;
        tx.commit().await?;
        asked.asked = Some(Asked::Answered);
        Ok(Ok(asked))
    }

    /// The person changes (`Some`) or removes (`None`) a row of theirs that
    /// hasn't gone out: changed words are theirs, from the phone `via` or
    /// none. The row as it now is, or `None` once it was handed or delivered.
    pub async fn line_edit(
        &self,
        id: Uuid,
        text: Option<&str>,
        via: Option<Uuid>,
    ) -> Result<Option<LineMessage>> {
        let mut client = self.pool().get().await?;
        let Some(text) = text else {
            return client
                .query_opt(
                    &format!(
                        "DELETE FROM line_messages WHERE id = $1 AND sender ->> 'kind' = 'you' \
                         AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
                    ),
                    &[&id],
                )
                .await?
                .as_ref()
                .map(message)
                .transpose();
        };
        let tx = client.transaction().await?;
        let Some(row) = tx
            .query_opt(
                &format!(
                    "UPDATE line_messages SET text = $2, via = $3, words = NULL, updated_at = now() \
                     WHERE id = $1 AND sender ->> 'kind' = 'you' \
                     AND delivery IN ('queued', 'held') RETURNING {COLUMNS}"
                ),
                &[&id, &workforce_common::financial::masked_text(text), &via],
            )
            .await?
        else {
            return Ok(None);
        };
        let edited = message(&row)?;
        put_line_on(&*tx, &edited).await?;
        tx.commit().await?;
        Ok(Some(edited))
    }

    /// When each session last had a message for the person on its line,
    /// and last exchanged one with anyone else: what its thread is unread
    /// by.
    pub async fn line_latest(
        &self,
    ) -> Result<Vec<(Uuid, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT s.id, \
                   max(m.at) FILTER (WHERE m.recipient ->> 'kind' = 'you') AS for_you, \
                   max(m.at) FILTER (WHERE m.recipient ->> 'kind' <> 'you' \
                     AND m.sender ->> 'kind' <> 'you') AS new \
                 FROM line_messages m \
                 CROSS JOIN LATERAL (VALUES (m.sender), (m.recipient)) AS p(party) \
                 JOIN sessions s ON p.party ->> 'kind' = 'session' AND s.id::text = p.party ->> 'id' \
                 GROUP BY s.id",
                &[],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
            .collect()
    }

    /// What boss `from` sent any of `sessions` on its line that ended never
    /// to go in (refused, withdrawn or unreceived) at or after `since`,
    /// oldest first.
    pub async fn line_undelivered_from(
        &self,
        from: &str,
        sessions: &[Uuid],
        since: DateTime<Utc>,
    ) -> Result<Vec<LineMessage>> {
        let ids: Vec<String> = sessions.iter().map(Uuid::to_string).collect();
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM line_messages \
                     WHERE sender ->> 'kind' = 'manager' AND sender ->> 'id' = $1 \
                       AND recipient ->> 'kind' = 'session' AND recipient ->> 'id' = ANY($2) \
                       AND delivery IN ('refused', 'withdrawn', 'unreceived') \
                       AND updated_at >= $3 \
                     ORDER BY updated_at"
                ),
                &[&from, &ids, &since],
            )
            .await?
            .iter()
            .map(message)
            .collect()
    }

    /// Whether boss `from` (any boss, with none) ever sent `session` (any
    /// session, closed ones too, with none) a message on its line that says
    /// `words`, those that never went in aside (refused, withdrawn or
    /// unreceived): what it was told once stays told, whatever restarted
    /// since.
    pub async fn line_told(
        &self,
        from: Option<&str>,
        session: Option<Uuid>,
        words: &str,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM line_messages \
                 WHERE sender ->> 'kind' = 'manager' \
                   AND ($1::text IS NULL OR sender ->> 'id' = $1) \
                   AND recipient ->> 'kind' = 'session' \
                   AND ($2::text IS NULL OR recipient ->> 'id' = $2) \
                   AND delivery NOT IN ('refused', 'withdrawn', 'unreceived') \
                   AND strpos(text, $3) > 0)",
                &[&from, &session.map(|s| s.to_string()), &words],
            )
            .await?
            .try_get(0)?)
    }

    /// When boss `from` last sent each of `sessions` a message on its line
    /// after `since`: those it sent none have no row.
    pub async fn line_sent_by(
        &self,
        from: &str,
        sessions: &[Uuid],
        since: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, DateTime<Utc>)>> {
        let ids: Vec<String> = sessions.iter().map(Uuid::to_string).collect();
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT (recipient ->> 'id')::uuid, max(at) FROM line_messages \
                 WHERE sender ->> 'kind' = 'manager' AND sender ->> 'id' = $1 \
                   AND recipient ->> 'kind' = 'session' AND recipient ->> 'id' = ANY($2) \
                   AND at > $3 \
                 GROUP BY recipient ->> 'id'",
                &[&from, &ids, &since],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::store::DeskStore;

    fn ask(from: Party, to: Party) -> LineMessage {
        LineMessage::new(from, to, LineKind::Ask, "Which port?".into(), 1)
    }

    fn session_party(id: Uuid) -> Party {
        Party {
            kind: crate::crew::PartyKind::Session,
            id: id.to_string(),
            name: "acme-web".into(),
            engine: Some(crate::model::Engine::Claude),
            origin: None,
            turn: None,
        }
    }

    #[tokio::test]
    async fn a_report_its_boss_heard_waits_again_for_its_next_turn_until_taken() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let from = session_party(Uuid::new_v4());
            let heard = |to: Party| {
                let mut m =
                    LineMessage::new(from.clone(), to, LineKind::Tell, "Step 12 done.".into(), 1);
                m.delivery = Delivery::Delivered;
                m.delivered_at = Some(m.at);
                m
            };
            let m = heard(Party::manager("sarah", "Sarah"));
            let to_you = heard(Party::you());
            s.put_line(&m).await.unwrap();
            s.put_line(&to_you).await.unwrap();
            assert!(s.line_waiting_for_bosses().await.unwrap().is_empty());
            let ids = |moved: Vec<LineMessage>| moved.iter().map(|m| m.id).collect::<Vec<_>>();
            assert_eq!(
                ids(s.line_wait_for_boss(&[m.id, to_you.id]).await.unwrap()),
                [m.id],
                "only a report to a boss"
            );
            assert!(
                s.line_wait_for_boss(&[m.id]).await.unwrap().is_empty(),
                "once"
            );
            let waiting = s.line_waiting_for_bosses().await.unwrap();
            assert_eq!(waiting.iter().map(|w| w.id).collect::<Vec<_>>(), [m.id]);
            assert_eq!(waiting[0].delivered_at, None);
            assert_eq!(
                ids(s.line_reports_taken(&[m.id, to_you.id]).await.unwrap()),
                [m.id]
            );
            assert!(s.line_waiting_for_bosses().await.unwrap().is_empty());
            let taken = s.line_message(m.id).await.unwrap().unwrap();
            assert_eq!(taken.delivery, Delivery::Delivered);
            assert!(taken.delivered_at.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn a_row_is_handed_once_and_a_dropped_or_stale_one_comes_back() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let to = Uuid::new_v4();
            let m = ask(Party::you(), session_party(to));
            s.put_line(&m).await.unwrap();
            assert_eq!(s.line_inbox(&to.to_string()).await.unwrap().len(), 1);
            assert!(s.line_take(m.id, Delivery::Handed).await.unwrap().is_some());
            assert!(
                s.line_take(m.id, Delivery::Handed).await.unwrap().is_none(),
                "taken once"
            );
            let back = s.line_requeue(Some(m.id), None).await.unwrap();
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].delivery, Delivery::Queued);
            s.line_take(m.id, Delivery::Handed).await.unwrap().unwrap();
            assert!(s
                .line_requeue(None, Some(Utc::now() - chrono::Duration::minutes(2)))
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                s.line_requeue(None, Some(Utc::now() + chrono::Duration::seconds(1)))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            s.line_take(m.id, Delivery::Handed).await.unwrap().unwrap();
            assert_eq!(
                s.line_ack(m.id).await.unwrap().unwrap().delivery,
                Delivery::Delivered
            );
            assert!(
                s.line_ack(m.id).await.unwrap().is_none(),
                "a second copy changes nothing"
            );
            assert!(s.line_inbox(&to.to_string()).await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn the_questions_open_to_a_kind_of_party_are_said_with_who_asked_them() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let session = Uuid::new_v4();
            let asker = session_party(session);
            let home = ask(asker.clone(), Party::manager("home/desk", "Desk"));
            let mut given = ask(asker.clone(), Party::manager("home/desk", "Desk"));
            given.asked = Some(Asked::Escalated);
            let here = ask(asker, Party::manager("homer", "Homer"));
            let boss = ask(
                Party::manager("mia", "Mia"),
                Party::manager("home/desk", "Desk"),
            );
            for m in [&home, &given, &here, &boss] {
                s.put_line(m).await.unwrap();
            }
            let to = "home/desk".to_string();
            assert_eq!(
                s.line_open_asks_to("home/").await.unwrap(),
                [(home.id, to.clone(), Some(session)), (boss.id, to, None)]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_first_answer_stands() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let asker = session_party(Uuid::new_v4());
            let q = ask(asker.clone(), Party::you());
            s.put_line(&q).await.unwrap();
            let reply = |text: &str| {
                let mut a = LineMessage::new(
                    Party::you(),
                    asker.clone(),
                    LineKind::Answer,
                    text.into(),
                    1,
                );
                a.in_reply_to = Some(q.id);
                a
            };
            let asked = s.line_answer(q.id, &reply("5433")).await.unwrap().unwrap();
            assert_eq!(asked.asked, Some(Asked::Answered));
            assert_eq!(
                s.line_answer(q.id, &reply("5432")).await.unwrap(),
                Err(NotAnswered::Already)
            );
            assert_eq!(
                s.line_answer(Uuid::new_v4(), &reply("x")).await.unwrap(),
                Err(NotAnswered::NoSuchAsk)
            );
            assert!(s.line_open_asks(None).await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn an_answer_is_taken_over_an_earlier_word_that_answers_nothing() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let asker = session_party(Uuid::new_v4());
            let boss = Party::manager("sarah", "Sarah");
            let q = ask(asker.clone(), boss.clone());
            s.put_line(&q).await.unwrap();
            let said = |kind, text: &str, after: i64| {
                let mut m = LineMessage::new(boss.clone(), asker.clone(), kind, text.into(), 1);
                m.in_reply_to = Some(q.id);
                m.at = q.at + chrono::Duration::seconds(after);
                m
            };
            let wait = said(LineKind::Tell, "Wait.", 1);
            s.put_line(&wait).await.unwrap();
            let word = s.line_word_on(q.id).await.unwrap().unwrap();
            assert_eq!(word.id, wait.id, "with no answer yet");
            let answer = said(LineKind::Answer, "5433", 2);
            s.line_answer(q.id, &answer).await.unwrap().unwrap();
            let word = s.line_word_on(q.id).await.unwrap().unwrap();
            assert_eq!(word.id, answer.id);
        })
        .await;
    }

    #[tokio::test]
    async fn the_person_edits_or_removes_only_their_own_rows_and_only_until_they_go() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let session = session_party(Uuid::new_v4());
            let mine = LineMessage {
                words: Some(Giver::Agent),
                ..LineMessage::new(
                    Party::you(),
                    session.clone(),
                    LineKind::Tell,
                    "run the tests".into(),
                    0,
                )
            };
            s.put_line(&mine).await.unwrap();
            let theirs = LineMessage::new(
                session.clone(),
                Party::you(),
                LineKind::Tell,
                "done".into(),
                1,
            );
            s.put_line(&theirs).await.unwrap();
            let edited = s
                .line_edit(mine.id, Some("run the e2e tests"), None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (edited.text.as_str(), edited.words),
                ("run the e2e tests", None)
            );
            assert!(s
                .line_edit(theirs.id, Some("x"), None)
                .await
                .unwrap()
                .is_none());
            s.line_take(mine.id, Delivery::Handed)
                .await
                .unwrap()
                .unwrap();
            assert!(
                s.line_edit(mine.id, None, None).await.unwrap().is_none(),
                "on its way"
            );
            let thread = s
                .line_thread(session.id.parse().unwrap(), None, 10)
                .await
                .unwrap();
            assert_eq!(thread.len(), 2);
            assert_eq!(thread[0].id, theirs.id, "newest first");
        })
        .await;
    }

    #[tokio::test]
    async fn what_a_boss_sent_its_sessions_is_read_by_session_since_a_time() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let boss = Party::manager("boss-1", "Robin");
            let since = crate::crew::now();
            let sent = |to: Uuid, from: &Party| {
                LineMessage::new(
                    from.clone(),
                    session_party(to),
                    LineKind::Tell,
                    "go".into(),
                    1,
                )
            };
            let mut old = sent(a, &boss);
            old.at = since - chrono::Duration::minutes(5);
            s.put_line(&old).await.unwrap();
            let mut first = sent(a, &boss);
            first.at = since + chrono::Duration::seconds(1);
            s.put_line(&first).await.unwrap();
            let mut newest = sent(a, &boss);
            newest.at = since + chrono::Duration::seconds(2);
            s.put_line(&newest).await.unwrap();
            s.put_line(&sent(b, &Party::manager("boss-2", "Ann")))
                .await
                .unwrap();
            s.put_line(&sent(c, &boss)).await.unwrap();
            let mut got = s.line_sent_by("boss-1", &[a, b], since).await.unwrap();
            got.sort();
            assert_eq!(
                got.len(),
                1,
                "another boss's and an unasked session's aren't"
            );
            assert_eq!(got[0].0, a);
            assert_eq!(got[0].1.timestamp_micros(), newest.at.timestamp_micros());
        })
        .await;
    }

    #[tokio::test]
    async fn what_a_boss_sent_that_never_went_in_is_read_since_a_time_oldest_first() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let s = DeskStore::with_pool(pool).await.unwrap();
            let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let boss = Party::manager("home/desk", "Desk");
            let since = crate::crew::now();
            let sent = |to: Uuid, from: &Party, delivery: Delivery, after: i64| {
                let mut m = LineMessage::new(
                    from.clone(),
                    session_party(to),
                    LineKind::Tell,
                    "go".into(),
                    1,
                );
                m.delivery = delivery;
                m.updated_at = since + chrono::Duration::seconds(after);
                m
            };
            let withdrawn = sent(a, &boss, Delivery::Withdrawn, 2);
            let unreceived = sent(b, &boss, Delivery::Unreceived, 1);
            for m in [
                &withdrawn,
                &unreceived,
                &sent(a, &boss, Delivery::Delivered, 3),
                &sent(a, &boss, Delivery::Refused, -60),
                &sent(c, &boss, Delivery::Refused, 4),
                &sent(a, &Party::manager("home/sam", "Sam"), Delivery::Refused, 5),
            ] {
                s.put_line(m).await.unwrap();
            }
            let got: Vec<Uuid> = s
                .line_undelivered_from("home/desk", &[a, b], since)
                .await
                .unwrap()
                .iter()
                .map(|m| m.id)
                .collect();
            assert_eq!(
                got,
                [unreceived.id, withdrawn.id],
                "delivered, older, another session's and another boss's aren't"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn what_a_boss_told_a_session_is_found_by_its_words() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let boss = Party::manager("sarah", "Sarah");
            let session = |id: Uuid| Party {
                kind: crate::crew::PartyKind::Session,
                id: id.to_string(),
                ..boss.clone()
            };
            let (s, other) = (Uuid::new_v4(), Uuid::new_v4());
            let green = "CI on #7's head 1a2b3c4 is green";
            let mut m = LineMessage::new(
                boss.clone(),
                session(s),
                LineKind::Tell,
                format!("Desk checked GitHub: {green}. Carry on."),
                1,
            );
            for never in [Delivery::Refused, Delivery::Withdrawn, Delivery::Unreceived] {
                m.delivery = never;
                store.put_line(&m).await.unwrap();
                assert!(
                    !store
                        .line_told(Some("sarah"), Some(s), green)
                        .await
                        .unwrap(),
                    "never reached it: {never:?}"
                );
                assert!(!store.line_told(Some("sarah"), None, green).await.unwrap());
            }
            m.delivery = Delivery::Delivered;
            store.put_line(&m).await.unwrap();
            assert!(store
                .line_told(Some("sarah"), Some(s), green)
                .await
                .unwrap());
            assert!(store.line_told(Some("sarah"), None, green).await.unwrap());
            assert!(!store.line_told(Some("ada"), None, green).await.unwrap());
            assert!(store.line_told(None, None, green).await.unwrap());
            assert!(!store
                .line_told(Some("sarah"), Some(s), "CI on #7's head 1a2b3c4 is red")
                .await
                .unwrap());
            assert!(!store
                .line_told(Some("sarah"), Some(other), green)
                .await
                .unwrap());
            assert!(!store.line_told(Some("ada"), Some(s), green).await.unwrap());
        })
        .await;
    }
}
