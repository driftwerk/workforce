//! Sending a notification, as `notify` does: the person's mute and quiet
//! hours, the ledger (its key and the hourly limits), then their Desk
//! conversation with the agent (the durable outbox their Desks drain), the
//! voice device the turn came from, and a Slack copy when they asked for
//! one or have no Desk. Nothing is held in a process: a replica that dies
//! after saving loses nothing, and one that runs it twice notifies once.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use futures::StreamExt;
use uuid::Uuid;
use workforce_common::channels::desk::{DeskNotification, DeskPlace, DeskTarget, DESK_CHANNEL};
use workforce_core::desk::{Importance, NoticeOpen};

use super::{held_by, key_of, Admitted, Held, NewNotice, Notice, NoticePrefs, NoticeStore};
use crate::desk_surface::Delivery;
use crate::serve::AgentService;
use crate::voice_announce::VoiceAnnouncer;

/// A notification an agent asked to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sending {
    pub title: String,
    pub body: String,
    pub open: Option<NoticeOpen>,
    pub importance: Importance,
    pub key: Option<String>,
    /// The end of a promise: never held for the hourly limits.
    pub exempt: bool,
    /// The item of the person's Needs you list it pops up.
    pub item: Option<NeedsRef>,
}

/// An item of the person's Needs you list, as its popup names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NeedsRef {
    pub id: Uuid,
    pub kind: workforce_desk::needs_you::NeedsKind,
}

/// Where a notification reached the person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reached {
    pub desk: bool,
    pub voice: bool,
    pub slack: bool,
}

impl Reached {
    fn anywhere(self) -> bool {
        self.desk || self.voice || self.slack
    }
}

/// What became of a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sent {
    Delivered(Uuid, Reached),
    /// Kept for the person's history, unshown, as `Held` says.
    Held(Uuid, Held),
    /// The same was sent already.
    Duplicate(Uuid),
}

impl Sent {
    /// The notification in the ledger.
    pub(crate) const fn id(&self) -> Uuid {
        match self {
            Self::Delivered(id, _) | Self::Held(id, _) | Self::Duplicate(id) => *id,
        }
    }
}

/// What reaches the person: the agent, how to speak, and where Slack is.
pub(crate) struct Reach<'a> {
    pub service: &'a AgentService,
    pub voice: Option<&'a VoiceAnnouncer>,
}

/// What a notice sent from a run that read something private says instead:
/// neither its ledger row nor its Slack copy holds what it read.
const PRIVATE_TITLE: &str = "Something private from your agent";
const PRIVATE_BODY: &str = "Open your conversation with them to read it.";

/// A notice's title and body as the ledger keeps them: secrets redacted
/// and bank details masked, or the private stand-in from a run that read
/// something private.
fn kept_text(title: &str, body: &str) -> (String, String) {
    match workforce_agent::personal::read() {
        true => (PRIVATE_TITLE.to_string(), PRIVATE_BODY.to_string()),
        false => (
            workforce_common::financial::scrubbed(title.trim()),
            workforce_common::financial::scrubbed(body.trim()),
        ),
    }
}

/// Takes `sending` from `agent_id` to `owner` into the ledger at `at`, held
/// as their settings for it say, their quiet hours read in `tz` when those
/// name no time zone: what the ledger made of it, and those settings.
async fn admitted(
    store: &dyn NoticeStore,
    owner: &str,
    agent_id: &str,
    tz: Tz,
    sending: Sending,
    at: DateTime<Utc>,
) -> Result<(Admitted, NoticePrefs, Option<NeedsRef>)> {
    let needs = sending.item;
    let (title, body) = kept_text(&sending.title, &sending.body);
    let prefs = store.prefs(owner, agent_id).await?;
    let tz = prefs
        .time_zone
        .as_deref()
        .and_then(|tz| tz.parse::<Tz>().ok())
        .unwrap_or(tz);
    let (key, holds) = key_of(sending.key.as_deref(), &title, &body, sending.open.as_ref());
    // Of a session the person muted: kept in their History, never shown.
    let muted = matches!(&sending.open, Some(NoticeOpen::Session(id)) if crate::desk_crew::mutes::session_muted(id));
    let notice = NewNotice {
        owner: owner.to_string(),
        agent_id: agent_id.to_string(),
        key,
        holds,
        title,
        body,
        open: sending.open,
        importance: sending.importance,
        held: held_by(&prefs, sending.importance, at.with_timezone(&tz).time())
            .or(muted.then_some(Held::Muted)),
        exempt: sending.exempt,
        item: sending.item.map(|i| i.id),
        at,
    };
    Ok((store.admit(&notice, prefs.limits()).await?, prefs, needs))
}

/// Sends `sending` from `reach`'s agent to `owner`, at `at`.
pub(crate) async fn send(
    store: &dyn NoticeStore,
    reach: Reach<'_>,
    owner: &str,
    sending: Sending,
    at: DateTime<Utc>,
) -> Result<Sent> {
    let service = reach.service;
    let (admitted, prefs, needs) = admitted(
        store,
        owner,
        service.agent_id.as_str(),
        service.config.user_timezone(),
        sending,
        at,
    )
    .await?;
    let taken = match admitted {
        Admitted::Duplicate(id) => return Ok(Sent::Duplicate(id)),
        Admitted::Taken(taken) => taken,
    };
    let sent = match taken.held {
        Some(held) => Sent::Held(taken.id, held),
        None => {
            let shown = shown(*taken, needs);
            let reached = deliver(store, &reach, owner, &shown, &prefs).await;
            if !reached.anywhere() {
                store.withdraw(owner, shown.id).await?;
                eyre::bail!(
                    "the notification reached them nowhere: they have no Desk conversation with \
                     you here, and no Slack this hub can message"
                );
            }
            Sent::Delivered(shown.id, reached)
        }
    };
    super::changed(owner).await;
    Ok(sent)
}

/// A notification that pops up as a message of its sender's own (an
/// item's card), not one of its own.
pub(crate) struct Ride {
    store: Arc<dyn NoticeStore>,
    pub shown: DeskNotification,
    slack: bool,
}

/// Takes `sending` from `service`'s agent to `owner` into the ledger at
/// `at`, to ride the next message `service` saves for them: what to mark
/// that message with, when it pops up now; none when the same was sent
/// already or the person's settings hold it, kept in their History.
pub(crate) async fn ride(
    store: Arc<dyn NoticeStore>,
    service: &AgentService,
    owner: &str,
    sending: Sending,
    at: DateTime<Utc>,
) -> Result<Option<Ride>> {
    let (admitted, prefs, needs) = admitted(
        store.as_ref(),
        owner,
        service.agent_id.as_str(),
        service.config.user_timezone(),
        sending,
        at,
    )
    .await?;
    let Admitted::Taken(taken) = admitted else {
        return Ok(None);
    };
    if taken.held.is_some() {
        super::changed(owner).await;
        return Ok(None);
    }
    let shown = shown(*taken, needs);
    Ok(Some(Ride {
        store,
        slack: prefs.slack_copy && !private(&shown),
        shown,
    }))
}

/// `ride` rode the message `placed` of `service`'s to `owner`, or none
/// when that message couldn't be saved: where it is noted, with its Slack
/// copy when they asked for one; else it is taken back from the ledger.
pub(crate) async fn rode(
    service: &AgentService,
    owner: &str,
    ride: Ride,
    placed: Option<&crate::desk_surface::Delivered>,
) {
    let Ride {
        store,
        shown,
        slack,
    } = ride;
    let kept = match placed {
        Some(d) => store.placed(shown.id, &d.session_id, &d.message_id).await,
        None => store.withdraw(owner, shown.id).await,
    };
    if let Err(e) = kept {
        tracing::warn!(target: "notices", notice = %shown.id, error = %format!("{e:#}"), "noting where a notification rode");
    }
    if slack && placed.is_some() {
        if let Err(e) = crate::scheduler::slack_dm(service, owner, slack_text(&shown)).await {
            tracing::info!(target: "notices", error = %format!("{e:#}"), "no Slack copy of a notification");
        }
    }
    super::changed(owner).await;
}

/// Tells `owner` `sending` from `agent_id`, an agent gone from the hub, at
/// `at`: taken into their ledger, then delivered through the first of
/// `carriers` they have a Desk DM with, else through the first one's Slack.
/// Kept even when it reaches them nowhere, so it waits for them in History:
/// the notification in the ledger.
pub(crate) async fn send_agentless(
    store: &dyn NoticeStore,
    carriers: &[Arc<AgentService>],
    owner: &str,
    agent_id: &str,
    tz: Tz,
    sending: Sending,
    at: DateTime<Utc>,
) -> Result<Uuid> {
    let (admitted, prefs, needs) = admitted(store, owner, agent_id, tz, sending, at).await?;
    let taken = match admitted {
        Admitted::Duplicate(id) => return Ok(id),
        Admitted::Taken(taken) => taken,
    };
    let id = taken.id;
    if taken.held.is_none() {
        let shown = shown(*taken, needs);
        let (dm, rest): (Vec<_>, Vec<_>) = carriers
            .iter()
            .partition(|service| desk_target(service, owner).is_some());
        let reached = futures::stream::iter(dm.into_iter().chain(rest.into_iter().take(1)))
            .then(|service| {
                let reach = Reach {
                    service,
                    voice: None,
                };
                let shown = &shown;
                let prefs = &prefs;
                async move { deliver(store, &reach, owner, shown, prefs).await }
            })
            .any(|reached| std::future::ready(reached.anywhere()))
            .await;
        if !reached {
            tracing::warn!(target: "notices", notice = %id, "a notification from a removed agent reached its person nowhere; it waits in their History");
        }
    }
    super::changed(owner).await;
    Ok(id)
}

/// `taken`, popping up `needs` when it does, as a Desk shows it.
fn shown(taken: Notice, needs: Option<NeedsRef>) -> DeskNotification {
    DeskNotification {
        id: taken.id,
        title: taken.title,
        body: taken.body,
        open: taken.open,
        importance: taken.importance,
        needs: taken.item,
        needs_kind: needs.map(|n| n.kind.as_str().to_string()),
    }
}

/// Whether `shown` pops up an item whose words are the person's own (their
/// mail, their Slack messages): it is shown in Desk only, never copied to
/// Slack or said aloud.
fn private(shown: &DeskNotification) -> bool {
    shown
        .needs_kind
        .as_deref()
        .and_then(|k| workforce_desk::needs_you::NeedsKind::parse(k).ok())
        .is_some_and(workforce_desk::needs_you::NeedsKind::private)
}

/// Delivers `shown` to `owner` everywhere `prefs` and the turn say.
async fn deliver(
    store: &dyn NoticeStore,
    reach: &Reach<'_>,
    owner: &str,
    shown: &DeskNotification,
    prefs: &NoticePrefs,
) -> Reached {
    let service = reach.service;
    let desk = match desk_target(service, owner) {
        Some(target) => {
            let delivered = crate::desk_surface::deliver(
                service,
                owner,
                &target,
                Delivery::notification(shown.clone()),
            )
            .await;
            match delivered {
                Ok(delivered) => {
                    if let Err(e) = store
                        .placed(shown.id, &delivered.session_id, &delivered.message_id)
                        .await
                    {
                        tracing::warn!(target: "notices", error = %format!("{e:#}"), "noting where a notification was saved");
                    }
                    true
                }
                Err(e) => {
                    tracing::warn!(target: "notices", error = %format!("{e:#}"), "saving a notification in Desk");
                    false
                }
            }
        }
        None => false,
    };
    let private = private(shown);
    let voice = match (prefs.voice_copy && !private, voice_channel(), reach.voice) {
        (true, Some(channel), Some(announcer)) => announcer
            .announce(
                &channel,
                owner,
                &crate::formatting::normalize_for_tts(&shown.title),
            )
            .await
            .inspect_err(|e| tracing::warn!(target: "notices", error = %format!("{e:#}"), "saying a notification on a voice device"))
            .is_ok(),
        _ => false,
    };
    let slack = match (prefs.slack_copy || !desk) && !private {
        true => crate::scheduler::slack_dm(service, owner, slack_text(shown))
            .await
            .inspect_err(|e| tracing::info!(target: "notices", error = %format!("{e:#}"), "no Slack copy of a notification"))
            .is_ok(),
        false => false,
    };
    Reached { desk, voice, slack }
}

/// Where in `owner`'s Desk a notification goes: the conversation the turn
/// answers to, when the turn is theirs; else their DM with the agent, when
/// they have one. A job's turn has a Desk place only when it was made in a
/// Desk conversation, so one made elsewhere, or run as someone else, falls
/// to the DM.
fn desk_target(service: &AgentService, owner: &str) -> Option<DeskTarget> {
    let dm = || DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
    workforce_agent::runner::current_desk()
        .filter(|scope| scope.owner == owner)
        .map(|scope| scope.target)
        .or_else(|| {
            service
                .sessions
                .find(DESK_CHANNEL, owner)
                .inspect_err(
                    |e| tracing::warn!(target: "notices", error = %e, "looking for a Desk DM"),
                )
                .ok()
                .flatten()
                .map(|_| dm())
        })
}

/// The voice bridge the turn came from, if it came from one.
fn voice_channel() -> Option<String> {
    workforce_agent::runner::CURRENT_VOICE_CHANNEL
        .try_with(Clone::clone)
        .ok()
        .filter(|channel| !channel.is_empty())
}

/// A notification as a Slack message: its title, body and address in words.
fn slack_text(shown: &DeskNotification) -> String {
    let open = match &shown.open {
        Some(NoticeOpen::Url(url)) => Some(url.as_str()),
        _ => None,
    };
    std::iter::once(format!("\u{1f514} *Notification:* {}", shown.title))
        .chain(Some(shown.body.clone()).filter(|b| !b.is_empty()))
        .chain(open.map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_notice_from_a_read_run_says_nothing_private() {
        let read = workforce_agent::personal::scoped(true, async {
            kept_text("Balance low", "£12.40 left in current account")
        })
        .await;
        assert_eq!(read, (PRIVATE_TITLE.to_string(), PRIVATE_BODY.to_string()));
        assert_eq!(
            kept_text(" Card ", "Card 4111 1111 1111 1111 expires"),
            ("Card".to_string(), "Card •••• 1111 expires".to_string())
        );
    }

    #[test]
    fn only_a_mail_s_or_a_message_s_popup_stays_in_desk() {
        let popup = |kind: Option<&str>| DeskNotification {
            id: Uuid::new_v4(),
            title: "Can you sign the lease?".into(),
            body: String::new(),
            open: None,
            importance: Importance::Normal,
            needs: kind.map(|_| Uuid::new_v4()),
            needs_kind: kind.map(str::to_string),
        };
        assert!(private(&popup(Some("email"))));
        assert!(private(&popup(Some("message"))));
        assert!(!private(&popup(Some("decision"))));
        assert!(!private(&popup(None)));
    }
}
