//! What the sync reads of each kind it shares (Sees K3,
//! `designs/agent-sees.md` §3 in workforce-desk), in Postgres.
//!
//! - **Accounts, needs and decisions** are read whole (within the backfill
//!   for needs and decisions): the sync sends each again when its body
//!   changes, so a renamed session, a closed need or an undone decision
//!   reaches the agent.
//! - **Board activity and transcripts** are sent once: what the agent wasn't
//!   sent yet (or was, and it was deleted), within the backfill, of what its
//!   rule covers, oldest first. With no cursor, a widened rule's sessions
//!   and a late harvest are found as surely as a new row.
//!
//! A session whose memory is off is never read, nor what of a group whose
//! harvest is off.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::Value;
use uuid::Uuid;

use crate::knows::TRANSCRIPT;
use crate::store::DeskStore;

/// A session's account, with what the session is.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountRow {
    pub session: Uuid,
    pub name: String,
    pub engine: String,
    pub cwd: String,
    pub state: String,
    pub purpose: String,
    pub plan: String,
    pub now: String,
    pub next: String,
    pub waiting_on: Option<String>,
    pub done: Value,
    pub decisions: Value,
    pub written_at: DateTime<Utc>,
}

/// A boss's question or confirmation waiting on the person.
#[derive(Debug, Clone, PartialEq)]
pub struct NeedRow {
    pub id: Uuid,
    pub boss: String,
    pub kind: String,
    pub session: Option<Uuid>,
    /// Every session it is about, `session` among them.
    pub sessions: Vec<Uuid>,
    pub session_name: Option<String>,
    pub text: String,
    pub holding_up: Option<String>,
    pub state: String,
    pub opened_at: DateTime<Utc>,
    pub changed_at: DateTime<Utc>,
}

/// A boss's decision.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRow {
    pub id: Uuid,
    pub boss: String,
    pub session: Option<Uuid>,
    pub session_name: Option<String>,
    pub need: String,
    pub what: String,
    pub why: String,
    pub how: String,
    pub at: DateTime<Utc>,
    pub undone_at: Option<DateTime<Utc>>,
}

/// Something that happened on a board's ticket.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardRow {
    pub id: String,
    pub at: DateTime<Utc>,
    pub kind: String,
    pub by: String,
    pub text: String,
    pub board: Uuid,
    pub board_name: String,
    pub group: Option<String>,
    pub ticket: String,
    pub title: String,
}

/// A closed exchange of a session.
#[derive(Debug, Clone, PartialEq)]
pub struct ExchangeRow {
    /// `<engine>:<key>`, as the agent's copy is keyed.
    pub reference: String,
    pub session: Uuid,
    pub session_name: Option<String>,
    pub group: Option<String>,
    pub at: DateTime<Utc>,
    pub ended: DateTime<Utc>,
    pub asker: String,
    pub ask: String,
    pub answer: String,
    pub steps: Value,
    pub files: Vec<String>,
    pub commands: Vec<String>,
    pub errors: Vec<String>,
    pub flagged: Vec<String>,
    /// Why it may carry outside content, as Desk judges it (`Desk::
    /// exchange_outside`); none: it is the person's own work.
    pub outside: Vec<String>,
}

/// An exchange as Desk judges what it carries in.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub reference: String,
    pub session: Uuid,
    pub at: DateTime<Utc>,
    pub asker: String,
    pub ask: String,
    pub steps: Value,
    pub commands: Vec<String>,
}

impl From<&ExchangeRow> for Turn {
    fn from(e: &ExchangeRow) -> Self {
        Self {
            reference: e.reference.clone(),
            session: e.session,
            at: e.at,
            asker: e.asker.clone(),
            ask: e.ask.clone(),
            steps: e.steps.clone(),
            commands: e.commands.clone(),
        }
    }
}

/// A line message as delivered to a session: what it carried in, and who
/// sent it when.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivered {
    pub outside: Option<String>,
    pub from: crate::crew::Party,
    pub at: DateTime<Utc>,
}

/// What of the append kinds a rule covers, for the reads below: everything,
/// or these sessions, boards and groups. Groups whose harvest is off are
/// left out either way.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub everything: bool,
    pub sessions: Vec<Uuid>,
    pub boards: Vec<Uuid>,
    pub groups: Vec<String>,
    pub groups_off: Vec<String>,
    /// Sessions in a group whose harvest is off now, wherever they were
    /// harvested.
    pub sessions_off: Vec<Uuid>,
}

/// The ref an exchange is shared by.
pub fn exchange_ref(engine: &str, key: &str) -> String {
    format!("{engine}:{key}")
}

/// Not yet sent to `$1` as `kind` by `ref_sql`, or sent and deleted: the
/// append kinds' anti-join. Being deleted counts as sent.
fn unsent(kind: &str, ref_sql: &str) -> String {
    // An exchange sent before Desk said what it carries in goes again.
    let said = match kind {
        TRANSCRIPT => " AND k.outside_said",
        _ => "",
    };
    format!(
        "NOT EXISTS (SELECT 1 FROM knows_sent k WHERE k.agent = $1 AND k.kind = '{kind}' \
         AND k.ref = {ref_sql} AND (k.deleted_at IS NULL OR k.deleting IS NOT NULL){said})"
    )
}

impl DeskStore {
    /// The groups whose `memory.group.<id>` says not to harvest.
    pub async fn knows_groups_off(&self) -> Result<Vec<String>> {
        let client = self.pool().get().await?;
        Ok(client
            .query(
                "SELECT key FROM settings WHERE key LIKE 'memory.group.%' \
                 AND value->>'harvest' = 'false'",
                &[],
            )
            .await?
            .iter()
            .filter_map(|r| {
                let k: String = r.get(0);
                k.strip_prefix("memory.group.").map(str::to_string)
            })
            .collect())
    }

    /// Every account of a session whose memory is on.
    pub async fn knows_accounts(&self) -> Result<Vec<AccountRow>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT a.session, s.name, s.engine, s.cwd, s.state, a.purpose, a.plan, a.now, \
                   a.next, a.waiting_on, a.done, a.decisions, a.written_at \
                 FROM session_accounts a JOIN sessions s ON s.id = a.session \
                 WHERE s.memory = 'on' \
                   AND NOT EXISTS (SELECT 1 FROM knows_forgotten f WHERE f.session = a.session) \
                 ORDER BY a.written_at",
                &[],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(AccountRow {
                    session: r.try_get(0)?,
                    name: r.try_get(1)?,
                    engine: r.try_get(2)?,
                    cwd: r.try_get(3)?,
                    state: r.try_get(4)?,
                    purpose: r.try_get(5)?,
                    plan: r.try_get(6)?,
                    now: r.try_get(7)?,
                    next: r.try_get(8)?,
                    waiting_on: r.try_get(9)?,
                    done: r.try_get(10)?,
                    decisions: r.try_get(11)?,
                    written_at: r.try_get(12)?,
                })
            })
            .collect()
    }

    /// The bosses' questions and confirmations for the person: open ones,
    /// those changed since `since`, and those `agent` was sent that changed
    /// since, so one answered while nothing could go never stays open
    /// there. Of a session whose memory is off, none.
    pub async fn knows_needs(&self, agent: &str, since: DateTime<Utc>) -> Result<Vec<NeedRow>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT o.id, o.boss, o.kind, o.session, s.name, o.text, o.holding_up, o.state, \
                   o.opened_at, o.changed_at, o.sessions \
                 FROM boss_open_items o LEFT JOIN sessions s ON s.id = o.session \
                 WHERE o.kind IN ('ask', 'confirm') \
                   AND (o.state <> 'closed' OR o.changed_at >= $1 \
                     OR EXISTS (SELECT 1 FROM knows_sent k WHERE k.agent = $2 AND k.kind = 'need' \
                       AND k.ref = o.id::text AND k.deleting IS NULL AND k.deleted_at IS NULL \
                       AND k.sent_at < o.changed_at)) \
                   AND (o.session IS NULL OR s.memory = 'on') \
                   AND NOT EXISTS (SELECT 1 FROM unnest(o.sessions) x(id) \
                     LEFT JOIN sessions y ON y.id = x.id \
                     WHERE y.id IS NULL OR y.memory <> 'on') \
                   AND NOT EXISTS (SELECT 1 FROM knows_forgotten f \
                     WHERE f.session = o.session OR f.session = ANY(o.sessions)) \
                 ORDER BY o.changed_at",
                &[&since, &agent],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(NeedRow {
                    id: r.try_get(0)?,
                    boss: r.try_get(1)?,
                    kind: r.try_get(2)?,
                    session: r.try_get(3)?,
                    session_name: r.try_get(4)?,
                    text: r.try_get(5)?,
                    holding_up: r.try_get(6)?,
                    state: r.try_get(7)?,
                    opened_at: r.try_get(8)?,
                    changed_at: r.try_get(9)?,
                    sessions: r.try_get(10)?,
                })
            })
            .collect()
    }

    /// The bosses' decisions made or undone since `since`, and those
    /// `agent` was sent that were undone since. Of a session whose memory
    /// is off, none.
    pub async fn knows_decisions(
        &self,
        agent: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<DecisionRow>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT d.id, d.boss, d.session, s.name, d.need, d.what, d.why, d.how, d.at, \
                   d.undone_at \
                 FROM boss_decisions d LEFT JOIN sessions s ON s.id = d.session \
                 WHERE (coalesce(d.undone_at, d.at) >= $1 \
                     OR EXISTS (SELECT 1 FROM knows_sent k WHERE k.agent = $2 \
                       AND k.kind = 'decision' AND k.ref = d.id::text AND k.deleting IS NULL \
                       AND k.deleted_at IS NULL AND k.sent_at < d.undone_at)) \
                   AND (d.session IS NULL OR s.memory = 'on') \
                   AND NOT EXISTS (SELECT 1 FROM knows_forgotten f WHERE f.session = d.session) \
                 ORDER BY d.at",
                &[&since, &agent],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(DecisionRow {
                    id: r.try_get(0)?,
                    boss: r.try_get(1)?,
                    session: r.try_get(2)?,
                    session_name: r.try_get(3)?,
                    need: r.try_get(4)?,
                    what: r.try_get(5)?,
                    why: r.try_get(6)?,
                    how: r.try_get(7)?,
                    at: r.try_get(8)?,
                    undone_at: r.try_get(9)?,
                })
            })
            .collect()
    }

    /// What happened on the tickets of the boards `scope` covers since
    /// `since` that `agent` wasn't sent, oldest first, at most `limit`.
    pub async fn knows_board_activity(
        &self,
        agent: &str,
        scope: &Scope,
        since: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<BoardRow>> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT a.id, a.at, a.kind, coalesce(a.actor->>'name', a.actor->>'kind', ''), a.text, \
               b.id, b.name, b.group_id, coalesce(b.prefix, 'T') || '-' || t.number, t.title \
             FROM activity a JOIN tickets t ON t.id = a.ticket JOIN boards b ON b.id = t.board \
             WHERE a.at >= $2 \
               AND ($3 OR b.id = ANY($4) OR b.group_id = ANY($5)) \
               AND (b.group_id IS NULL OR NOT b.group_id = ANY($6)) \
               AND {} \
             ORDER BY a.at, a.id LIMIT $7",
            unsent("board", "a.id")
        );
        client
            .query(
                &sql,
                &[
                    &agent,
                    &since,
                    &scope.everything,
                    &scope.boards,
                    &scope.groups,
                    &scope.groups_off,
                    &limit,
                ],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(BoardRow {
                    id: r.try_get(0)?,
                    at: r.try_get(1)?,
                    kind: r.try_get(2)?,
                    by: r.try_get(3)?,
                    text: r.try_get(4)?,
                    board: r.try_get(5)?,
                    board_name: r.try_get(6)?,
                    group: r.try_get(7)?,
                    ticket: r.try_get(8)?,
                    title: r.try_get(9)?,
                })
            })
            .collect()
    }

    /// The closed exchanges of the sessions `scope` covers, ended since
    /// `since`, that `agent` wasn't sent, oldest first, at most `limit`:
    /// those never sent before those going once more (sent before Desk
    /// said what they carry), so new work is never held behind them.
    pub async fn knows_exchanges(
        &self,
        agent: &str,
        scope: &Scope,
        since: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<ExchangeRow>> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT e.engine || ':' || e.key, e.session, s.name, e.group_id, e.at, e.ended, \
               e.asker, e.ask, e.answer, e.steps, e.files, e.commands, e.errors, e.flagged \
             FROM memory_exchanges e JOIN sessions s ON s.id = e.session \
             WHERE e.ended IS NOT NULL AND e.ended >= $2 \
               AND ($3 OR e.session = ANY($4)) \
               AND (e.group_id IS NULL OR NOT e.group_id = ANY($5)) \
               AND NOT e.session = ANY($7) \
               AND s.memory = 'on' \
               AND NOT EXISTS (SELECT 1 FROM knows_forgotten f WHERE f.session = e.session) \
               AND {} \
             ORDER BY EXISTS (SELECT 1 FROM knows_sent k WHERE k.agent = $1 \
                 AND k.kind = '{TRANSCRIPT}' AND k.ref = e.engine || ':' || e.key), \
               e.ended, e.id LIMIT $6",
            unsent(TRANSCRIPT, "e.engine || ':' || e.key")
        );
        client
            .query(
                &sql,
                &[
                    &agent,
                    &since,
                    &scope.everything,
                    &scope.sessions,
                    &scope.groups_off,
                    &limit,
                    &scope.sessions_off,
                ],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(ExchangeRow {
                    reference: r.try_get(0)?,
                    session: r.try_get(1)?,
                    session_name: r.try_get(2)?,
                    group: r.try_get(3)?,
                    at: r.try_get(4)?,
                    ended: r.try_get(5)?,
                    asker: r.try_get(6)?,
                    ask: r.try_get(7)?,
                    answer: r.try_get(8)?,
                    steps: r.try_get(9)?,
                    files: r.try_get(10)?,
                    commands: r.try_get(11)?,
                    errors: r.try_get(12)?,
                    flagged: r.try_get(13)?,
                    outside: vec![],
                })
            })
            .collect()
    }

    /// The latest of `session`'s exchanges begun before `before`, newest
    /// first, at most `limit`.
    pub async fn turns_before(
        &self,
        session: Uuid,
        before: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<Turn>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT engine || ':' || key, session, at, asker, ask, steps, commands \
                 FROM memory_exchanges WHERE session = $1 AND at < $2 \
                 ORDER BY at DESC, id DESC LIMIT $3",
                &[&session, &before, &limit],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(Turn {
                    reference: r.try_get(0)?,
                    session: r.try_get(1)?,
                    at: r.try_get(2)?,
                    asker: r.try_get(3)?,
                    ask: r.try_get(4)?,
                    steps: r.try_get(5)?,
                    commands: r.try_get(6)?,
                })
            })
            .collect()
    }

    /// The line message to `session`, or the prompt typed into it
    /// ([`Self::put_typed_prompt`]), its `mark` ([`crate::line::marker`])
    /// names, newest if more than one does.
    pub async fn delivered(&self, session: Uuid, mark: &str) -> Result<Option<Delivered>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT outside, sender, at FROM line_messages \
                   WHERE recipient ->> 'id' = $1 AND replace(id::text, '-', '') LIKE $2 || '%' \
                 UNION ALL \
                 SELECT outside, sender, at FROM typed_prompts \
                   WHERE session::text = $1 AND replace(id::text, '-', '') LIKE $2 || '%' \
                 ORDER BY at DESC LIMIT 1",
                &[&session.to_string(), &mark],
            )
            .await?
            .map(|r| {
                Ok(Delivered {
                    outside: r.try_get(0)?,
                    from: serde_json::from_value(r.try_get(1)?)?,
                    at: r.try_get(2)?,
                })
            })
            .transpose()
    }

    /// A prompt `sender` typed into `session` at `at` under the marker of
    /// `id`, carrying in `outside` (none: nothing).
    pub async fn put_typed_prompt(
        &self,
        id: Uuid,
        session: Uuid,
        sender: &crate::crew::Party,
        outside: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO typed_prompts (id, session, sender, outside, at) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[&id, &session, &serde_json::to_value(sender)?, &outside, &at],
            )
            .await?;
        Ok(())
    }

    /// What the boss's turn that wrote ticket or comment `id` had read
    /// (none: nothing). A reason once said stays, whatever is said after.
    pub async fn put_written_outside(&self, id: Uuid, outside: Option<&str>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO written_outside (id, outside) VALUES ($1, $2) \
                 ON CONFLICT (id) DO UPDATE \
                 SET outside = COALESCE(written_outside.outside, EXCLUDED.outside)",
                &[&id, &outside],
            )
            .await?;
        Ok(())
    }

    /// Of `ids` (tickets and comments), what each written by a boss's turn
    /// said it had read ([`Self::put_written_outside`]): absent, one Desk
    /// was never told of.
    pub async fn written_outside(&self, ids: &[Uuid]) -> Result<HashMap<Uuid, Option<String>>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT id, outside FROM written_outside WHERE id = ANY($1)",
                &[&ids],
            )
            .await?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    }

    /// `session` started on a prompt carrying in `outside` (none: nothing).
    pub async fn put_session_start(&self, session: Uuid, outside: Option<&str>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_starts (session, outside) VALUES ($1, $2) \
                 ON CONFLICT (session) DO UPDATE SET outside = EXCLUDED.outside",
                &[&session, &outside],
            )
            .await?;
        Ok(())
    }

    /// Of `sessions`, what each one's first prompt carried in
    /// ([`Self::session_start`]): absent, one Desk didn't start on one.
    pub async fn session_starts(&self, sessions: &[Uuid]) -> Result<HashMap<Uuid, Option<String>>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT session, outside FROM session_starts WHERE session = ANY($1)",
                &[&sessions],
            )
            .await?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    }

    /// What `session`'s first prompt carried in, when Desk started it on
    /// one: `Some(None)` nothing.
    pub async fn session_start(&self, session: Uuid) -> Result<Option<Option<String>>> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT outside FROM session_starts WHERE session = $1",
                &[&session],
            )
            .await?
            .map(|r| r.try_get(0))
            .transpose()?)
    }
}
