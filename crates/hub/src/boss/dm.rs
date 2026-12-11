//! What a boss's conversation shows in its Desk DM beside its turns: the
//! person's words it is given, and each notice a round gives it as a row of
//! its own (DW-868 §8.1). Each is kept once by an id of its own, however
//! often it is given again, by whichever replica gives it.

use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::{DeliveryKind, DeskMark};
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};

use super::store::{Notice, NoticeKind};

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
    let current = head()?;
    let new = !current.messages.iter().any(|m| m.id == message.id);
    let kept = match new {
        true => crate::desk_surface::save_on_head(sessions, head, message)?,
        false => current.id,
    };
    if sessions.read_archive_message(&kept, &message.id)?.is_none() {
        if let Err(e) = sessions.append_to_archive(&kept, message) {
            tracing::warn!(session = %kept, error = %e, "archiving a row of a boss's conversation");
        }
    }
    Ok(new)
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
        .filter(|n| n.notice.kind != NoticeKind::Person)
        .try_for_each(|n| keep_once(sessions, conversation, &row(conversation, n)).map(drop))
}

/// Notice `n`'s row in conversation `conversation`: its whole text as the
/// person reads it, marked a notice of its kind, never the model's history
/// and never for the person's attention.
fn row(conversation: Uuid, n: &Notice) -> SessionMessage {
    let text = workforce_common::redact::redact_secrets(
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
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

#[cfg(test)]
mod tests;
