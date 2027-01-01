//! A family's standing children kept up whatever the person's `channels`
//! setting says (DW-1231 §3.5): the setting no longer switches anything.
//! The Watch always stands beside a person's own main conversation
//! (DW-1302 §3.2), opened again when it was closed and back from a pause
//! an earlier build put on with channels off; a helper an earlier build
//! paused or closed as a channel is taken up again. Every step is read
//! from the store on each pass and taken by one caller, so any replica,
//! any number of times, leaves the family the same.

use eyre::Result;
use workforce_common::session::SessionStore;

use crate::boss::store::{ChannelState, Conversation, PauseWhy};
use crate::boss::Bosses;

/// Keeps up `main`'s Watch, made or opened again when it keeps one
/// ([`super::keeps_watch`]) and handed what of main's pending notices is
/// its lane, however main stands, so a paused main never holds it back;
/// its helpers an earlier build left as channels,
/// and its ended helpers that hold a question still open, ended again so
/// it is asked of main ([`crate::boss::BossStore::helpers_left`]).
pub(crate) async fn kept_up(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    main: &Conversation,
) -> Result<()> {
    if main.child.is_some() {
        return Ok(());
    }
    let children = bosses.store.children(main.id, false).await?;
    for child in &children {
        match child.child.as_ref() {
            Some(c) if c.watch => watch_back(bosses, child).await?,
            Some(c) if c.helper => helper_back(bosses, child).await?,
            _ => {}
        }
    }
    let lapsed = super::claims_lapsed(bosses, bosses.store.now().await?);
    for helper in bosses.store.helpers_left(main.id, lapsed).await? {
        crate::boss::helpers::ended(bosses, &helper).await?;
    }
    if !super::keeps_watch(main) {
        return Ok(());
    }
    let watch = match children.iter().find(|c| c.is_open_watch()) {
        Some(watch) => watch.id,
        None => super::keep_watch(bosses, sessions, main).await?.id,
    };
    if bosses.store.hand_to_watch(main.id, watch).await? > 0 {
        bosses.bus.kick(watch).await;
    }
    Ok(())
}

/// Lifts `watch`'s pause for channels off, or a Stop of its own, as its
/// pause is main's (DW-1302 §3.3), and wakes it for what waited.
async fn watch_back(bosses: &Bosses, watch: &Conversation) -> Result<()> {
    const ITS_OWN: [PauseWhy; 2] = [PauseWhy::Channels, PauseWhy::Stop];
    let paused = [&watch.pause, &watch.beneath]
        .into_iter()
        .flatten()
        .any(|p| ITS_OWN.contains(&p.why));
    if paused && bosses.store.resume(watch.id, &ITS_OWN).await?.is_some() {
        bosses.bus.kick(watch.id).await;
    }
    Ok(())
}

/// Takes up `helper` where a build before helpers left it as a channel:
/// paused while channels were off, it goes on while it holds one of the
/// person's requests open; closed, or holding none, it is ended once no
/// turn of its runs, and what it held is main's again.
async fn helper_back(bosses: &Bosses, helper: &Conversation) -> Result<()> {
    let paused = helper
        .pause
        .as_ref()
        .is_some_and(|p| p.why == PauseWhy::Channels);
    let closed = helper
        .child
        .as_ref()
        .is_some_and(|c| c.state == ChannelState::Done);
    if !paused && !closed {
        return Ok(());
    }
    let store = bosses.store.as_ref();
    let holds = !closed && crate::boss::helpers::holds_open(store, helper).await?;
    if !holds {
        if store.tally(helper.id).await?.given > 0 {
            return Ok(());
        }
        crate::boss::helpers::ended(bosses, helper).await?;
    }
    if store
        .resume(helper.id, &[PauseWhy::Channels])
        .await?
        .is_some()
        && holds
    {
        bosses.bus.kick(helper.id).await;
    }
    Ok(())
}
