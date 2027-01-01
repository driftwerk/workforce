//! The crew's tables in the `desk` schema: activity, suggestions, the extras
//! of the overseer's messages, and its check-ins.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use serde_json::Value;
use tokio_postgres::Row;

use crate::conversations::Speaker;
use crate::crew::{Event, Extras, Filter, Kind, Party, Suggestion, SuggestionState};
use crate::scope::{seen_sql, Seen};
use crate::store::DeskStore;

/// One of the overseer's unprompted turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckIn {
    pub id: String,
    pub at: DateTime<Utc>,
    pub agent_id: String,
    /// `wake`, `morning` or `evening`.
    pub kind: String,
    pub prompt: String,
    pub reply: Option<String>,
}

/// Whose history a page of Activity is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum History {
    /// A board's ticket's.
    Ticket(uuid::Uuid),
    /// A session's or an agent's, by its id: what it did, and what was
    /// done to it.
    Of(String),
}

fn party(v: Option<Value>) -> Result<Option<Party>> {
    v.filter(|v| !v.is_null())
        .map(serde_json::from_value)
        .transpose()
        .context("reading a party")
}

fn event(row: &Row) -> Result<Event> {
    let kind: String = row.try_get("kind")?;
    Ok(Event {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        kind: Kind::parse(&kind).ok_or_else(|| eyre::eyre!("unknown activity kind {kind:?}"))?,
        actor: party(Some(row.try_get("actor")?))?
            .ok_or_else(|| eyre::eyre!("an event without an actor"))?,
        subject: party(row.try_get("subject")?)?,
        text: row.try_get("text")?,
        reason: row.try_get("reason")?,
        suggestion_id: row.try_get("suggestion_id")?,
        approval_id: row.try_get("approval_id")?,
        hop: row.try_get("hop")?,
        detail: row.try_get("detail")?,
        place: row
            .try_get::<_, Option<Value>>("place")?
            .map(serde_json::from_value)
            .transpose()
            .context("reading an event's place")?,
        message: row.try_get("message")?,
        ticket: row.try_get("ticket")?,
        group: row.try_get("group_id")?,
    })
}

fn suggestion(row: &Row) -> Result<Suggestion> {
    Ok(Suggestion {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        text: row.try_get("text")?,
        action: row.try_get("action")?,
        state: SuggestionState::parse(row.try_get("state")?),
        subject: party(row.try_get("subject")?)?,
        agent_id: row.try_get("agent_id")?,
    })
}

fn check_in(row: &Row) -> Result<CheckIn> {
    Ok(CheckIn {
        id: row.try_get("id")?,
        at: row.try_get("at")?,
        agent_id: row.try_get("agent_id")?,
        kind: row.try_get("kind")?,
        prompt: row.try_get("prompt")?,
        reply: row.try_get("reply")?,
    })
}

const NEEDS_YOU: &str = "kind IN ('needs_you', 'question')";
const BY_MANAGER: &str = "actor ->> 'kind' = 'manager'";

impl DeskStore {
    pub async fn add_event(&self, e: &Event) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO activity (id, at, kind, actor, subject, text, reason, suggestion_id, \
                 approval_id, hop, detail, place, message, ticket, group_id) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) \
                 ON CONFLICT (id) DO NOTHING",
                &[
                    &e.id,
                    &e.at,
                    &e.kind.as_str(),
                    &serde_json::to_value(&e.actor)?,
                    &e.subject.as_ref().map(serde_json::to_value).transpose()?,
                    &e.text,
                    &e.reason,
                    &e.suggestion_id,
                    &e.approval_id,
                    &e.hop,
                    &e.detail,
                    &e.place.as_ref().map(serde_json::to_value).transpose()?,
                    &e.message,
                    &e.ticket,
                    &e.group,
                ],
            )
            .await
            .context("recording activity")?;
        Ok(())
    }

    /// Up to `limit` events of `filter`, newest first, from before the
    /// event `before`; and whether more remain.
    pub async fn events(
        &self,
        filter: Filter,
        before: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<Event>, bool)> {
        let client = self.pool().get().await?;
        let mut clauses = vec![];
        match filter {
            Filter::All => {}
            Filter::NeedsYou => clauses.push(NEEDS_YOU.to_string()),
            Filter::Manager => clauses.push(BY_MANAGER.to_string()),
        }
        let cursor = match before {
            Some(id) => {
                let Some(row) = client
                    .query_opt("SELECT at FROM activity WHERE id = $1", &[&id])
                    .await?
                else {
                    return Ok((vec![], false));
                };
                Some((row.try_get::<_, DateTime<Utc>>("at")?, id.to_string()))
            }
            None => None,
        };
        if cursor.is_some() {
            clauses.push("(at, id) < ($2, $3)".into());
        }
        let wher = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!("SELECT * FROM activity {wher} ORDER BY at DESC, id DESC LIMIT $1");
        let take = limit + 1;
        let rows = match &cursor {
            Some((at, id)) => client.query(&sql, &[&take, at, id]).await?,
            None => client.query(&sql, &[&take]).await?,
        };
        let mut events = rows.iter().map(event).collect::<Result<Vec<_>>>()?;
        let more = events.len() as i64 > limit;
        events.truncate(limit as usize);
        Ok((events, more))
    }

    /// A page of `of`'s history, newest first, from before the event
    /// `before`; and whether more remain.
    pub async fn history(
        &self,
        of: &History,
        before: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<Event>, bool)> {
        let client = self.pool().get().await?;
        let (wher, key): (&str, String) = match of {
            History::Ticket(id) => ("ticket = $1::text::uuid", id.to_string()),
            History::Of(id) => ("(subject ->> 'id' = $1 OR actor ->> 'id' = $1)", id.clone()),
        };
        let take = limit + 1;
        let rows = match before {
            Some(before) => {
                let Some(row) = client
                    .query_opt("SELECT at FROM activity WHERE id = $1", &[&before])
                    .await?
                else {
                    return Ok((vec![], false));
                };
                let at: DateTime<Utc> = row.try_get("at")?;
                client
                    .query(
                        &format!(
                            "SELECT * FROM activity WHERE {wher} AND (at, id) < ($3, $4) \
                             ORDER BY at DESC, id DESC LIMIT $2"
                        ),
                        &[&key, &take, &at, &before],
                    )
                    .await?
            }
            None => {
                client
                    .query(
                        &format!(
                            "SELECT * FROM activity WHERE {wher} ORDER BY at DESC, id DESC LIMIT $2"
                        ),
                        &[&key, &take],
                    )
                    .await?
            }
        };
        let mut events = rows.iter().map(event).collect::<Result<Vec<_>>>()?;
        let more = events.len() as i64 > limit;
        events.truncate(limit as usize);
        Ok((events, more))
    }

    /// Events since `since`, oldest first, about the subjects in `ids` (all
    /// when empty), at most `limit`; with `seen`, only those an overseer of
    /// that scope sees, by the group each was recorded in.
    pub async fn events_since(
        &self,
        since: DateTime<Utc>,
        ids: &[String],
        limit: i64,
        seen: Option<&Seen>,
    ) -> Result<Vec<Event>> {
        let client = self.pool().get().await?;
        let p = seen.map(Seen::params).unwrap_or_default();
        let sql = format!(
            "SELECT * FROM (SELECT * FROM activity WHERE at >= $1 \
             AND (cardinality($2::text[]) = 0 OR subject ->> 'id' = ANY($2)) \
             AND ($8::bool OR {}) \
             ORDER BY at DESC, id DESC LIMIT $3) recent ORDER BY at, id",
            seen_sql("group_id", "at", 4)
        );
        let rows = client
            .query(
                &sql,
                &[
                    &since,
                    &ids,
                    &limit,
                    &p.group,
                    &p.open,
                    &p.groups,
                    &p.since,
                    &seen.is_none(),
                ],
            )
            .await?;
        rows.iter().map(event).collect()
    }

    /// The first `limit` events about the subjects in `ids` from `since` on,
    /// oldest first, but those in `skip`: a reader that skips what it read
    /// misses none and reads none twice, however many share a time.
    pub async fn events_from(
        &self,
        since: DateTime<Utc>,
        skip: &[String],
        ids: &[String],
        limit: i64,
    ) -> Result<Vec<Event>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT * FROM activity WHERE subject ->> 'id' = ANY($2) \
                 AND at >= $1 AND NOT (id = ANY($4)) ORDER BY at, id LIMIT $3",
                &[&since, &ids, &limit, &skip],
            )
            .await?;
        rows.iter().map(event).collect()
    }

    /// The events of the subjects in `ids` that can be open needs, oldest
    /// first: the "Needs you" of each request in `approvals`, and each
    /// subject's latest question, however old.
    pub async fn need_events(&self, ids: &[String], approvals: &[String]) -> Result<Vec<Event>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT * FROM ( \
                   SELECT * FROM activity WHERE kind = 'needs_you' \
                     AND subject ->> 'id' = ANY($1) AND approval_id = ANY($2) \
                   UNION ALL \
                   SELECT * FROM (SELECT DISTINCT ON (subject ->> 'kind', subject ->> 'id') * \
                     FROM activity WHERE kind = 'question' AND subject ->> 'id' = ANY($1) \
                     ORDER BY subject ->> 'kind', subject ->> 'id', at DESC, id DESC) latest \
                 ) open ORDER BY at, id",
                &[&ids, &approvals],
            )
            .await?;
        rows.iter().map(event).collect()
    }

    /// Each agent's latest event of its own about a turn.
    pub async fn latest_turn_events(&self) -> Result<HashMap<String, Event>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT DISTINCT ON (subject ->> 'id') * FROM activity \
                 WHERE subject ->> 'kind' = 'agent' AND actor ->> 'kind' = 'agent' \
                 AND kind IN ('started', 'finished', 'question', 'failed', 'limit') \
                 ORDER BY subject ->> 'id', at DESC, id DESC",
                &[],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let e = event(r)?;
                Ok((
                    e.subject.as_ref().map(|s| s.id.clone()).unwrap_or_default(),
                    e,
                ))
            })
            .collect()
    }

    pub async fn put_suggestion(&self, s: &Suggestion) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO suggestions (id, at, agent_id, text, action, state, subject, updated_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,now()) ON CONFLICT (id) DO UPDATE SET state = $6, \
                 updated_at = now()",
                &[
                    &s.id,
                    &s.at,
                    &s.agent_id,
                    &s.text,
                    &s.action,
                    &s.state.as_str(),
                    &s.subject.as_ref().map(serde_json::to_value).transpose()?,
                ],
            )
            .await
            .context("saving a suggestion")?;
        Ok(())
    }

    /// Dismisses suggestion `id` only while it is still open: whether it
    /// was. An answer the person gave meanwhile stands.
    pub async fn suggestion_dismiss_open(&self, id: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE suggestions SET state = 'dismissed', updated_at = now() \
                 WHERE id = $1 AND state = 'open'",
                &[&id],
            )
            .await
            .context("dismissing a suggestion")?;
        Ok(n == 1)
    }

    /// Dismisses every open suggestion to interrupt for a stand-down not
    /// read in time ([`crate::line::STAND_DOWN_KEY`]): those a Desk before
    /// this one made, bound to turns of runs that are over. Those it
    /// dismissed.
    pub async fn suggestions_stand_down_dismiss(&self) -> Result<Vec<Suggestion>> {
        let client = self.pool().get().await?;
        client
            .query(
                "UPDATE suggestions SET state = 'dismissed', updated_at = now() \
                 WHERE state = 'open' AND action ->> 'tool' = 'crew.interrupt' \
                 AND action -> 'input' -> $1::text IS NOT NULL RETURNING *",
                &[&crate::line::STAND_DOWN_KEY],
            )
            .await
            .context("dismissing a restart's stand-down suggestions")?
            .iter()
            .map(suggestion)
            .collect()
    }

    /// Dismisses every open card to use `tool` on `session`: what it
    /// suggested was done another way. Those it dismissed.
    pub async fn suggestions_of_session_dismiss(
        &self,
        tool: &str,
        session: uuid::Uuid,
    ) -> Result<Vec<Suggestion>> {
        let client = self.pool().get().await?;
        client
            .query(
                "UPDATE suggestions SET state = 'dismissed', updated_at = now() \
                 WHERE state = 'open' AND action ->> 'tool' = $1 \
                 AND action -> 'input' ->> 'session_id' = $2 RETURNING *",
                &[&tool, &session.to_string()],
            )
            .await
            .context("dismissing a session's cards")?
            .iter()
            .map(suggestion)
            .collect()
    }

    pub async fn suggestion(&self, id: &str) -> Result<Option<Suggestion>> {
        let client = self.pool().get().await?;
        client
            .query_opt("SELECT * FROM suggestions WHERE id = $1", &[&id])
            .await?
            .as_ref()
            .map(suggestion)
            .transpose()
    }

    /// The latest suggestions, newest first.
    pub async fn suggestions(&self, limit: i64) -> Result<Vec<Suggestion>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT * FROM suggestions ORDER BY at DESC, id DESC LIMIT $1",
                &[&limit],
            )
            .await?;
        rows.iter().map(suggestion).collect()
    }

    /// Every suggestion `agent_id` made to use `tool`, newest first.
    pub async fn suggestions_for(&self, agent_id: &str, tool: &str) -> Result<Vec<Suggestion>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT * FROM suggestions WHERE agent_id = $1 AND action ->> 'tool' = $2 \
                 ORDER BY at DESC, id DESC",
                &[&agent_id, &tool],
            )
            .await?;
        rows.iter().map(suggestion).collect()
    }

    /// How many of `agent_id`'s suggestions to use `tool` are still open.
    pub async fn open_suggestions(&self, agent_id: &str, tool: &str) -> Result<i64> {
        let client = self.pool().get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM suggestions WHERE agent_id = $1 AND state = 'open' \
                 AND action ->> 'tool' = $2",
                &[&agent_id, &tool],
            )
            .await?;
        Ok(row.get(0))
    }

    /// How many of `agent_id`'s suggestions to start a session are still
    /// open: a start of its own, or a ticket handed to a session started
    /// for it.
    pub async fn open_start_suggestions(&self, agent_id: &str) -> Result<i64> {
        let client = self.pool().get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM suggestions WHERE agent_id = $1 AND state = 'open' \
                 AND (action ->> 'tool' = 'crew.start_session' \
                  OR (action ->> 'tool' = 'crew.assign_ticket' \
                      AND (action #> '{input,to,newSession}' IS NOT NULL \
                           OR action #> '{input,to,new_session}' IS NOT NULL)))",
                &[&agent_id],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Suggestions `agent_id` made since `since`, oldest first.
    pub async fn suggestions_since(
        &self,
        agent_id: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<Suggestion>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT * FROM suggestions WHERE agent_id = $1 AND at >= $2 ORDER BY at, id",
                &[&agent_id, &since],
            )
            .await?;
        rows.iter().map(suggestion).collect()
    }

    pub async fn put_extras(
        &self,
        message_id: &str,
        agent_id: &str,
        extras: &Extras,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO message_extras (message_id, agent_id, extras, at) VALUES ($1,$2,$3,now()) \
                 ON CONFLICT (message_id) DO UPDATE SET extras = $3",
                &[&message_id, &agent_id, &serde_json::to_value(extras)?],
            )
            .await
            .context("saving a message's extras")?;
        Ok(())
    }

    /// The extras of whichever of `ids` have some.
    pub async fn extras(&self, ids: &[String]) -> Result<HashMap<String, Extras>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT message_id, extras FROM message_extras WHERE message_id = ANY($1)",
                &[&ids],
            )
            .await?;
        let mut out: HashMap<String, Extras> = rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("message_id")?,
                    serde_json::from_value(r.try_get("extras")?)?,
                ))
            })
            .collect::<Result<_>>()?;
        // Not held while the cards' rows are read on others: as many page
        // reads at once as the pool has connections would each wait for
        // another's.
        drop(client);
        self.decisions_now(&mut out).await;
        self.items_now(&mut out).await;
        self.forms_now(&mut out).await;
        Ok(out)
    }

    /// The items' cards in `extras` with their forms as they are now: the
    /// questions as last asked, a plain ask asked again as a form too, each
    /// with the person's answer once given. Kept as posted when the items
    /// can't be read.
    async fn forms_now(&self, extras: &mut HashMap<String, Extras>) {
        let ids: Vec<uuid::Uuid> = extras
            .values()
            .filter_map(|e| e.item.as_ref())
            .filter_map(|i| i.item_id.parse().ok())
            .collect();
        if ids.is_empty() {
            return;
        }
        let items = match self.open_items_of(&ids).await {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(error = %e, "a form's questions couldn't be read for how they stand");
                return;
            }
        };
        let forms: HashMap<String, Vec<crate::questions::Question>> =
            items.iter().map(|i| (i.id.to_string(), i.form())).collect();
        for i in extras.values_mut().filter_map(|e| e.item.as_mut()) {
            if let Some(form) = forms.get(&i.item_id) {
                i.questions = form.clone();
            }
        }
    }

    /// What an update says waits on the person (`needsYou`, the brief's
    /// "for you"), as its items are now: one settled in its session since
    /// says so (`settledBy`). Kept as posted when the items can't be read.
    async fn items_now(&self, extras: &mut HashMap<String, Extras>) {
        use crate::update::BriefKind;
        let ids: Vec<uuid::Uuid> = extras
            .values()
            .filter_map(|e| e.update.as_ref())
            .flat_map(|u| {
                u.needs_you.iter().map(|n| n.item_id.as_str()).chain(
                    u.brief
                        .iter()
                        .flat_map(|g| &g.items)
                        .filter(|i| i.kind == BriefKind::ForYou)
                        .map(|i| i.id.as_str()),
                )
            })
            .filter_map(|id| id.parse().ok())
            .collect();
        if ids.is_empty() {
            return;
        }
        let items = match self.open_items_of(&ids).await {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(error = %e, "an update's items couldn't be read for how they stand");
                return;
            }
        };
        let settled: HashMap<String, crate::update::SettledBy> = items
            .iter()
            .filter_map(|i| crate::open_item::settled_by(i).map(|s| (i.id.to_string(), s)))
            .collect();
        for u in extras.values_mut().filter_map(|e| e.update.as_mut()) {
            for n in u.needs_you.iter_mut() {
                n.settled_by = settled.get(&n.item_id).copied();
            }
            for i in u.brief.iter_mut().flat_map(|g| g.items.iter_mut()) {
                if i.kind == BriefKind::ForYou {
                    i.settled_by = settled.get(&i.id).copied();
                }
            }
        }
    }

    /// The decision lines in `extras` as their rows are now: undone ones
    /// with no button, a line message's as its delivery now is. Kept as
    /// posted when the rows can't be read.
    async fn decisions_now(&self, extras: &mut HashMap<String, Extras>) {
        let ids: Vec<uuid::Uuid> = extras
            .values()
            .flat_map(|e| {
                e.decisions
                    .iter()
                    .chain(e.update.iter().flat_map(|u| u.decisions.iter()))
            })
            .filter_map(|l| l.id.parse().ok())
            .collect();
        if ids.is_empty() {
            return;
        }
        let rows = match self.decisions_of(&ids).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "decisions couldn't be read for their lines");
                return;
            }
        };
        let mut delivery = HashMap::new();
        for d in &rows {
            if let Some(crate::decision::UndoPlan::Line { message, .. }) = d.plan() {
                if let Ok(Some(m)) = self.line_message(message).await {
                    delivery.insert(d.id, m.delivery);
                }
            }
        }
        for e in extras.values_mut() {
            for l in e.decisions.iter_mut() {
                if let Some(d) = rows.iter().find(|d| d.id.to_string() == l.id) {
                    *l = d.line_now(delivery.get(&d.id).copied());
                }
            }
            // An update's lines keep the composer's words; one kept before
            // the layout takes the row's.
            for l in e.update.iter_mut().flat_map(|u| u.decisions.iter_mut()) {
                if let Some(d) = rows.iter().find(|d| d.id.to_string() == l.id) {
                    l.laid_out_from(d);
                }
            }
            // The brief's lines of what it did: their undo as their rows'
            // now (none once undone).
            for u in e.update.iter_mut() {
                for i in u.brief.iter_mut().flat_map(|g| g.items.iter_mut()) {
                    if i.kind != crate::update::BriefKind::Done {
                        continue;
                    }
                    if let Some(d) = rows.iter().find(|d| d.id.to_string() == i.id) {
                        i.undo = d.line_now(delivery.get(&d.id).copied()).undo;
                    }
                }
            }
        }
    }

    /// Keeps who said the DM message `message_id`, when its role doesn't.
    pub async fn put_author(
        &self,
        message_id: &str,
        agent_id: &str,
        author: &Speaker,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO message_authors (message_id, agent_id, author, at) VALUES ($1,$2,$3,now()) \
                 ON CONFLICT (message_id) DO UPDATE SET author = $3",
                &[&message_id, &agent_id, &serde_json::to_value(author)?],
            )
            .await
            .context("saving a message's author")?;
        Ok(())
    }

    /// The authors kept for whichever of `ids` have one.
    pub async fn authors(&self, ids: &[String]) -> Result<HashMap<String, Speaker>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT message_id, author FROM message_authors WHERE message_id = ANY($1)",
                &[&ids],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    r.try_get("message_id")?,
                    serde_json::from_value(r.try_get("author")?)?,
                ))
            })
            .collect()
    }

    pub async fn put_check_in(&self, c: &CheckIn) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO check_ins (id, at, agent_id, kind, prompt, reply) VALUES ($1,$2,$3,$4,$5,$6) \
                 ON CONFLICT (id) DO UPDATE SET reply = $6",
                &[&c.id, &c.at, &c.agent_id, &c.kind, &c.prompt, &c.reply],
            )
            .await
            .context("saving a check-in")?;
        Ok(())
    }

    /// The latest check-in of `agent_id` with a reply.
    pub async fn latest_check_in(&self, agent_id: &str) -> Result<Option<CheckIn>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT * FROM check_ins WHERE agent_id = $1 AND reply IS NOT NULL \
                 ORDER BY at DESC, id DESC LIMIT 1",
                &[&agent_id],
            )
            .await?
            .as_ref()
            .map(check_in)
            .transpose()
    }

    /// The latest check-in of `agent_id` since `since` with a reply whose
    /// prompt carries `marker`.
    pub async fn answered_check_in(
        &self,
        agent_id: &str,
        marker: &str,
        since: DateTime<Utc>,
    ) -> Result<Option<CheckIn>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT * FROM check_ins WHERE agent_id = $1 AND at >= $3 AND reply IS NOT NULL \
                 AND position($2 in prompt) > 0 ORDER BY at DESC, id DESC LIMIT 1",
                &[&agent_id, &marker, &since],
            )
            .await?
            .as_ref()
            .map(check_in)
            .transpose()
    }

    /// How many wake-ups (not summaries) the overseer `agent_id` has had
    /// since `since`: each overseer's are its own to spend.
    pub async fn wake_ups_since(&self, agent_id: &str, since: DateTime<Utc>) -> Result<i64> {
        let client = self.pool().get().await?;
        let row = client
            .query_one(
                "SELECT count(*) AS n FROM check_ins \
                 WHERE kind = 'wake' AND agent_id = $1 AND at >= $2",
                &[&agent_id, &since],
            )
            .await?;
        Ok(row.try_get("n")?)
    }

    /// When each of `agent_id`'s wake-ups since `since` was, earliest first:
    /// its check-ins on what happened, and at Act fully its notices turns
    /// (one ceiling for both, the stop against a runaway loop).
    pub async fn wakes_since(
        &self,
        agent_id: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<DateTime<Utc>>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT at FROM check_ins WHERE kind IN ('wake', 'notices') AND agent_id = $1 AND at >= $2 \
                 ORDER BY at",
                &[&agent_id, &since],
            )
            .await?;
        rows.iter()
            .map(|r| r.try_get("at").map_err(Into::into))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::{Party, Suggestion};
    use crate::store::build_pool;
    use workforce_postgres::test_support::with_test_pool;

    /// An event's place in Desk and its message are kept; one written
    /// before Activity kept them reads with neither.
    #[tokio::test]
    async fn an_events_place_and_message_round_trip() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let allan = Party::agent("dw/allan", "allan");
            let room = uuid::Uuid::new_v4();
            let message = uuid::Uuid::new_v4();
            let placed = Event::new(Kind::Replied, allan.clone(), Some(allan.clone()), "replied")
                .at_place(
                    Some(crate::floor::Place::Room { room, thread: None }),
                    Some(message),
                );
            let plain = Event::new(Kind::Finished, allan.clone(), Some(allan), "finished");
            store.add_event(&placed).await.unwrap();
            store.add_event(&plain).await.unwrap();
            let client = store.pool().get().await.unwrap();
            let read = |id: String| {
                let client = &client;
                async move {
                    event(
                        &client
                            .query_one("SELECT * FROM activity WHERE id = $1", &[&id])
                            .await
                            .unwrap(),
                    )
                    .unwrap()
                }
            };
            let back = read(placed.id.clone()).await;
            assert_eq!(
                (back.place, back.message),
                (placed.place.clone(), Some(message))
            );
            let back = read(plain.id.clone()).await;
            assert_eq!((back.place, back.message), (None, None));
            assert_eq!(
                serde_json::to_value(&placed).unwrap()["place"],
                serde_json::json!({ "kind": "room", "room": room, "thread": null })
            );
        })
        .await;
    }

    /// A reader that skips what it read misses none and reads none twice:
    /// the oldest come first, however many share a time.
    #[tokio::test]
    async fn events_from_a_time_on_are_the_oldest_and_none_skipped_is_read_again() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let (scout, other) = (
                Party::agent("scout", "Scout"),
                Party::agent("other", "Other"),
            );
            let from = Utc::now() - chrono::Duration::minutes(1);
            for (i, subject) in [&scout, &scout, &other, &scout, &scout]
                .into_iter()
                .enumerate()
            {
                let mut e = Event::new(
                    Kind::Nudged,
                    scout.clone(),
                    Some(subject.clone()),
                    format!("event {i}"),
                );
                // Events 0 to 2 share a time.
                e.at = from + chrono::Duration::seconds(i.saturating_sub(2) as i64);
                store.add_event(&e).await.unwrap();
            }
            let ids = ["scout".to_string()];
            let texts = |es: &[Event]| es.iter().map(|e| e.text.clone()).collect::<Vec<_>>();
            let first = store.events_from(from, &[], &ids, 1).await.unwrap();
            assert_eq!(first.len(), 1);
            let mut skip: Vec<String> = first.iter().map(|e| e.id.clone()).collect();
            let next = store.events_from(from, &skip, &ids, 3).await.unwrap();
            let mut read = texts(&first);
            read.extend(texts(&next));
            read.sort();
            assert_eq!(
                read,
                ["event 0", "event 1", "event 3", "event 4"],
                "each once"
            );
            skip.extend(next.iter().map(|e| e.id.clone()));
            assert!(store
                .events_from(from, &skip, &ids, 3)
                .await
                .unwrap()
                .is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn activity_pages_newest_first_by_filter_and_cursor() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let scout = Party::agent("scout", "Scout");
            let mut made = vec![];
            for (i, kind) in [Kind::Started, Kind::Question, Kind::Nudged, Kind::Finished]
                .into_iter()
                .enumerate()
            {
                let actor = if kind == Kind::Nudged {
                    Party::manager("desk", "Desk")
                } else {
                    scout.clone()
                };
                let mut e = Event::new(kind, actor, Some(scout.clone()), format!("event {i}"));
                e.at += chrono::Duration::seconds(i as i64);
                store.add_event(&e).await.unwrap();
                made.push(e);
            }
            let (all, more) = store.events(Filter::All, None, 3).await.unwrap();
            assert_eq!(
                all.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
                ["event 3", "event 2", "event 1"]
            );
            assert!(more);
            let (rest, more) = store
                .events(Filter::All, Some(&all[2].id), 3)
                .await
                .unwrap();
            assert_eq!(rest, vec![made[0].clone()]);
            assert!(!more);
            let (needs, _) = store.events(Filter::NeedsYou, None, 10).await.unwrap();
            assert_eq!(needs.len(), 1);
            assert_eq!(needs[0].kind, Kind::Question);
            let (by, _) = store.events(Filter::Manager, None, 10).await.unwrap();
            assert_eq!(by[0].kind, Kind::Nudged);
            let latest = store.latest_turn_events().await.unwrap();
            assert_eq!(latest["scout"].kind, Kind::Finished);
        })
        .await;
    }

    #[tokio::test]
    async fn what_can_need_you_is_found_however_much_came_after() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let scout = Party::agent("scout", "Scout");
            let other = Party::agent("other", "Other");
            let mut at = Utc::now() - chrono::Duration::days(3);
            let mut add = |p: &Party, kind, text: &str, approval: Option<&str>| {
                at += chrono::Duration::seconds(1);
                let mut e = Event::new(kind, p.clone(), Some(p.clone()), text);
                e.at = at;
                e.approval_id = approval.map(str::to_string);
                e
            };
            let events = [
                add(&scout, Kind::Question, "asked “A?”", None),
                add(&scout, Kind::NeedsYou, "wants to run ls", Some("a1")),
                add(&scout, Kind::NeedsYou, "wants to run rm", Some("a2")),
                add(&scout, Kind::Question, "asked “B?”", None),
                add(&other, Kind::Question, "asked “C?”", None),
            ];
            for e in &events {
                store.add_event(e).await.unwrap();
            }
            for i in 0..50 {
                store
                    .add_event(&add(
                        &scout,
                        Kind::Working,
                        &format!("is running {i}"),
                        None,
                    ))
                    .await
                    .unwrap();
            }
            let found = store
                .need_events(&["scout".to_string()], &["a1".to_string()])
                .await
                .unwrap();
            assert_eq!(
                found.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
                ["wants to run ls", "asked “B?”"]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn suggestions_extras_authors_and_check_ins_round_trip() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let mut s = Suggestion {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                text: "Restart it".into(),
                action: serde_json::json!({"tool": "crew.restart"}),
                state: SuggestionState::Open,
                subject: Some(Party::agent("scout", "Scout")),
                agent_id: "desk".into(),
            };
            store.put_suggestion(&s).await.unwrap();
            s.state = SuggestionState::Done;
            store.put_suggestion(&s).await.unwrap();
            assert_eq!(store.suggestion(&s.id).await.unwrap(), Some(s.clone()));
            assert_eq!(store.suggestions(10).await.unwrap().len(), 1);

            let extras = Extras {
                suggestions: vec![crate::crew::MentionedSuggestion {
                    id: s.id.clone(),
                    text: s.text.clone(),
                    state: SuggestionState::Open,
                }],
                ..Default::default()
            };
            store.put_extras("m1", "desk", &extras).await.unwrap();
            let got = store
                .extras(&["m1".to_string(), "m2".to_string()])
                .await
                .unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got["m1"], extras);

            store
                .put_author("m3", "scout", &Speaker::overseer("desk", "Atlas"))
                .await
                .unwrap();
            store
                .put_author("m4", "scout", &Speaker::you())
                .await
                .unwrap();
            let authors = store
                .authors(&["m3".to_string(), "m4".to_string(), "m5".to_string()])
                .await
                .unwrap();
            assert_eq!(authors.len(), 2);
            assert_eq!(authors["m3"], Speaker::overseer("desk", "Atlas"));
            assert_eq!(authors["m4"], Speaker::you());

            let mut c = CheckIn {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                agent_id: "desk".into(),
                kind: "wake".into(),
                prompt: "what happened".into(),
                reply: None,
            };
            store.put_check_in(&c).await.unwrap();
            assert_eq!(store.latest_check_in("desk").await.unwrap(), None);
            c.reply = Some("All quiet.".into());
            store.put_check_in(&c).await.unwrap();
            assert_eq!(
                store.latest_check_in("desk").await.unwrap(),
                Some(c.clone())
            );
            let before = c.at - chrono::Duration::seconds(1);
            assert_eq!(
                store
                    .answered_check_in("desk", "happened", before)
                    .await
                    .unwrap(),
                Some(c.clone())
            );
            assert_eq!(
                store
                    .answered_check_in("desk", "update 1", before)
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                store
                    .answered_check_in("desk", "happened", c.at + chrono::Duration::seconds(1))
                    .await
                    .unwrap(),
                None,
                "only since the update was written"
            );
            let hour_ago = Utc::now() - chrono::Duration::hours(1);
            assert_eq!(store.wake_ups_since("desk", hour_ago).await.unwrap(), 1);
            assert_eq!(
                store.wake_ups_since("sarah", hour_ago).await.unwrap(),
                0,
                "each overseer's check-ins are its own"
            );
            assert!(store
                .wakes_since("sarah", hour_ago)
                .await
                .unwrap()
                .is_empty());
            assert_eq!(store.wakes_since("desk", hour_ago).await.unwrap(), [c.at]);
            // A notices turn at Act fully counts against the same ceiling.
            let n = CheckIn {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                kind: "notices".into(),
                ..c.clone()
            };
            store.put_check_in(&n).await.unwrap();
            assert_eq!(
                store.wakes_since("desk", hour_ago).await.unwrap(),
                [c.at, n.at]
            );
        })
        .await;
    }
}
