//! The person's newer word, checked at send (DW-868 §5.4): the person can
//! speak while the boss is mid-run and can't hear them yet (a Codex run
//! takes no input once started; even Claude Code reads a follow-up only
//! after its current step). What the boss sends, starts or changes in that
//! window would act on a picture the person has just changed, so it isn't
//! done: the tool result quotes their words, and the boss decides again.
//!
//! It is never a repeat filter and never looks at what the boss said: only
//! the person's words the model hasn't seen hold an action, and once it has
//! them (they are given to its turn here) the next attempt goes through.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::store::{BossStore, Notice, NoticeKind};

/// The person's words among `words` (their notices the model may not have
/// seen) that bear on an action on `about`: everything they said to the
/// boss itself, and what they did elsewhere about one of `about`.
pub fn bearing<'a>(words: &'a [Notice], about: &[String]) -> Vec<&'a Notice> {
    words
        .iter()
        .filter(|n| match n.notice.kind {
            NoticeKind::Person => true,
            NoticeKind::PersonElsewhere => {
                n.notice.about.as_ref().is_some_and(|a| about.contains(a))
            }
            _ => false,
        })
        .collect()
}

/// What the boss is told when `words` hold its action back: their words,
/// quoted as the inbox keeps them, and that it decides again.
pub fn said(person: &str, words: &[&Notice]) -> String {
    let quoted = words
        .iter()
        .map(|n| n.notice.text.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "Not sent: {person} wrote since you decided this:\n{quoted}\nDecide again with that in mind; nothing was done, and you won't be given these words again."
    )
}

/// The turn of a conversation the store numbers `n`: the id its runner
/// gives notices under, and settles or releases them by.
pub fn turn_id(conversation: Uuid, n: i64) -> String {
    format!("{conversation}:{n}")
}

/// Ends the id what a turn answers for is given under ([`answering`]).
pub const ANSWERING: &str = ":answering";

/// The id `turn` is given what the turn it answers for was given under.
pub fn answering(turn: &str) -> String {
    format!("{turn}{ANSWERING}")
}

/// Whether notices given as `given` went to `turn` or one of its
/// follow-ups.
pub fn given_to_turn(given: &str, turn: &str) -> bool {
    given
        .strip_prefix(turn)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// The person's words bearing on an action on `about` that the boss of
/// `conversation` hadn't seen when its call began (`since`, on the store's
/// clock).
pub async fn unseen(
    store: &dyn BossStore,
    conversation: Uuid,
    since: DateTime<Utc>,
    about: &[String],
) -> eyre::Result<Vec<Notice>> {
    let words = store.person_words(conversation, since).await?;
    Ok(bearing(&words, about).into_iter().cloned().collect())
}

/// Gives `words` to `conversation`'s running turn, which reads them in the
/// result of its call.
pub async fn heard(
    store: &dyn BossStore,
    conversation: Uuid,
    words: &[Notice],
) -> eyre::Result<()> {
    if let Some(c) = store.conversation(conversation).await? {
        let seqs: Vec<i64> = words.iter().map(|n| n.seq).collect();
        store.give(conversation, &seqs, &c.latest_turn()).await?;
    }
    Ok(())
}

/// What the boss of `conversation` hasn't [`unseen`], [`heard`] now. None
/// when there is none.
pub async fn check(
    store: &dyn BossStore,
    conversation: Uuid,
    since: DateTime<Utc>,
    about: &[String],
) -> eyre::Result<Option<Vec<Notice>>> {
    let held = unseen(store, conversation, since, about).await?;
    if held.is_empty() {
        return Ok(None);
    }
    heard(store, conversation, &held).await?;
    Ok(Some(held))
}

#[cfg(test)]
mod tests;
