//! What a boss's conversation shows in its Desk DM beside its turns: the
//! person's words it is given, each notice a round gives it as a row of its
//! own (DW-868 §8.1), and its reactions on the person's words. Each is kept
//! once by an id of its own, however often it is given again, by whichever
//! replica gives it.

use eyre::{eyre, Result};
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;
use uuid::Uuid;
use workforce_common::channels::desk::{
    dm_thread_channel, DeliveryKind, DeskMark, DeskPointer, Weight,
};
use workforce_common::session::{
    estimate_tokens, MessageRole, Session, SessionMessage, SessionStore,
};
use workforce_core::origin::MessageOrigin;

use super::person::{row_id, Via};
use super::store::{BossStore, Conversation, Notice, NoticeKind, NoticeState, WorkItem};
use super::work::asks::GIVEN_WITHIN;

/// The most characters a reaction's emoji takes: one emoji, however many
/// code points make it.
const REACTION_CHARS: usize = 16;

/// What encloses a digit, `#` or `*` as a keycap emoji.
const KEYCAP: char = '\u{20E3}';

/// Keeps `message` in the DM of conversation `conversation`, its head and
/// its archive, unless there already: whether its head was without it.
pub(crate) fn keep_once(
    sessions: &dyn SessionStore,
    conversation: Uuid,
    message: &SessionMessage,
) -> Result<bool> {
    let sid = conversation.to_string();
    let head = || {
        sessions
            .get(&sid)?
            .ok_or_else(|| eyre!("the boss conversation's session {sid} is gone"))
    };
    keep_once_on(sessions, head, message).map(|(_, new)| new)
}

/// [`keep_once`] where the person said what `message` is about, `via`, in
/// `c`'s Desk DM: in the thread on its message, made when it has none yet,
/// for words said in one, else in the DM. The session it is kept in, and
/// whether its head was without it.
pub(crate) fn keep_once_where(
    sessions: &dyn SessionStore,
    c: &Conversation,
    via: Via<'_>,
    message: &SessionMessage,
) -> Result<(String, bool)> {
    match via {
        Via::Thread(parent) => keep_once_on(
            sessions,
            || sessions.get_or_create(&dm_thread_channel(parent), &c.key.person, &c.key.agent),
            message,
        ),
        Via::Desk | Via::Slack => {
            keep_once(sessions, c.id, message).map(|new| (c.id.to_string(), new))
        }
    }
}

/// [`keep_once`] in the conversation whose head `head` reads.
fn keep_once_on(
    sessions: &dyn SessionStore,
    head: impl Fn() -> Result<Session>,
    message: &SessionMessage,
) -> Result<(String, bool)> {
    let current = head()?;
    let new = !current.messages.iter().any(|m| m.id == message.id);
    let kept = match new {
        true => crate::desk_surface::save_on_head(sessions, &head, message)?,
        false => current.id,
    };
    if sessions.read_archive_message(&kept, &message.id)?.is_none() {
        if let Err(e) = sessions.append_to_archive(&kept, message) {
            tracing::warn!(session = %kept, error = %e, "archiving a row of a boss's conversation");
        }
    }
    Ok((kept, new))
}

/// Shows `given`, notices of conversation `conversation` a round gave it,
/// in its DM, each its own row: the person's words have theirs already.
pub(crate) fn show(
    sessions: &dyn SessionStore,
    conversation: Uuid,
    given: &[Notice],
) -> Result<()> {
    given
        .iter()
        .filter(|n| n.notice.kind != NoticeKind::Person && !pointed(n))
        .try_for_each(|n| keep_once(sessions, conversation, &row(conversation, n)).map(drop))
}

/// How much notice `n`'s row matters: as its kind does, but a watch that
/// ended as it was waited for is routine, a channel's as what it tells of
/// ([`super::channels::weight`]), and the line saying once that the boss
/// now follows the person's update settings is for them to see.
pub(crate) fn weight(n: &Notice) -> Weight {
    match (n.notice.kind, n.ended_well) {
        (NoticeKind::WatchEnd, Some(true)) => Weight::Routine,
        (NoticeKind::Channel, _) => super::channels::weight(&n.notice.dedupe),
        (NoticeKind::Preference, _) if n.notice.dedupe == super::updates::FOLLOWING => {
            Weight::Important
        }
        (kind, _) => kind.weight(),
    }
}

/// Notice `n`'s row in conversation `conversation`: its whole text as the
/// person reads it, marked a notice of its kind, never the model's history
/// and never for the person's attention; one of a channel's points to it.
fn row(conversation: Uuid, n: &Notice) -> SessionMessage {
    let text = workforce_common::financial::scrubbed(
        &workforce_agent::security::external_content::unfenced(&n.notice.text),
    );
    SessionMessage {
        id: Uuid::new_v5(&conversation, format!("notice:{}", n.seq).as_bytes()).to_string(),
        role: MessageRole::Assistant,
        tokens: estimate_tokens(&text),
        content: text,
        desk: Some(DeskMark {
            delivery: Some(DeliveryKind::Notice),
            noticed: true,
            notice: Some(n.notice.kind.as_str().to_string()),
            weight: Some(weight(n)),
            pointer: pointer(n),
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

/// The channel a notice of main's from one of its channels points to.
fn pointer(n: &Notice) -> Option<DeskPointer> {
    n.notice
        .about
        .as_deref()
        .filter(|_| n.notice.kind == NoticeKind::Channel)
        .and_then(super::channels::about_channel)
        .map(|channel| DeskPointer {
            conversation: channel.to_string(),
            updates: 1,
            item_id: None,
        })
}

/// Whether notice `n` is what a channel told or asked the person, which
/// main's DM shows by a line of its own ([`super::channels::point`]).
fn pointed(n: &Notice) -> bool {
    n.notice.kind == NoticeKind::Channel
        && super::channels::event_of(&n.notice.dedupe).is_some_and(super::channels::pointed)
}

/// Whether `text` is one emoji, as a reaction is: one character as it is
/// shown, made only of emoji and the parts that join them (a skin tone, a
/// joiner, a keycap), with no letters and something beyond plain text.
pub(crate) fn is_emoji(text: &str) -> bool {
    text.chars().count() <= REACTION_CHARS
        && text.graphemes(true).count() == 1
        && text
            .chars()
            .all(|c| c.is_emoji_char_or_emoji_component() && !c.is_alphabetic())
        && text
            .chars()
            .any(|c| (c.is_emoji_char() && !c.is_ascii()) || c == KEYCAP)
}

/// What became of a boss's reaction.
#[derive(Debug)]
pub(crate) enum Reacted {
    /// Kept as its row where the words were said, in the DM or a thread of
    /// it: in the session `session`, and whether it was new there.
    Kept {
        row: Box<SessionMessage>,
        new: bool,
        session: String,
        thread: Option<String>,
    },
    /// The running turn was given none of the person's words.
    NothingGiven,
    /// The words were written in Slack, which shows no reaction of the
    /// boss's: they are answered in words.
    InSlack,
}

/// The person's words conversation `conversation`'s running turn was given
/// last where the boss names `place` ([`Via::said_in`]), or anywhere when
/// it names none.
pub(crate) async fn last_given(
    store: &dyn BossStore,
    conversation: Uuid,
    place: Option<&str>,
) -> Result<Option<Notice>> {
    Ok(last_of(&words_given(store, conversation).await?, place))
}

/// The person's words, here and elsewhere, pending for conversation
/// `conversation` or given it lately: what [`last_of`] and
/// [`answered_on_card`] read.
pub(crate) async fn words_given(store: &dyn BossStore, conversation: Uuid) -> Result<Vec<Notice>> {
    let since = store.now().await? - GIVEN_WITHIN;
    store.person_words(conversation, since).await
}

/// Of `words` ([`words_given`]), those in the DM given last where `place`
/// names ([`last_given`]).
pub(crate) fn last_of(words: &[Notice], place: Option<&str>) -> Option<Notice> {
    words
        .iter()
        .filter(|n| n.notice.kind == NoticeKind::Person && n.state == NoticeState::Given)
        .filter(|n| {
            place.is_none_or(|place| {
                Via::of_dedupe(&n.notice.dedupe).is_some_and(|(via, _)| via.said_in(place))
            })
        })
        .max_by_key(|n| n.seq)
        .cloned()
}

/// Where the person's words came from that `c`'s boss answers, telling them
/// something: those of the asks `named`; naming none, those given to its
/// running turn where `place` names, or anywhere, of the asks `held` when it
/// answers any, else those of `held`. None when they came from several
/// places, or where one did isn't known.
pub(crate) async fn answered_origin(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    c: &Conversation,
    (named, held): (&[WorkItem], &[WorkItem]),
    place: Option<&str>,
) -> Option<MessageOrigin> {
    use super::work::asks::{given_this_turn, words_key};
    let given = match named {
        [] => words_given(store, c.id)
            .await
            .inspect_err(|e| unread_origin(c, e))
            .ok()?,
        _ => Vec::new(),
    };
    let mut keys: Vec<&str> = given
        .iter()
        .filter(|n| given_this_turn(c, n))
        .map(|n| n.notice.dedupe.as_str())
        .filter(|key| {
            place.is_none_or(|place| Via::of_dedupe(key).is_some_and(|(via, _)| via.said_in(place)))
        })
        .filter(|key| held.is_empty() || held.iter().any(|ask| words_key(ask) == Some(*key)))
        .collect();
    if keys.is_empty() {
        let asks = if named.is_empty() { held } else { named };
        keys = asks
            .iter()
            .map(|ask| words_key(ask).unwrap_or_default())
            .collect();
    }
    let mut origins = keys.into_iter().map(|key| said_from(sessions, c, key));
    let first = origins.next()??;
    origins.all(|o| o == Some(first)).then_some(first)
}

/// Where the person's words keyed `key` ([`Via::of_dedupe`]) came from, as
/// the row they are kept in says, in the DM of `c`'s family or the thread
/// of it they were said in.
pub(crate) fn said_from(
    sessions: &dyn SessionStore,
    c: &Conversation,
    key: &str,
) -> Option<MessageOrigin> {
    let (via, id) = Via::of_dedupe(key)?;
    let head = match via.thread() {
        Some(parent) => sessions
            .find(&dm_thread_channel(parent), &c.key.person)
            .map(|head| head.map(|head| head.id)),
        None => Ok(Some(c.root().to_string())),
    };
    let row = row_id(c.root(), id);
    head.and_then(|head| match head {
        Some(head) => crate::desk_surface::message_in_chain(sessions, &head, &row),
        None => Ok(None),
    })
    .inspect_err(|e| unread_origin(c, e))
    .ok()
    .flatten()
    .and_then(|(_, entry)| entry.origin)
}

fn unread_origin(c: &Conversation, e: &eyre::Report) {
    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "where the words a boss answers came from couldn't be read");
}

/// What the person's doing on Desk's buttons is kept by: their answer, drop
/// or Done on an item, or their taking it back, and their accepting or
/// dismissing a card.
const CARD_ANSWERS: [&str; 2] = ["item:", "suggestion:"];

/// Whether `c`, a Watch, was given in its running turn, or the turn it
/// answers for, the person's answer on one of its cards ([`CARD_ANSWERS`])
/// of `words` ([`words_given`]): what it tells them then answers them, as
/// their words in the DM are (DW-1302 §3.2). Their doing in a session it
/// runs is no answer to it, nor is any of theirs elsewhere to main or a
/// thread, which answer only their words in the DM.
pub(crate) fn answered_on_card(c: &Conversation, words: &[Notice]) -> bool {
    c.is_watch()
        && words.iter().any(|n| {
            n.notice.kind == NoticeKind::PersonElsewhere
                && CARD_ANSWERS.iter().any(|p| n.notice.dedupe.starts_with(p))
                && super::work::asks::in_this_turn(c, n)
        })
}

/// Keeps `emoji`, the boss's reaction, on the person's message `c`'s
/// running turn was given last where `place` names, or anywhere: in its DM,
/// or the thread of it they wrote it in. A message that started its thread
/// is shown in the DM, so it is reacted to there. The reaction is the whole
/// answer to it, so its ask is done.
pub(crate) async fn react(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    c: &Conversation,
    emoji: &str,
    place: Option<&str>,
) -> Result<Reacted> {
    let Some(given) = last_given(store, c.id, place).await? else {
        return Ok(Reacted::NothingGiven);
    };
    let dedupe = &given.notice.dedupe;
    let Some((via, id)) = Via::of_dedupe(dedupe) else {
        return Ok(Reacted::NothingGiven);
    };
    let (via, on) = match via {
        Via::Slack => return Ok(Reacted::InSlack),
        Via::Thread(parent) if parent == id => (Via::Desk, parent.to_string()),
        Via::Thread(_) | Via::Desk => (via, row_id(c.root(), id)),
    };
    let reaction = reaction(c.id, &on, emoji);
    let (session, new) = keep_once_where(sessions, c, via, &reaction)?;
    super::work::asks::answered(store, c, dedupe, &super::work::asks::reacted(emoji)).await?;
    Ok(Reacted::Kept {
        row: Box::new(reaction),
        new,
        session,
        thread: via.thread().map(str::to_string),
    })
}

/// The row of `emoji`, a reaction on the DM's message `on` in conversation
/// `conversation`: one per message and emoji, however often it is made.
fn reaction(conversation: Uuid, on: &str, emoji: &str) -> SessionMessage {
    SessionMessage {
        id: Uuid::new_v5(&conversation, format!("reaction:{on}:{emoji}").as_bytes()).to_string(),
        role: MessageRole::Assistant,
        tokens: estimate_tokens(emoji),
        content: emoji.to_string(),
        desk: Some(DeskMark {
            reacts_to: Some(on.to_string()),
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

#[cfg(test)]
mod tests;
