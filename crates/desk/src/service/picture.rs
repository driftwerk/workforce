//! The bosses' one live picture ([`crate::picture`]) as the desk keeps it:
//! each row added in memory the moment it happens (the person's prompt
//! into a session is there before its hook returns), then written to
//! Postgres; read back once after a start.

use chrono::Utc;
use uuid::Uuid;

use super::Desk;
use crate::model::SessionState;
use crate::picture::{Happened, Note, What};

impl Desk {
    /// Adds `note` to the picture now; the row it became.
    pub fn picture_note(&self, note: Note) -> Option<Happened> {
        let (row, write) = {
            let mut p = self.0.picture.lock();
            let row = p.push(note, Utc::now())?;
            (row, p.loaded())
        };
        if write {
            self.picture_write(vec![row.clone()]);
        }
        Some(row)
    }

    fn picture_write(&self, rows: Vec<Happened>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let store = self.0.store.clone();
        rt.spawn(async move {
            for r in rows {
                if let Err(e) = store.picture_put(&r).await {
                    tracing::warn!(
                        error = format!("{e:#}"),
                        seq = r.seq,
                        "couldn't keep a picture row"
                    );
                }
            }
        });
    }

    /// Reads back what Postgres kept of the picture, once: what was said
    /// here before is numbered after it and written. False when it
    /// couldn't be read: nothing is written until it is (call again).
    /// One writer per database: the numbers are this process's.
    pub async fn picture_load(&self) -> bool {
        if self.0.picture.lock().loaded() {
            return true;
        }
        match self.0.store.picture_load(Utc::now()).await {
            Ok((rows, top)) => {
                let pending = {
                    let mut p = self.0.picture.lock();
                    if p.loaded() {
                        return true;
                    }
                    p.load(rows, top)
                };
                self.picture_write(pending);
                true
            }
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "couldn't read the bosses' picture back"
                );
                false
            }
        }
    }

    /// The newest row's number: what a boss's turn starting now decides on.
    pub fn picture_seq(&self) -> u64 {
        self.0.picture.lock().seq()
    }

    /// `session`'s version for `boss`.
    pub fn picture_version(&self, boss: &str, session: Uuid) -> u64 {
        self.0.picture.lock().version(boss, session)
    }

    /// What touched `session` for `boss` after `basis`, leaving out what
    /// the turn `turn` did itself.
    pub fn picture_since(
        &self,
        boss: &str,
        session: Uuid,
        basis: u64,
        turn: Option<&str>,
    ) -> Vec<Happened> {
        self.0.picture.lock().since(boss, session, basis, turn)
    }

    /// The newest `n` rows touching `session` for `boss`.
    pub fn picture_recent(&self, boss: &str, session: Uuid, n: usize) -> Vec<Happened> {
        self.0.picture.lock().recent(boss, session, n)
    }

    /// The newest `n` rows of `boss`'s across its scope (its DM, facts,
    /// orders).
    pub fn picture_recent_for(&self, boss: &str, n: usize) -> Vec<Happened> {
        self.0.picture.lock().recent_for(boss, n)
    }

    /// The last instruction `boss` sent `session`, while kept.
    pub fn picture_last_instruction(&self, boss: &str, session: Uuid) -> Option<Happened> {
        self.0.picture.lock().last_instruction(boss, session)
    }

    /// Whether `m`, waiting to go into its session, was overtaken: the
    /// person's answer to the question a turn ended on, by that question
    /// passing; a boss's message, since it was written, by the person's own
    /// words there, or as the person's answer is. It is withdrawn, never
    /// delivered, and the boss decides again (its picture has it).
    pub(super) async fn line_overtaken(&self, m: &crate::line::LineMessage) -> bool {
        let Some(s) = m.to_session() else {
            return false;
        };
        // The person's own answer to what has passed.
        if m.asked_turn.is_some_and(|turn| !self.asks_at(s, turn)) {
            return self.withdraw_overtaken(s, m).await.is_some();
        }
        let said = m.kind == crate::line::LineKind::Tell || m.answers_turn();
        if m.from.kind != crate::crew::PartyKind::Manager
            || !said
            || !(self.0.picture.lock().person_since(s, m.at)
                || (m.answers_turn() && !self.still_asks(s, m)))
        {
            return false;
        }
        if self.withdraw_overtaken(s, m).await.is_none() {
            return false;
        }
        // Its boss knows it never went in.
        self.picture_note(
            Note::new(What::Withdrawn, m.text.clone())
                .boss(&m.from.id)
                .session(s),
        );
        true
    }

    /// Withdraws the person's answers that wait for session `s`, whose work
    /// goes on in another.
    pub(super) async fn withdraw_answers(&self, s: Uuid) {
        let waiting = self.0.store.line_waiting().await.unwrap_or_else(|e| {
            tracing::warn!(session = %s, error = format!("{e:#}"), "couldn't read the answers that wait for a handed-off session");
            Vec::new()
        });
        for m in waiting {
            if m.asked_turn.is_some() && m.to_session() == Some(s) {
                self.withdraw_overtaken(s, &m).await;
            }
        }
    }

    /// Withdraws `m`, overtaken before it went into session `s`; None when it
    /// moved on since, or couldn't be.
    async fn withdraw_overtaken(&self, s: Uuid, m: &crate::line::LineMessage) -> Option<()> {
        match self.line_withdraw(m.id).await {
            Ok(withdrawn) => withdrawn.map(|_| {
                tracing::info!(session = %s, message = %m.id, "a message overtaken before it went in was withdrawn");
            }),
            Err(e) => {
                tracing::warn!(session = %s, error = %e, "couldn't withdraw an overtaken message");
                None
            }
        }
    }

    /// Whether what session `s` asks is the question its turn `turn` ended
    /// on.
    pub(super) fn asks_at(&self, s: Uuid, turn: Uuid) -> bool {
        let st = self.0.state.lock();
        let asking = st.records.get(&s).map(|r| r.state) == Some(SessionState::Asking);
        asking && st.asked_turns.get(&s) == Some(&turn)
    }

    /// Whether session `s` still asks what turn-answer `m` answers, at the
    /// same turn end: none kept for it (from before a restart) never does.
    pub(super) fn still_asks(&self, s: Uuid, m: &crate::line::LineMessage) -> bool {
        let kept = self
            .0
            .state
            .lock()
            .lines
            .answers
            .get(&m.id)
            .map(|(_, t)| *t);
        kept.is_some_and(|t| self.asked_mark(s) == Some(t))
    }

    /// The person's own words into session `id` (a prompt, a message from
    /// Desk, an answer to its question).
    pub(super) fn picture_person_said(&self, id: Uuid, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.picture_note(Note::new(What::PersonSaid, text).session(id));
    }

    /// The person answered session `id`'s question from Desk.
    pub(super) fn picture_person_answered(&self, id: Uuid, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.picture_note(Note::new(What::PersonAnswered, text).session(id));
    }

    /// Session `id` wrote to its boss, or asked something.
    pub(super) fn picture_session_said(&self, id: Uuid, what: What, text: &str, message: Uuid) {
        self.picture_note(Note::new(what, text).session(id).message(message));
    }
}

#[cfg(test)]
#[path = "picture_tests.rs"]
mod tests;
