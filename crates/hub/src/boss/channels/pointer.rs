//! What main's DM shows of what its channels told or asked the person
//! (DW-927 §6): a line pointing to the channel, written by the hub at once
//! with no model call, as the person's settings let it. Lines one after
//! another for one channel fold into one. Main's roundup lines about a
//! channel's sessions are kept in that channel too.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use uuid::Uuid;
use workforce_common::channels::desk::{DeliveryKind, DeskMark, DeskPointer};
use workforce_common::oversight::{Cadence, Pointers};
use workforce_common::session::{estimate_tokens, MessageRole, SessionMessage, SessionStore};
use workforce_desk::update_cadence::{gate, quiet_now, Gate, Roundup, Saying};

use super::{named, Event, LINE_SHOWN};
use crate::boss::store::{BossStore, Child, Conversation, NoticeKind};
use crate::boss::{dm, person, work};
use crate::desk_surface::Outbox;

/// How often a fold is tried, another write to main's DM coming first.
const TRIES: usize = 3;

/// Whether `event` gets a line in main by `pointers`: what a channel asked
/// the person, and with lines on what it told them too.
fn shown(event: Event, pointers: Pointers) -> bool {
    matches!(
        (event, pointers),
        (Event::Needs, Pointers::Line | Pointers::Needs) | (Event::Told, Pointers::Line)
    )
}

/// Whether a channel's `event` is told main's DM by a line of its own, so
/// its notice there shows no row.
pub(crate) fn pointed(event: Event) -> bool {
    matches!(event, Event::Needs | Event::Told)
}

/// What a channel told or asked the person, weighed as `saying`, its
/// `event` once for `key` with the first line of `text`, asked on the
/// needs-you card `card` when it asked on one.
pub(crate) struct Said<'a> {
    pub event: Event,
    pub key: &'a str,
    pub text: &'a str,
    pub saying: Saying,
    pub card: Option<Uuid>,
}

/// Points main's DM to what `child`, a channel, said, when `cadence` lets
/// it come now at `now` in `tz`: what it holds for the roundup the roundup
/// tells. A pointer never notifies by itself, and a thread, the person's
/// own place, gets none. The line, when this call kept it as a row of its
/// own rather than folding it into the one before.
pub(crate) async fn point(
    store: &dyn BossStore,
    outbox: Outbox<'_>,
    child: &Conversation,
    said: &Said<'_>,
    cadence: &Cadence,
    (now, tz): (DateTime<Utc>, Tz),
) -> Result<Option<String>> {
    let now_shown = shown(said.event, cadence.pointers)
        && matches!(
            gate(said.saying, cadence, quiet_now(cadence, now, &tz)),
            Gate::Now { .. }
        );
    if child.child.as_ref().is_none_or(Child::is_thread) || !now_shown {
        return Ok(None);
    }
    let name = named(store, child).await?;
    let line = work::clip(said.text.lines().next().unwrap_or_default(), LINE_SHOWN);
    let line = match said.event {
        Event::Needs => format!("needs you: {line}"),
        _ => line,
    };
    let main = child.root();
    let id = Uuid::new_v5(
        &main,
        format!("pointer:{}:{}:{}", child.id, said.event.as_str(), said.key).as_bytes(),
    )
    .to_string();
    let sessions = outbox.sessions;
    let at = Pointing {
        id: &id,
        channel: child.id,
        card: said.card,
    };
    let (kept, new) = match folded(sessions, main, &at, &name, &line)? {
        Some(kept) => (kept, None),
        None => {
            let text = format!("{name} · {line}");
            let new = dm::keep_once(sessions, main, &row(&at, 1, text.clone()))?;
            (main.to_string(), new.then_some(text))
        }
    };
    let delivered = crate::desk_surface::Delivered {
        session_id: kept,
        message_id: id,
    };
    crate::desk_surface::signal(
        outbox,
        &child.key.person,
        &person::told_target(None),
        &delivered,
        DeliveryKind::Notice,
    )
    .await;
    Ok(new)
}

/// A row of main's DM `id` pointing to `channel`, carrying the buttons of
/// the needs-you `card` when it is one's.
struct Pointing<'a> {
    id: &'a str,
    channel: Uuid,
    card: Option<Uuid>,
}

/// Folds the line `line` of the channel `at` points to, named `name`, into
/// the last row of main's DM when that points to the same channel: the row
/// takes `at`'s id and card and counts one more. The session it was kept
/// in, once kept; `None` when the last row is no pointer to it.
fn folded(
    sessions: &dyn SessionStore,
    main: Uuid,
    at: &Pointing<'_>,
    name: &str,
    line: &str,
) -> Result<Option<String>> {
    let (id, channel) = (at.id, at.channel);
    for _ in 0..TRIES {
        let Some(mut dm) = sessions.get(&main.to_string())? else {
            return Ok(None);
        };
        if dm.messages.iter().any(|m| m.id == id) {
            return Ok(Some(dm.id));
        }
        let Some(last) = dm.messages.last_mut() else {
            return Ok(None);
        };
        let Some(updates) = last
            .desk
            .as_ref()
            .filter(|d| d.notice.is_none())
            .and_then(|d| d.pointer.as_ref())
            .filter(|p| p.conversation == channel.to_string())
            .map(|p| p.updates + 1)
        else {
            return Ok(None);
        };
        *last = row(
            at,
            updates,
            format!("{name} · {updates} updates · last: {line}"),
        );
        if sessions.save_if_current(&dm, &[])? {
            return Ok(Some(dm.id));
        }
    }
    eyre::bail!("main's DM kept changing as a channel's line was folded into it")
}

/// The row `at`, standing for `updates` of its channel's, saying `text`.
fn row(at: &Pointing<'_>, updates: u32, text: String) -> SessionMessage {
    SessionMessage {
        id: at.id.to_string(),
        role: MessageRole::Assistant,
        tokens: estimate_tokens(&text),
        content: text,
        desk: Some(DeskMark {
            delivery: Some(DeliveryKind::Notice),
            noticed: true,
            notify: Some(false),
            pointer: Some(DeskPointer {
                conversation: at.channel.to_string(),
                updates,
                item_id: at.card,
            }),
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    }
}

/// Keeps each line of `roundup`, `main`'s posted as its row `row`, that is
/// about a session one of its channels is charged with in that channel
/// too, so the channel's history reads whole: once each, however often it
/// is posted.
pub(crate) async fn roundup_lines(
    store: &dyn BossStore,
    sessions: &dyn SessionStore,
    main: &Conversation,
    row: Uuid,
    roundup: &Roundup,
) -> Result<()> {
    for said in roundup.sections.iter().flat_map(|s| &s.lines) {
        let Some(session) = &said.session else {
            continue;
        };
        let Some(charge) = store
            .charged_to(&session.session_id)
            .await?
            .filter(|c| c.root == main.id && c.conversation != main.id)
        else {
            continue;
        };
        let text = match said.body.as_str() {
            "" => said.headline.clone(),
            body => format!("{} {body}", said.headline),
        };
        let line = SessionMessage {
            id: Uuid::new_v5(
                &row,
                format!("{}:{}", charge.conversation, session.session_id).as_bytes(),
            )
            .to_string(),
            role: MessageRole::Assistant,
            tokens: estimate_tokens(&text),
            content: text,
            desk: Some(DeskMark {
                delivery: Some(DeliveryKind::Update),
                noticed: true,
                notice: Some(NoticeKind::Roundup.as_str().to_string()),
                weight: Some(NoticeKind::Roundup.weight()),
                ..DeskMark::default()
            }),
            ..SessionMessage::user("", None, None, None)
        };
        dm::keep_once(sessions, charge.conversation, &line)?;
    }
    Ok(())
}
