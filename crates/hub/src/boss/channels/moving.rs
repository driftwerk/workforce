//! The person's words in main about one channel's work, moved there
//! (DW-927 §5.3): kept in the channel under the same ids with the boss's
//! words to them, a line in main pointing there, and the channel handed
//! them. Main offers the move on a card, does it, or never does, as the
//! person's settings say.

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::DeskMark;
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_desk::open_item::OpenItem;

use super::named;
use crate::boss::store::{ChannelState, Conversation, NewNotice, NoticeKind};
use crate::boss::{dm, Bosses};
use crate::desk_crew::CrewHub;

/// The answer on a move card that moves the words.
pub(crate) const MOVE: &str = "Move it there";
/// The answer on a move card that keeps them in main.
pub(crate) const KEEP: &str = "Keep here";

/// What every move card's key starts with, for Desk to draw it as one.
const CARD_PREFIX: &str = "channel-move:";

/// How often main's DM is rewritten, another write to it coming first.
const TRIES: usize = 3;

/// The key of the card offering to move main's row `message` into the
/// channel `channel`.
pub(crate) fn card_key(channel: Uuid, message: &str) -> String {
    format!("{CARD_PREFIX}{channel}:{message}")
}

/// The channel and row of main a move card keyed `key` is about.
pub(crate) fn card_of(key: &str) -> Option<(Uuid, &str)> {
    let (channel, message) = key.strip_prefix(CARD_PREFIX)?.split_once(':')?;
    Some((channel.parse().ok()?, message))
}

/// The channel and row of main `answer` to the card keyed `key`, one of
/// `options`, moves: none for an answer that keeps them.
pub(crate) fn moving<'a>(
    key: &'a str,
    options: &[String],
    answer: &str,
) -> Option<(Uuid, &'a str)> {
    let answer = answer.trim();
    (options
        .iter()
        .any(|o| o.trim().eq_ignore_ascii_case(answer))
        && answer.eq_ignore_ascii_case(MOVE))
    .then(|| card_of(key))
    .flatten()
}

/// Moves main's row `message`, the person's words, into `channel`, with the
/// boss's words to them after it: kept in the channel under the same ids,
/// the channel handed them, and in main one line pointing there. Each step
/// is idempotent, so a move cut short is finished by doing it again, and a
/// channel closed meanwhile is reopened, as writing in it would. What the
/// channel is named.
pub(crate) async fn moved(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    channel: &Conversation,
    message: &str,
) -> Result<String> {
    let main = channel.root();
    let name = named(bosses.store.as_ref(), channel).await?;
    let dm = sessions
        .get(&main.to_string())?
        .ok_or_else(|| eyre!("main's DM {main} is gone"))?;
    let Some(rows) = words(&dm.messages, message) else {
        return match moved_already(&dm.messages, message, channel.id) {
            true => Ok(name),
            false => Err(eyre!("the person's words {message} are no longer in main")),
        };
    };
    let store = bosses.store.as_ref();
    if channel
        .child
        .as_ref()
        .is_some_and(|c| c.state != ChannelState::Open)
    {
        store
            .set_channel_state(channel.id, ChannelState::Open)
            .await?;
    }
    for row in &rows {
        dm::keep_once(sessions, channel.id, row)?;
    }
    let notice = NewNotice {
        conversation: channel.id,
        kind: NoticeKind::Handed,
        source: "hub".into(),
        about: Some(super::about(main)),
        dedupe: format!("moved:{message}"),
        text: format!(
            "The person wrote this in main, and it was moved here for you: {}",
            rows[0].content
        ),
        at: store.now().await?,
    };
    if store.record(&notice).await?.is_some() {
        bosses.bus.kick(channel.id).await;
    }
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    rewritten(sessions, main, &ids, channel.id, &name)?;
    Ok(name)
}

/// The person's row `message` of main's DM `rows`, and the boss's words to
/// the person after it until they wrote again: what a move takes. `None`
/// when it is no words of theirs there.
fn words(rows: &[SessionMessage], message: &str) -> Option<Vec<SessionMessage>> {
    let at = rows
        .iter()
        .position(|m| m.id == message && m.role == MessageRole::User && moved_to(m).is_none())?;
    Some(
        std::iter::once(rows[at].clone())
            .chain(
                rows[at + 1..]
                    .iter()
                    .take_while(|m| m.role != MessageRole::User)
                    .filter(|m| told(m))
                    .cloned(),
            )
            .collect(),
    )
}

/// Whether `m` is the boss's own words to the person.
fn told(m: &SessionMessage) -> bool {
    m.tool_data.is_none() && m.desk.as_ref().is_some_and(|d| d.told)
}

/// The channel the row `m` was moved to, when it was.
fn moved_to(m: &SessionMessage) -> Option<&str> {
    m.desk.as_ref().and_then(|d| d.moved.as_deref())
}

/// Whether main's row `message` was moved to `channel` already.
fn moved_already(rows: &[SessionMessage], message: &str, channel: Uuid) -> bool {
    rows.iter()
        .any(|m| m.id == message && moved_to(m) == Some(channel.to_string().as_str()))
}

/// Main's DM with the rows `ids` moved to `channel`, named `name`: the
/// first, the person's words, a line pointing there, the boss's words to
/// them gone.
fn rewritten(
    sessions: &dyn SessionStore,
    main: Uuid,
    ids: &[&str],
    channel: Uuid,
    name: &str,
) -> Result<()> {
    let Some((first, rest)) = ids.split_first() else {
        return Ok(());
    };
    for _ in 0..TRIES {
        let mut dm = sessions
            .get(&main.to_string())?
            .ok_or_else(|| eyre!("main's DM {main} is gone"))?;
        dm.messages.retain(|m| !rest.contains(&m.id.as_str()));
        for m in dm.messages.iter_mut().filter(|m| m.id == *first) {
            let text = format!("Moved to {name}.");
            m.tokens = estimate_tokens(&text);
            m.content = text;
            m.desk = Some(DeskMark {
                moved: Some(channel.to_string()),
                ..m.desk.clone().unwrap_or_default()
            });
        }
        if sessions.save_if_current(&dm, &[])? {
            return Ok(());
        }
    }
    eyre::bail!("main's DM kept changing as the person's words were moved out of it")
}

impl CrewHub {
    /// What the person is told of their `answer` to `closed`, a move card
    /// they settled: none when it is no such card, or keeps their words.
    pub(crate) async fn move_answer(
        &self,
        closed: &OpenItem,
        answer: &str,
    ) -> Option<Result<String, String>> {
        let (channel, message) = moving(&closed.dedupe_key, &closed.options, answer)?;
        let made = async {
            let bosses = self.bosses().ok_or_else(|| eyre!("Desk is not running"))?;
            let (service, _) = self
                .overseer_named(&closed.boss)
                .ok_or_else(|| eyre!("the boss {} isn't running", closed.boss))?;
            let channel = bosses
                .store
                .conversation(channel)
                .await?
                .ok_or_else(|| eyre!("the channel {channel} is gone"))?;
            moved(bosses, service.sessions.as_ref(), &channel, message).await
        };
        Some(match made.await {
            Ok(name) => Ok(format!("Moved to {name}.")),
            Err(e) => {
                tracing::warn!(card = %closed.id, error = %format!("{e:#}"), "the person's words weren't moved to the channel");
                if let Err(e) = self.desk().store().item_reopen(closed.id).await {
                    tracing::warn!(error = %format!("{e:#}"), "a move card whose answer wasn't kept wasn't opened again");
                }
                Err("Desk couldn't move it just now. Try again.".into())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_card_names_its_channel_and_row_and_moves_only_on_its_answer() {
        let channel = Uuid::new_v4();
        let key = card_key(channel, "row-1");
        assert_eq!(card_of(&key), Some((channel, "row-1")));
        let options = vec![MOVE.to_string(), KEEP.to_string()];
        assert_eq!(
            moving(&key, &options, " move it there "),
            Some((channel, "row-1"))
        );
        assert_eq!(moving(&key, &options, KEEP), None);
        assert_eq!(moving("ask:x", &options, MOVE), None);
    }
}
