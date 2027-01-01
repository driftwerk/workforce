//! What the boss owes the person, in Postgres (`boss_open_items`). Every
//! item opens through [`DeskStore::item_open`], keyed by its `dedupe_key`
//! (unique among the boss's items not closed): a second opening of the same
//! matter updates the item there and says so, so it is never posted twice.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::goal::{GoalAsk, Proposal};
use crate::needs_you::approvals::{Decided, NO};
use crate::needs_you::{NeedsFrom, NeedsKind};
use crate::open_item::{AskLayout, ClosedBy, NewItem, OpenItem, OpenKind, OpenState};
use crate::phone::speaker;
use crate::store::DeskStore;

pub(crate) const COLUMNS: &str = "id, boss, owner, kind, session, line_message, text, holding_up, \
     recommendation, options, generalizes, done_when, dedupe_key, opened_at, last_said_at, \
     said_count, changed_at, state, closed_at, closed_by, closed_why, raised_at, sessions, \
     prefer_scope, question, points, recommended, not_blocking, cant_decide, due_at, chased_at, \
     delivered_at, needs, source, option_notes, snoozed_until, anchor, nudges, next_nudge_at, questions";

/// Opens closed items again, where it is said which. Which phone they were
/// closed from stays until they are closed anew
/// ([`DeskStore::item_close_again`]).
pub(crate) const REOPEN: &str = "UPDATE boss_open_items SET state = 'open', closed_at = NULL, \
     closed_by = NULL, closed_why = NULL, delivered_at = NULL, snoozed_until = NULL, nudges = 0, \
     next_nudge_at = NULL, nudge_lease = NULL, changed_at = now()";

/// No other item of its key is open.
pub(crate) const ALONE: &str = "NOT EXISTS (SELECT 1 FROM boss_open_items o \
     WHERE o.boss = boss_open_items.boss AND o.dedupe_key = boss_open_items.dedupe_key \
     AND o.state <> 'closed')";

/// The options an item keyed `key` offers of those it was `kept` with: a
/// request to talk only its No, though an older hub kept it with more.
fn offered(key: &str, kept: Vec<String>) -> Vec<String> {
    match Decided::of(key) {
        Some(Decided::Talk(_)) => kept
            .into_iter()
            .filter(|o| o.eq_ignore_ascii_case(NO))
            .collect(),
        _ => kept,
    }
}

pub(crate) fn item(r: &Row) -> Result<OpenItem> {
    Ok(OpenItem {
        id: r.try_get(0)?,
        boss: r.try_get(1)?,
        owner: r.try_get(2)?,
        kind: OpenKind::parse(r.try_get(3)?)?,
        session: r.try_get(4)?,
        line_message: r.try_get(5)?,
        text: r.try_get(6)?,
        holding_up: r.try_get(7)?,
        recommendation: r.try_get(8)?,
        options: offered(
            r.try_get(12)?,
            serde_json::from_value(r.try_get(9)?).unwrap_or_default(),
        ),
        generalizes: r.try_get(10)?,
        done_when: r.try_get(11)?,
        dedupe_key: r.try_get(12)?,
        opened_at: r.try_get(13)?,
        last_said_at: r.try_get(14)?,
        said_count: r.try_get(15)?,
        changed_at: r.try_get(16)?,
        state: OpenState::parse(r.try_get(17)?)?,
        closed_at: r.try_get(18)?,
        closed_by: r
            .try_get::<_, Option<&str>>(19)?
            .map(ClosedBy::parse)
            .transpose()?,
        closed_why: r.try_get(20)?,
        raised_at: r.try_get(21)?,
        sessions: r.try_get(22)?,
        prefer_scope: r.try_get(23)?,
        layout: AskLayout {
            question: r.try_get(24)?,
            points: serde_json::from_value(r.try_get(25)?).unwrap_or_default(),
            recommended: r.try_get(26)?,
            not_blocking: r.try_get(27)?,
            questions: serde_json::from_value(r.try_get(39)?).unwrap_or_default(),
        },
        cant_decide: r.try_get(28)?,
        due_at: r.try_get(29)?,
        chased_at: r.try_get(30)?,
        delivered_at: r.try_get(31)?,
        needs: r
            .try_get::<_, Option<&str>>(32)?
            .map(NeedsKind::parse)
            .transpose()?,
        source: r.try_get(33)?,
        option_notes: serde_json::from_value(r.try_get(34)?).unwrap_or_default(),
        snoozed_until: r.try_get(35)?,
        anchor: r.try_get(36)?,
        nudges: r.try_get(37)?,
        next_nudge_at: r.try_get(38)?,
    })
}

/// What opening an item did.
#[derive(Debug, Clone, PartialEq)]
pub enum Opened {
    /// Said to the person for the first time: say it (a new item, or the
    /// watcher's mark of one now said).
    New(OpenItem),
    /// Already said, and open (or parked): updated in place, and nothing
    /// new is said.
    Again(OpenItem),
}

impl Opened {
    pub fn item(&self) -> &OpenItem {
        match self {
            Self::New(i) | Self::Again(i) => i,
        }
    }
}

impl DeskStore {
    /// The scope an "always" answer to item `id` keeps its preference
    /// for, as the boss said when it asked (`all`, `group:<id>` or
    /// `repo:<owner/name>`); `None` when it said none.
    pub async fn item_prefer_scope(&self, id: Uuid) -> Result<Option<String>> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT prefer_scope FROM boss_open_items WHERE id = $1",
                &[&id],
            )
            .await?
            .and_then(|r| r.get::<_, Option<String>>(0)))
    }

    /// Keeps `scope` as what an "always" answer to item `id` covers.
    pub async fn item_set_prefer_scope(&self, id: Uuid, scope: &str) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET prefer_scope = $2 WHERE id = $1",
                &[&id, &scope],
            )
            .await?;
        Ok(())
    }

    /// Keeps item `id` as the boss's question about plan `plan`'s goal,
    /// proposing `proposal`: proposed `at` when it proposes something
    /// other than it did.
    pub async fn item_set_goal(
        &self,
        id: Uuid,
        plan: Uuid,
        proposal: &Proposal,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET plan = $2, proposal = $3, \
                 proposed_at = CASE WHEN proposal IS NOT DISTINCT FROM $3 AND plan = $2 \
                 THEN proposed_at ELSE $4 END, \
                 applied_at = CASE WHEN proposal IS NOT DISTINCT FROM $3 AND plan = $2 \
                 THEN applied_at END WHERE id = $1",
                &[&id, &plan, &serde_json::to_value(proposal)?, &at],
            )
            .await?;
        Ok(())
    }

    /// The boss's questions about plan `plan`'s goal whose proposal isn't
    /// applied yet, open or closed, newest proposed first: the person may
    /// answer one on its buttons, which closes it, or the boss close it with
    /// their answer before it applies it. An answer from a phone counts only
    /// while that phone may run things.
    pub async fn goal_asks(&self, plan: Uuid) -> Result<Vec<GoalAsk>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT id, proposal, proposed_at, closed_at, closed_by, closed_why, \
                 closed_via IS NULL OR EXISTS (\
                   SELECT 1 FROM desk_phones p LEFT JOIN desk_phone_switches s USING (person) \
                   WHERE p.id = closed_via AND p.removed_at IS NULL \
                   AND p.may_run AND coalesce(s.may_run, true)) AS stands \
                 FROM boss_open_items WHERE plan = $1 AND proposal IS NOT NULL \
                 AND proposed_at IS NOT NULL AND applied_at IS NULL \
                 ORDER BY proposed_at DESC, id",
                &[&plan],
            )
            .await?
            .iter()
            .map(|r| {
                let by: Option<String> = r.try_get("closed_by")?;
                let why: Option<String> = r.try_get("closed_why")?;
                let at: Option<DateTime<Utc>> = r.try_get("closed_at")?;
                let answered = match (by.as_deref(), why, at) {
                    (Some("person"), Some(why), Some(at)) if r.try_get("stands")? => why
                        .strip_prefix(crate::goal::YOU_ANSWERED)
                        .map(|a| (at, a.to_string())),
                    _ => None,
                };
                Ok(GoalAsk {
                    item: r.try_get("id")?,
                    proposal: serde_json::from_value(r.try_get("proposal")?)
                        .context("reading what a question proposed")?,
                    at: r.try_get("proposed_at")?,
                    answered,
                })
            })
            .collect()
    }

    /// Notes that question `item`'s proposal was applied, and closes it as
    /// answered if it is still open: whether this did, so an answer is
    /// applied once.
    pub async fn ask_applied(&self, item: Uuid) -> Result<bool> {
        self.ask_settled(item, "Answered").await
    }

    /// [`Self::ask_applied`], closing it, if still open, as `why`.
    pub async fn ask_settled(&self, item: Uuid, why: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_open_items SET applied_at = now(), changed_at = now(), \
                 state = 'closed', closed_at = COALESCE(closed_at, now()), \
                 closed_by = COALESCE(closed_by, 'person'), \
                 closed_why = COALESCE(closed_why, $2) \
                 WHERE id = $1 AND applied_at IS NULL",
                &[&item, &why],
            )
            .await?;
        Ok(n == 1)
    }

    /// Lets question `item` be answered again: what applying it was to do
    /// didn't happen.
    pub async fn ask_unapplied(&self, item: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET applied_at = NULL WHERE id = $1",
                &[&item],
            )
            .await?;
        Ok(())
    }

    /// Opens `new`, or updates the item not closed with its key: in one
    /// transaction, the row locked, so two openings of one matter make one
    /// item and say it once. One from a source the person turned off isn't
    /// in their Needs you list.
    pub async fn item_open(&self, new: &NewItem) -> Result<Opened> {
        let new = &new.masked();
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let now = crate::crew::now();
        let options = serde_json::to_value(&new.options)?;
        let points = serde_json::to_value(&new.layout.points)?;
        let needs = match NeedsKind::of(new) {
            Some(kind) => tx
                .query_opt(
                    "SELECT enabled FROM needs_you_sources WHERE kind = $1",
                    &[&NeedsFrom::of(&new.dedupe_key).as_str()],
                )
                .await?
                .is_none_or(|r| r.get::<_, bool>(0))
                .then_some(kind.as_str()),
            None => None,
        };
        let notes = serde_json::to_value(&new.option_notes)?;
        let questions = serde_json::to_value(&new.layout.questions)?;
        let select = format!(
            "SELECT {COLUMNS} FROM boss_open_items \
             WHERE boss = $1 AND dedupe_key = $2 AND state <> 'closed' FOR UPDATE"
        );
        let mut was = tx
            .query_opt(&select, &[&new.boss, &new.dedupe_key])
            .await?
            .as_ref()
            .map(item)
            .transpose()?;
        if was.is_none() {
            let said_at = new.said.then_some(now);
            let said = i32::from(new.said);
            let inserted = tx
                .query_opt(
                    &format!(
                        "INSERT INTO boss_open_items (id, boss, owner, kind, session, line_message, \
                         text, holding_up, recommendation, options, generalizes, done_when, \
                         dedupe_key, opened_at, last_said_at, said_count, changed_at, state, \
                         sessions, question, points, recommended, not_blocking, cant_decide, \
                         due_at, needs, source, option_notes, questions) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                         $16, $14, 'open', $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27) \
                         ON CONFLICT (boss, dedupe_key) WHERE state <> 'closed' DO NOTHING \
                         RETURNING {COLUMNS}"
                    ),
                    &[
                        &Uuid::new_v4(),
                        &new.boss,
                        &crate::rooms::YOU,
                        &new.kind.as_str(),
                        &new.session,
                        &new.line_message,
                        &new.text,
                        &new.holding_up,
                        &new.recommendation,
                        &options,
                        &new.generalizes,
                        &new.done_when,
                        &new.dedupe_key,
                        &now,
                        &said_at,
                        &said,
                        &new.sessions,
                        &new.layout.question,
                        &points,
                        &new.layout.recommended,
                        &new.layout.not_blocking,
                        &new.cant_decide,
                        &new.due_at,
                        &needs,
                        &new.source,
                        &notes,
                        &questions,
                    ],
                )
                .await?;
            match inserted {
                Some(r) => {
                    let i = item(&r)?;
                    tx.commit().await?;
                    return Ok(match new.said {
                        true => Opened::New(i),
                        false => Opened::Again(i),
                    });
                }
                // Opened by another just now: updated as it is below.
                None => {
                    was = tx
                        .query_opt(&select, &[&new.boss, &new.dedupe_key])
                        .await?
                        .as_ref()
                        .map(item)
                        .transpose()?;
                }
            }
        }
        let Some(was) = was else {
            eyre::bail!(
                "an open item with key {} vanished as it opened",
                new.dedupe_key
            );
        };
        // What it says now. The watcher's mark keeps the words of the item
        // it marks; a newer saying replaces them.
        let text = match new.said || !was.said() {
            true => new.text.clone(),
            false => was.text.clone(),
        };
        // The answer recommended: the one given, else the one kept while it
        // is still among the options (new options can drop it, and a form
        // has none).
        let recommended = new.layout.recommended.clone().or_else(|| {
            was.layout.recommended.clone().filter(|r| {
                new.layout.questions.is_empty()
                    && (new.options.is_empty()
                        || crate::open_item::matching_option(&new.options, r).is_some())
            })
        });
        let changed = text != was.text
            || new.sessions.iter().any(|s| !was.sessions.contains(s))
            || (was.done_when.is_none() && new.done_when.is_some())
            || (!new.options.is_empty() && new.options != was.options)
            || (new.holding_up.is_some() && new.holding_up != was.holding_up)
            || (new.recommendation.is_some() && new.recommendation != was.recommendation)
            // The layout as it merges below: each part given replaces its own.
            || (new.layout.question.is_some() && new.layout.question != was.layout.question)
            || (!new.layout.points.is_empty() && new.layout.points != was.layout.points)
            || recommended != was.layout.recommended
            || (new.layout.not_blocking.is_some()
                && new.layout.not_blocking != was.layout.not_blocking)
            || (new.cant_decide.is_some() && new.cant_decide != was.cant_decide)
            || (new.due_at.is_some() && new.due_at != was.due_at)
            || (needs.is_some() && needs != was.needs.map(NeedsKind::as_str))
            || (new.source.is_some() && new.source != was.source)
            || (!new.option_notes.is_empty() && new.option_notes != was.option_notes)
            || (!new.layout.questions.is_empty() && new.layout.questions != was.layout.questions);
        let first_said = new.said && !was.said();
        let r = tx
            .query_one(
                &format!(
                    "UPDATE boss_open_items SET text = $2, \
                     holding_up = COALESCE($3, holding_up), \
                     recommendation = COALESCE($4, recommendation), \
                     options = CASE WHEN $5 = '[]'::jsonb AND $24 = '[]'::jsonb THEN options \
                     ELSE $5 END, \
                     line_message = CASE WHEN $9 = 'promise' THEN COALESCE($6, line_message) \
                     ELSE COALESCE(line_message, $6) END, \
                     generalizes = COALESCE(generalizes, $7), \
                     kind = CASE WHEN $8 THEN $9 ELSE kind END, \
                     session = COALESCE(session, $10), \
                     said_count = CASE WHEN $8 THEN 1 ELSE said_count END, \
                     last_said_at = CASE WHEN $8 THEN $11 ELSE last_said_at END, \
                     changed_at = CASE WHEN $12 OR $8 THEN $11 ELSE changed_at END, \
                     sessions = ARRAY(SELECT DISTINCT unnest(sessions || $13::uuid[])), \
                     question = COALESCE($14, question), \
                     points = CASE WHEN $15 = '[]'::jsonb THEN points ELSE $15 END, \
                     recommended = $16, \
                     not_blocking = COALESCE($17, not_blocking), \
                     cant_decide = COALESCE($18, cant_decide), \
                     done_when = COALESCE(done_when, $19), \
                     due_at = COALESCE($20, due_at), \
                     chased_at = CASE WHEN $20::timestamptz IS NULL THEN chased_at END, \
                     needs = COALESCE($21, needs), \
                     source = COALESCE($22, source), \
                     option_notes = CASE WHEN $23 = '{{}}'::jsonb THEN option_notes ELSE $23 END, \
                     questions = CASE WHEN $24 = '[]'::jsonb THEN questions ELSE $24 END \
                     WHERE id = $1 RETURNING {COLUMNS}"
                ),
                &[
                    &was.id,
                    &text,
                    &new.holding_up,
                    &new.recommendation,
                    &options,
                    &new.line_message,
                    &new.generalizes,
                    &first_said,
                    &new.kind.as_str(),
                    &new.session,
                    &now,
                    &changed,
                    &new.sessions,
                    &new.layout.question,
                    &points,
                    &recommended,
                    &new.layout.not_blocking,
                    &new.cant_decide,
                    &new.done_when,
                    &new.due_at,
                    &needs,
                    &new.source,
                    &notes,
                    &questions,
                ],
            )
            .await?;
        let i = item(&r)?;
        tx.commit().await?;
        Ok(match first_said {
            true => Opened::New(i),
            false => Opened::Again(i),
        })
    }

    pub async fn open_item(&self, id: Uuid) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!("SELECT {COLUMNS} FROM boss_open_items WHERE id = $1"),
                &[&id],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Whichever of `ids` are kept.
    pub async fn open_items_of(&self, ids: &[Uuid]) -> Result<Vec<OpenItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.pool().get().await?;
        client
            .query(
                &format!("SELECT {COLUMNS} FROM boss_open_items WHERE id = ANY($1)"),
                &[&ids],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// `boss`'s items not closed, oldest first; every boss's with `None`.
    pub async fn items_not_closed(&self, boss: Option<&str>) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        let rows = match boss {
            Some(b) => {
                client
                    .query(
                        &format!(
                            "SELECT {COLUMNS} FROM boss_open_items \
                             WHERE boss = $1 AND state <> 'closed' ORDER BY opened_at, id"
                        ),
                        &[&b],
                    )
                    .await?
            }
            None => {
                client
                    .query(
                        &format!(
                            "SELECT {COLUMNS} FROM boss_open_items \
                             WHERE state <> 'closed' ORDER BY opened_at, id"
                        ),
                        &[],
                    )
                    .await?
            }
        };
        rows.iter().map(item).collect()
    }

    /// Every boss's items not closed whose key starts with `prefix`, newest
    /// first.
    pub async fn items_keyed_from(&self, prefix: &str) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items \
                     WHERE left(dedupe_key, length($1)) = $1 AND state <> 'closed' \
                     ORDER BY opened_at DESC, id"
                ),
                &[&prefix],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// `boss`'s items closed since `since`, newest first, at most `limit`.
    pub async fn items_closed_since(
        &self,
        boss: &str,
        since: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items WHERE boss = $1 AND state = 'closed' \
                     AND closed_at >= $2 AND said_count > 0 ORDER BY closed_at DESC LIMIT $3"
                ),
                &[&boss, &since, &limit],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// The items the person answered on their buttons from `since` until
    /// `before` whose answers never reached their bosses: none of whose
    /// proposals was applied, and none asking what an open item asks now,
    /// oldest first.
    pub async fn items_answered_between(
        &self,
        since: DateTime<Utc>,
        before: DateTime<Utc>,
    ) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items WHERE state = 'closed' \
                     AND closed_by = 'person' AND starts_with(closed_why, $3) \
                     AND closed_at >= $1 AND closed_at < $2 AND applied_at IS NULL \
                     AND delivered_at IS NULL AND NOT EXISTS (SELECT 1 FROM boss_open_items o \
                     WHERE o.boss = boss_open_items.boss AND o.dedupe_key = boss_open_items.dedupe_key \
                     AND o.state <> 'closed') ORDER BY closed_at, id"
                ),
                &[&since, &before, &crate::goal::YOU_ANSWERED],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// The person's answer to `item` reached its boss.
    pub async fn item_delivered(&self, item: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET delivered_at = now() WHERE id = $1 \
                 AND state = 'closed' AND delivered_at IS NULL",
                &[&item],
            )
            .await?;
        Ok(())
    }

    /// Whether a proposal of question `item`'s was applied.
    pub async fn item_applied(&self, item: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT applied_at IS NOT NULL AS applied FROM boss_open_items WHERE id = $1",
                &[&item],
            )
            .await?
            .map(|r| r.try_get("applied"))
            .transpose()?
            .unwrap_or(false))
    }

    /// Holds the session question `message` until the person has left its
    /// session: kept across restarts.
    pub async fn held_question_put(&self, message: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO boss_held_questions (line_message) VALUES ($1) \
                 ON CONFLICT (line_message) DO NOTHING",
                &[&message],
            )
            .await?;
        Ok(())
    }

    /// Lets the session question `message` go: said, theirs, or no longer
    /// waiting.
    pub async fn held_question_drop(&self, message: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM boss_held_questions WHERE line_message = $1",
                &[&message],
            )
            .await?;
        Ok(())
    }

    /// The session questions held, oldest first.
    pub async fn held_questions(&self) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT line_message FROM boss_held_questions ORDER BY held_at",
                &[],
            )
            .await?;
        rows.iter().map(|r| Ok(r.try_get(0)?)).collect()
    }

    /// Whether `boss` ever had an item keyed `key`, closed or not.
    pub async fn item_ever_keyed(&self, boss: &str, key: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT 1 FROM boss_open_items WHERE boss = $1 AND dedupe_key = $2 LIMIT 1",
                &[&boss, &key],
            )
            .await?
            .is_some())
    }

    /// The newest item keyed `key`, whichever boss's, that the person was
    /// ever told of, closed or not: never the watcher's mark of what it told
    /// a boss.
    pub async fn item_newest_said(&self, key: &str) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items \
                     WHERE dedupe_key = $1 AND said_count > 0 \
                     ORDER BY opened_at DESC, id LIMIT 1"
                ),
                &[&key],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// When the person last closed `boss`'s item keyed `key`, and why
    /// ("You answered: …", "You dropped it."), if they did.
    pub async fn item_last_by_person(
        &self,
        boss: &str,
        key: &str,
    ) -> Result<Option<(DateTime<Utc>, String)>> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT closed_at, coalesce(closed_why, '') FROM boss_open_items \
                 WHERE boss = $1 AND dedupe_key = $2 AND state = 'closed' AND closed_by = 'person' \
                 AND closed_at IS NOT NULL ORDER BY closed_at DESC LIMIT 1",
                &[&boss, &key],
            )
            .await?
            .map(|r| (r.get::<_, DateTime<Utc>>(0), r.get::<_, String>(1))))
    }

    /// The item not closed for the session question `message`, if one.
    pub async fn item_of_line(&self, message: Uuid) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items \
                     WHERE line_message = $1 AND state <> 'closed' LIMIT 1"
                ),
                &[&message],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Open promises whose chase is due by `now`.
    pub async fn items_due(&self, now: DateTime<Utc>) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items \
                     WHERE due_at <= $1 AND kind = 'promise' AND state = 'open' \
                     ORDER BY due_at, id"
                ),
                &[&now],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// `id`, read due at `was`, was chased: its boss told to get it at
    /// `boss` (none: the person told), and due again at `next` (none: never
    /// again). Whether this caller moved it: an item closed, chased or
    /// asked afresh since it was read is left as it is.
    pub async fn item_chased(
        &self,
        id: Uuid,
        was: DateTime<Utc>,
        boss: Option<DateTime<Utc>>,
        next: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_open_items SET chased_at = COALESCE($3, chased_at), due_at = $4 \
                 WHERE id = $1 AND due_at = $2 AND state <> 'closed'",
                &[&id, &was, &boss, &next],
            )
            .await?;
        Ok(n == 1)
    }

    /// Closes item `id` (open or parked) as `by` says, for `why`: the item
    /// as closed, or `None` when it was already closed.
    pub async fn item_close(&self, id: Uuid, by: ClosedBy, why: &str) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                     closed_by = $2, closed_why = $3, closed_via = $4 \
                     WHERE id = $1 AND state <> 'closed' RETURNING {COLUMNS}"
                ),
                &[&id, &by.as_str(), &why, &speaker()],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Closes item `id` as it was before it was opened again, when it was
    /// closed `at` and from the same phone if one closed it then: what
    /// opened it didn't take.
    pub async fn item_close_again(
        &self,
        id: Uuid,
        by: ClosedBy,
        why: &str,
        at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET state = 'closed', closed_at = COALESCE($4, now()), \
                 changed_at = now(), closed_by = $2, closed_why = $3 \
                 WHERE id = $1 AND state <> 'closed'",
                &[&id, &by.as_str(), &why, &at],
            )
            .await?;
        Ok(())
    }

    /// Says what came of the person's answer to closed item `id`, closed
    /// with it for `was`: its why is `why` from now. False when it isn't
    /// closed by the person for `was`.
    pub async fn item_answer_reworded(&self, id: Uuid, was: &str, why: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_open_items SET closed_why = $3, changed_at = now() \
                 WHERE id = $1 AND state = 'closed' AND closed_by = 'person' AND closed_why = $2",
                &[&id, &was, &why],
            )
            .await?;
        Ok(n == 1)
    }

    /// Closes the item of the session question `message`, if one is open:
    /// the item as closed.
    pub async fn item_close_of_line(
        &self,
        message: Uuid,
        by: ClosedBy,
        why: &str,
    ) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                     closed_by = $2, closed_why = $3, closed_via = $4 \
                     WHERE line_message = $1 AND state <> 'closed' RETURNING {COLUMNS}"
                ),
                &[&message, &by.as_str(), &why, &speaker()],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Closes every boss's item not closed with `key` (a request's, as it
    /// is answered): the items as closed.
    pub async fn item_close_of_key(
        &self,
        key: &str,
        by: ClosedBy,
        why: &str,
    ) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                     closed_by = $2, closed_why = $3, closed_via = $4 \
                     WHERE dedupe_key = $1 AND state <> 'closed' RETURNING {COLUMNS}"
                ),
                &[&key, &by.as_str(), &why, &speaker()],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// Closes `boss`'s items not closed whose key starts with `prefix`: how
    /// many. Read on the boss's open items alone, so it is cheap to ask
    /// often.
    pub async fn item_close_of_boss_key_prefix(
        &self,
        boss: &str,
        prefix: &str,
        by: ClosedBy,
        why: &str,
    ) -> Result<u64> {
        let client = self.pool().get().await?;
        Ok(client
            .execute(
                "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                 closed_by = $3, closed_why = $4 \
                 WHERE boss = $1 AND state <> 'closed' AND left(dedupe_key, length($2)) = $2",
                &[&boss, &prefix, &by.as_str(), &why],
            )
            .await?)
    }

    /// Closes every boss's item not closed whose key starts with `prefix`
    /// (the stalls a restart forgot): how many.
    pub async fn item_close_of_key_prefix(
        &self,
        prefix: &str,
        by: ClosedBy,
        why: &str,
    ) -> Result<u64> {
        let client = self.pool().get().await?;
        Ok(client
            .execute(
                "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                 closed_by = $2, closed_why = $3 \
                 WHERE left(dedupe_key, length($1)) = $1 AND state <> 'closed'",
                &[&prefix, &by.as_str(), &why],
            )
            .await?)
    }

    /// Whether a boss's item about plan `plan` is still open: a question of
    /// its boss's the person hasn't answered.
    pub async fn plan_asks_open(&self, plan: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM boss_open_items WHERE plan = $1 AND state <> 'closed')",
                &[&plan],
            )
            .await?
            .get(0))
    }

    /// Closes every boss's item not closed about plan `plan`, as lapsed for
    /// `why`: how many.
    pub async fn items_close_of_plan(&self, plan: Uuid, why: &str) -> Result<u64> {
        let client = self.pool().get().await?;
        Ok(client
            .execute(
                "UPDATE boss_open_items SET state = 'closed', closed_at = now(), changed_at = now(), \
                 closed_by = $2, closed_why = $3 WHERE plan = $1 AND state <> 'closed'",
                &[&plan, &ClosedBy::Lapsed.as_str(), &why],
            )
            .await?)
    }

    /// Opens item `id` again, closed by a step that then didn't take: false
    /// when it isn't closed, or another of its key is open by now.
    pub async fn item_reopen(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                &format!("{REOPEN} WHERE id = $1 AND state = 'closed' AND {ALONE}"),
                &[&id],
            )
            .await?;
        Ok(n == 1)
    }

    /// The items of the person's Needs you list: those not closed, and
    /// those closed since `since`, oldest first.
    pub async fn needs_listed(&self, since: DateTime<Utc>) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items WHERE needs IS NOT NULL \
                     AND (state <> 'closed' OR closed_at >= $1) ORDER BY opened_at"
                ),
                &[&since],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// Snoozes item `id` until `until`, or wakes it with `None`, its
    /// reminders planned again from now: the item as it is now, or `None`
    /// when it is closed or gone.
    pub async fn item_snooze(
        &self,
        id: Uuid,
        until: Option<DateTime<Utc>>,
    ) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE boss_open_items SET snoozed_until = $2, next_nudge_at = NULL, \
                     changed_at = now() WHERE id = $1 AND state <> 'closed' RETURNING {COLUMNS}"
                ),
                &[&id, &until],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Item `id`'s card was posted as the row `message` of its boss's DM:
    /// kept as its channel's anchor when it is its first. The item, when
    /// this made `message` its anchor.
    pub async fn item_anchor(&self, id: Uuid, message: &str) -> Result<Option<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE boss_open_items SET anchor = $2 WHERE id = $1 AND anchor IS NULL \
                     RETURNING {COLUMNS}"
                ),
                &[&id, &message],
            )
            .await?
            .as_ref()
            .map(item)
            .transpose()
    }

    /// Item `id` was put in a message at `at`: counted, and parked when
    /// `park` says so.
    pub async fn item_said(&self, id: Uuid, at: DateTime<Utc>, park: bool) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET said_count = said_count + 1, last_said_at = $2, \
                 state = CASE WHEN $3 AND state = 'open' THEN 'parked' ELSE state END, \
                 changed_at = CASE WHEN $3 THEN $2 ELSE changed_at END \
                 WHERE id = $1 AND state <> 'closed'",
                &[&id, &at, &park],
            )
            .await?;
        Ok(())
    }

    /// Item `id`'s first card, held since it opened, was put to the person
    /// at `at`: it is said again only once as long after that as after any
    /// card, and this is no saying again.
    pub async fn item_shown(&self, id: Uuid, at: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET last_said_at = $2 \
                 WHERE id = $1 AND state <> 'closed'",
                &[&id, &at],
            )
            .await?;
        Ok(())
    }

    /// The watcher put `key` to `boss` at `at`: kept on the item of that
    /// key, opened as the watcher's mark (never said to the person) when
    /// there is none.
    pub async fn item_raise(&self, mark: &NewItem, at: DateTime<Utc>) -> Result<()> {
        let opened = self.item_open(mark).await?;
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_open_items SET raised_at = $2 WHERE id = $1",
                &[&opened.item().id, &at],
            )
            .await?;
        Ok(())
    }

    /// When each key of `boss`'s items not closed was last put to it by
    /// the watcher, since `since`.
    pub async fn items_raised(
        &self,
        boss: &str,
        since: DateTime<Utc>,
    ) -> Result<HashMap<String, DateTime<Utc>>> {
        let client = self.pool().get().await?;
        let mut out = HashMap::new();
        for r in client
            .query(
                "SELECT dedupe_key, raised_at FROM boss_open_items \
                 WHERE boss = $1 AND state <> 'closed' AND raised_at >= $2",
                &[&boss, &since],
            )
            .await?
        {
            out.insert(r.try_get(0)?, r.try_get(1)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Duration;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::store::build_pool;

    fn asked(key: &str) -> NewItem {
        NewItem {
            dedupe_key: key.into(),
            ..NewItem::ask("desk", OpenKind::Ask, None, "Which fix should it build?")
        }
    }

    #[tokio::test]
    async fn a_needs_you_item_keeps_its_kind_source_and_notes_through_a_second_opening() {
        with_test_pool(build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let mut new = asked("line:1");
            new.source = Some("the test-queue session".into());
            new.option_notes = BTreeMap::from([("Warm runner".into(), "Costs more.".into())]);
            let Opened::New(i) = store.item_open(&new).await.unwrap() else {
                panic!("a new item");
            };
            assert_eq!(i.needs, Some(NeedsKind::Decision));
            assert_eq!(i.source.as_deref(), Some("the test-queue session"));
            assert_eq!(i.option_notes["Warm runner"], "Costs more.");
            let again = store.item_open(&asked("line:1")).await.unwrap();
            let Opened::Again(again) = again else {
                panic!("the same item");
            };
            assert_eq!(
                (again.id, again.needs, again.source.as_deref()),
                (
                    i.id,
                    Some(NeedsKind::Decision),
                    Some("the test-queue session")
                )
            );
            assert_eq!(again.option_notes, i.option_notes);
            let mark = store
                .item_open(&NewItem::raised("desk", "waiting:x", None, "a mark"))
                .await
                .unwrap();
            assert_eq!(mark.item().needs, None, "the watcher's mark isn't listed");
        })
        .await;
    }

    #[tokio::test]
    async fn a_forms_questions_are_kept_and_asked_again_they_change_only_when_given() {
        with_test_pool(build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let form = |questions: serde_json::Value| {
                let mut new = asked("ask:form");
                new.layout.questions = crate::questions::parsed(&questions).unwrap();
                new
            };
            let two = form(serde_json::json!([
                { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
                { "key": "name", "question": "What is it called?" },
            ]));
            let Opened::New(i) = store.item_open(&two).await.unwrap() else {
                panic!("a new item");
            };
            assert_eq!(i.layout.questions, two.layout.questions);
            assert_eq!(
                store.open_item(i.id).await.unwrap().unwrap().layout.questions,
                two.layout.questions
            );
            let plain = store.item_open(&asked("ask:form")).await.unwrap();
            assert_eq!(
                plain.item().layout.questions,
                two.layout.questions,
                "asked again without them, they stay"
            );
            let three = form(serde_json::json!([
                { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
                { "key": "name", "question": "What is it called?" },
                { "key": "extras", "question": "Which extras?", "options": ["Backups", "Alerts"], "multi": true },
            ]));
            let Opened::Again(again) = store.item_open(&three).await.unwrap() else {
                panic!("the same item");
            };
            assert_eq!((again.id, again.layout.questions), (i.id, three.layout.questions.clone()));
            assert!(
                again.changed_at > i.changed_at,
                "new questions are a change"
            );
            let mut buttons = asked("ask:buttons");
            buttons.options = vec!["Warm runner".into(), "Cold runner".into()];
            buttons.layout.recommended = Some("Warm runner".into());
            store.item_open(&buttons).await.unwrap();
            let as_form = NewItem {
                dedupe_key: "ask:buttons".into(),
                ..three.clone()
            };
            let formed = store.item_open(&as_form).await.unwrap();
            assert_eq!(
                (
                    formed.item().options.clone(),
                    formed.item().layout.recommended.clone(),
                    formed.item().layout.questions.len()
                ),
                (vec![], None, 3),
                "asked again as a form, its buttons give way to the form"
            );
            assert!(store
                .item_open(&asked("ask:plain"))
                .await
                .unwrap()
                .item()
                .layout
                .questions
                .is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn snoozing_settling_and_reopening_keep_the_list_true() {
        with_test_pool(build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let i = store
                .item_open(&asked("ask:a"))
                .await
                .unwrap()
                .item()
                .clone();
            let old = store
                .item_open(&asked("ask:b"))
                .await
                .unwrap()
                .item()
                .clone();
            store
                .item_open(&NewItem::promise(
                    "desk",
                    Uuid::new_v4(),
                    "Merge it",
                    "merged",
                ))
                .await
                .unwrap();
            let later = Utc::now() + Duration::hours(1);
            let snoozed = store.item_snooze(i.id, Some(later)).await.unwrap().unwrap();
            assert_eq!(
                snoozed.snoozed_until.map(|t| t.timestamp()),
                Some(later.timestamp())
            );
            let listed = store
                .needs_listed(Utc::now() - Duration::hours(24))
                .await
                .unwrap();
            assert_eq!(listed.len(), 2, "the boss's own promise isn't listed");
            store
                .item_close(old.id, ClosedBy::Person, crate::open_item::DROPPED_WHY)
                .await
                .unwrap();
            let since_now = store
                .needs_listed(Utc::now() + Duration::seconds(1))
                .await
                .unwrap();
            assert_eq!(
                since_now.iter().map(|i| i.id).collect::<Vec<_>>(),
                vec![i.id],
                "settled before `since` drops out"
            );
            assert!(store.item_snooze(old.id, None).await.unwrap().is_none());
            let why = "You answered: Warm runner";
            let closed = store.item_close(i.id, ClosedBy::Person, why).await;
            let at = closed.unwrap().unwrap().closed_at;
            assert!(at.is_some());
            let anchored = store.item_anchor(i.id, "row-1").await.unwrap().unwrap();
            assert_eq!(anchored.anchor.as_deref(), Some("row-1"));
            assert!(
                store.item_anchor(i.id, "row-2").await.unwrap().is_none(),
                "the first card's row stays its anchor"
            );
            assert!(store.item_reopen(i.id).await.unwrap());
            let back = store.open_item(i.id).await.unwrap().unwrap();
            assert_eq!((back.state, back.snoozed_until), (OpenState::Open, None));
            assert_eq!(back.anchor.as_deref(), Some("row-1"));
            store
                .item_close_again(i.id, ClosedBy::Person, why, at)
                .await
                .unwrap();
            let again = store.open_item(i.id).await.unwrap().unwrap();
            assert_eq!((again.state, again.closed_at), (OpenState::Closed, at));
        })
        .await;
    }
}
