//! Work channels switched off and on again (DW-927 §10). Off, each channel
//! with work of its own pauses, and once its turn is over gives its work
//! and the sessions on it back to main, which is told. On again, each takes
//! back what main still holds of it, is told what main said meanwhile, and
//! goes on. Threads of the DM are untouched. Every step is read from the
//! settings and the store on each pass and taken by one caller, so any
//! replica, any number of times, leaves the family the same.

use eyre::Result;
use workforce_common::session::SessionStore;

use super::{said, tell_main, Event};
use crate::boss::store::{ChannelState, Conversation, NewNotice, NoticeKind, PauseWhy};
use crate::boss::Bosses;
use crate::conversation_seed::SeedScope;

/// Why a channel isn't opened or handed work while channels are off.
pub(crate) const OFF: &str =
    "Work channels are off: this work stays with you in main until the person turns them on.";

/// Brings `main`'s channels to what `on` says: paused with their work back
/// in main when off, back at their work when on.
pub(crate) async fn switched(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
    on: bool,
) -> Result<()> {
    if main.child.is_some() {
        return Ok(());
    }
    for child in bosses.store.children(main.id, false).await? {
        if child.child.as_ref().is_some_and(|c| c.item.is_some()) {
            match on {
                true => back(bosses, sessions, &child).await?,
                false => off(bosses, &child).await?,
            }
        }
    }
    Ok(())
}

/// Pauses `child`, and once no turn of its runs, gives its open work and
/// the sessions on it back to main, telling main what came back.
async fn off(bosses: &Bosses, child: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    if child
        .pause
        .as_ref()
        .is_none_or(|p| p.why != PauseWhy::Channels)
    {
        store.pause(child.id, PauseWhy::Channels, None).await?;
    }
    let Some(item) = child
        .child
        .as_ref()
        .filter(|c| c.state == ChannelState::Open)
        .and_then(|c| c.item)
    else {
        return Ok(());
    };
    if store.tally(child.id).await?.given > 0 {
        return Ok(());
    }
    let Some(work) = store.item(item).await? else {
        return Ok(());
    };
    if !store.hand_from(item, Some(child.id), child.root()).await? {
        return Ok(());
    }
    let said = format!(
        "“{}” and the sessions on it are yours again while channels are off: carry it on in main.",
        work.title
    );
    let key = store.now().await?.timestamp_millis().to_string();
    tell_main(bosses, child, Event::Off, &key, &said).await
}

/// Lifts `child`'s pause for channels off: its work back first while main
/// still acts on it and it is open, its archive clock started again when it
/// is done, then what main said meanwhile told it.
async fn back(bosses: &Bosses, sessions: &dyn SessionStore, child: &Conversation) -> Result<()> {
    let store = bosses.store.as_ref();
    let Some(kid) = child.child.as_ref().filter(|_| {
        child
            .pause
            .as_ref()
            .is_some_and(|p| p.why == PauseWhy::Channels)
    }) else {
        return Ok(());
    };
    let item = match kid.item {
        Some(item) => store.item(item).await?,
        None => None,
    };
    let open = kid.state == ChannelState::Open && item.as_ref().is_some_and(|i| i.state.is_open());
    if let Some(item) = item.as_ref().filter(|_| open) {
        store.hand_from(item.id, None, child.id).await?;
    }
    if kid.state == ChannelState::Done {
        store.done_again(child.id).await?;
    }
    let Some(lifted) = store.resume(child.id, &[PauseWhy::Channels]).await? else {
        return Ok(());
    };
    if !open {
        return Ok(());
    }
    let meanwhile = said(sessions, kid.parent, Some(lifted.at), SeedScope::Main)?;
    let back = format!(
        "Work channels were off from {} until now, and main carried this work on meanwhile.",
        lifted.at.format("%Y-%m-%d %H:%M UTC")
    );
    store
        .record(&NewNotice {
            conversation: child.id,
            kind: NoticeKind::Handed,
            source: "hub".into(),
            about: item.map(|i| format!("item:{}", i.id)),
            dedupe: format!("channel:back:{}", lifted.at.timestamp_millis()),
            text: [Some(back), meanwhile]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n\n"),
            at: store.now().await?,
        })
        .await?;
    bosses.bus.kick(child.id).await;
    Ok(())
}
