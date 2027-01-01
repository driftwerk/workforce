//! Delivering to a Desk conversation outside a live turn: a reminder, a job's
//! answer, a workflow's step, a check-in, an approval. The session is the
//! outbox: the message is appended to the conversation's head session first,
//! then pushed to whoever watches it and signalled to the person's Desk hub
//! links, which drain it by cursor whenever they connect. A dropped socket, a
//! closed app or a hub restart loses nothing. A room of this hub's own desk
//! is posted to at once, so it fills while the app is closed.

use uuid::Uuid;
use workforce_common::channels::desk::{
    DeliveryKind, DeskBatch, DeskCard, DeskDelivered, DeskFile, DeskMark, DeskNotification,
    DeskPlace, DeskTarget, DESK_CHANNEL,
};
use workforce_common::session::{
    estimate_tokens, MessageRole, Session, SessionMessage, SessionStore,
};
use workforce_core::alarm::DeskAlarm;

use crate::desk_attachments::{into_desk_conversation, DeskConversation, StagedFile};
use crate::serve::AgentService;

/// Whose Desk conversations a delivery lands in: an agent, by its sessions.
#[derive(Clone, Copy)]
pub(crate) struct Outbox<'a> {
    pub agent_id: &'a str,
    pub sessions: &'a dyn SessionStore,
}

impl<'a> From<&'a AgentService> for Outbox<'a> {
    fn from(service: &'a AgentService) -> Self {
        Self {
            agent_id: service.agent_id.as_str(),
            sessions: service.sessions.as_ref(),
        }
    }
}

impl<'a> From<&'a std::sync::Arc<AgentService>> for Outbox<'a> {
    fn from(service: &'a std::sync::Arc<AgentService>) -> Self {
        service.as_ref().into()
    }
}

pub(crate) use workforce_common::session::DESK_CLOSED_KEY as CLOSED_KEY;

/// One message to deliver.
#[derive(Debug, Clone)]
pub(crate) struct Delivery {
    pub kind: DeliveryKind,
    pub text: String,
    pub files: Vec<DeskFile>,
    pub request_id: Option<String>,
    /// A boss's own words to the person ([`DeskMark::told`]).
    pub told: bool,
    /// The turn of the boss's conversation that told them
    /// ([`DeskMark::turn`]).
    pub turn: Option<String>,
    /// The card it puts before the person ([`DeskMark::card`]).
    pub card: Option<DeskCard>,
    /// How it rings, as a reminder's or job's firing ([`DeskMark::alarm`]).
    pub alarm: Option<DeskAlarm>,
    /// Whether it notifies, and what kind of report it is, as the person's
    /// update settings weighed it ([`DeskMark::notify`], [`DeskMark::said`]).
    pub stamp: Option<Stamp>,
    /// What it pops up, as an agent's `notify` ([`DeskMark::notification`]).
    pub notification: Option<DeskNotification>,
    /// The batch of approvals it asks ([`DeskMark::batch`]).
    pub batch: Option<DeskBatch>,
    /// The talk with an agent on another hub it stands for
    /// ([`DeskMark::talk`]).
    pub talk: Option<Uuid>,
    /// The Slack draft it stands for ([`DeskMark::draft`]).
    pub draft: Option<Uuid>,
    /// The message of the person's it answers ([`DeskMark::in_reply_to`]).
    pub in_reply_to: Option<Uuid>,
    /// What the turn that said it heard, as a boss's reply
    /// ([`DeskMark::heard`]).
    pub heard: Option<String>,
    /// Whether it finished the ask it answers, as a boss's reply
    /// ([`DeskMark::finishes`]).
    pub finishes: bool,
}

/// How a boss's word was weighed by the person's update settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub notify: bool,
    pub said: Option<&'static str>,
}

impl Stamp {
    /// An answer to the person: it always notifies.
    pub(crate) const ANSWER: Self = Self {
        notify: true,
        said: None,
    };

    /// Nothing the person is notified of.
    pub(crate) const QUIET: Self = Self {
        notify: false,
        said: None,
    };

    /// What a session the person had muted asked meanwhile, now that the
    /// mute is over: there to read, never notified of nor read aloud.
    pub(crate) const MUTED: Self = Self {
        notify: false,
        said: Some("muted"),
    };
}

impl Delivery {
    pub(crate) fn text(kind: DeliveryKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            files: Vec::new(),
            request_id: None,
            told: false,
            turn: None,
            card: None,
            alarm: None,
            stamp: None,
            notification: None,
            batch: None,
            talk: None,
            draft: None,
            in_reply_to: None,
            heard: None,
            finishes: false,
        }
    }

    /// `text`, a line about the talk `talk`, which Desk shows live.
    #[cfg(feature = "postgres")]
    pub(crate) fn talk(kind: DeliveryKind, text: impl Into<String>, talk: Uuid) -> Self {
        Self {
            talk: Some(talk),
            ..Self::text(kind, text)
        }
    }

    /// `text`, a line about the Slack draft `draft`, which Desk shows live.
    #[cfg(feature = "postgres")]
    pub(crate) fn draft(kind: DeliveryKind, text: impl Into<String>, draft: Uuid) -> Self {
        Self {
            draft: Some(draft),
            ..Self::text(kind, text)
        }
    }

    /// `notification`, an agent's `notify`, its title and body in words for
    /// whatever shows only the text.
    pub(crate) fn notification(notification: DeskNotification) -> Self {
        let text = match notification.body.as_str() {
            "" => format!("\u{1f514} Notification: {}", notification.title),
            body => format!("\u{1f514} Notification: {}\n{body}", notification.title),
        };
        Self {
            notification: Some(notification),
            ..Self::text(DeliveryKind::Notification, text)
        }
    }

    /// `text`, a reminder's or job's firing, which rings as `alarm` sets.
    pub(crate) fn fired(kind: DeliveryKind, text: impl Into<String>, alarm: DeskAlarm) -> Self {
        Self {
            alarm: Some(alarm),
            ..Self::text(kind, text)
        }
    }

    /// `card`, a boss's card for the person: what waits on them.
    pub(crate) fn card(card: DeskCard) -> Self {
        let text = format!("Suggested: {}", card.text);
        Self {
            card: Some(card),
            ..Self::text(DeliveryKind::Question, text)
        }
    }

    /// `text`, a boss's own words to the person, told in its conversation's
    /// turn `turn`.
    pub(crate) fn told(text: impl Into<String>, turn: Option<String>) -> Self {
        Self {
            told: true,
            turn,
            ..Self::text(DeliveryKind::Update, text)
        }
    }

    /// It, weighed as `stamp` says.
    pub(crate) fn stamped(self, stamp: Stamp) -> Self {
        Self {
            stamp: Some(stamp),
            ..self
        }
    }

    /// It, the answer to the person's message `row`, when it names one.
    pub(crate) fn replying_to(self, row: Option<Uuid>) -> Self {
        Self {
            in_reply_to: row,
            ..self
        }
    }

    /// It, posted as `once` says: the reply to the person's words its turn
    /// heard.
    pub(crate) fn once(self, once: Option<Once<'_>>) -> Self {
        Self {
            heard: once.and_then(|o| o.heard).map(str::to_string),
            finishes: once.is_some_and(|o| o.finishes),
            ..self
        }
    }
}

/// A message posted once however often it is made ([`posted`]): saved as
/// `id`, and, a boss's reply, said by a turn that `heard` what the key
/// names ([`DeskMark::heard`]), finishing what it answers when it
/// `finishes`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Once<'a> {
    pub id: &'a str,
    /// The asks of the person's words a boss's reply names: its turn's own
    /// reading of them, open or closed since, taken as they are.
    pub asks: &'a [Uuid],
    pub heard: Option<&'a str>,
    /// Whether those words were given to an earlier turn too, one lost
    /// before it ended: a reply it posted to them that finished what they
    /// asked is then this one.
    pub regiven: bool,
    pub finishes: bool,
}

impl<'a> Once<'a> {
    /// The message saved as `id`, answering nothing.
    pub(crate) fn of(id: &'a str) -> Self {
        Self {
            id,
            asks: &[],
            heard: None,
            regiven: false,
            finishes: false,
        }
    }

    /// Whether `message` is it: saved as its id, or, its words given again,
    /// the reply of the turn lost before, however worded, that heard the
    /// same in the same start of the same conversation and finished what it
    /// answers.
    pub(crate) fn is(&self, message: &SessionMessage) -> bool {
        message.id == self.id
            || (self.regiven
                && self.heard.is_some()
                && message
                    .desk
                    .as_ref()
                    .is_some_and(|d| d.finishes && d.heard.as_deref() == self.heard))
    }
}

/// Where a delivery was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Delivered {
    pub session_id: String,
    pub message_id: String,
}

/// Where a delivery for `target` lands, and the note its text opens with: a
/// room that was deleted (`closed` names it) or one an older Desk knew only
/// by its slug sends it to the DM, saying which room it was for.
pub(crate) fn routed(target: &DeskTarget, closed: Option<&str>) -> (DeskTarget, Option<String>) {
    match (&target.place, closed) {
        (_, Some(name)) => (
            target.dm(),
            Some(format!("(for #{name}, which was deleted)")),
        ),
        (DeskPlace::LegacyRoom { slug }, None) => (target.dm(), Some(format!("(from #{slug})"))),
        _ => (target.clone(), None),
    }
}

/// The name of the deleted room whose conversation is `channel`, if it was
/// closed.
pub(crate) fn closed_room(
    sessions: &dyn SessionStore,
    channel: &str,
    owner: &str,
) -> eyre::Result<Option<String>> {
    if channel == DESK_CHANNEL {
        return Ok(None);
    }
    Ok(sessions.find(channel, owner)?.and_then(|head| {
        head.metadata
            .get(CLOSED_KEY)
            .and_then(|closed| closed.get("name"))
            .and_then(|name| name.as_str())
            .map(str::to_string)
    }))
}

/// How often a delivery is saved again when its conversation rolled over as
/// it was saved.
const HEAD_ATTEMPTS: usize = 3;

/// Save `message` in the conversation whose head `head` reads. One saved as
/// a rollover sealed that session is saved again in its successor, where the
/// conversation goes on and is read from. One already there by its id is
/// kept once. Returns the session it landed in.
pub(crate) fn save_on_head(
    sessions: &dyn SessionStore,
    head: impl Fn() -> eyre::Result<Session>,
    message: &SessionMessage,
) -> eyre::Result<String> {
    for _ in 0..HEAD_ATTEMPTS {
        let mut session = head()?;
        if session.messages.iter().any(|m| m.id == message.id) {
            return Ok(session.id);
        }
        session.total_tokens += u64::from(message.tokens);
        session.push_message(message.clone());
        sessions.save(&session)?;
        if !sessions.get(&session.id)?.is_some_and(|s| s.is_sealed()) {
            return Ok(session.id);
        }
    }
    eyre::bail!("the conversation kept rolling over as a delivery was saved to it")
}

/// Deliver `delivery` to `owner`'s conversation with the agent of `outbox`
/// at `target`. Once the message is saved it is durable, so a failed push is
/// logged rather than returned: the person's Desk drains it from the session.
pub(crate) async fn deliver<'a>(
    outbox: impl Into<Outbox<'a>>,
    owner: &str,
    target: &DeskTarget,
    delivery: Delivery,
) -> eyre::Result<Delivered> {
    deliver_as(outbox, owner, target, delivery, Uuid::new_v4().to_string()).await
}

/// The id a message is saved as: `once`, for one posted once however often
/// it is made ([`posted`]), else a new one.
pub(crate) fn post_id(once: Option<&str>) -> String {
    once.map_or_else(|| Uuid::new_v4().to_string(), str::to_string)
}

/// The id of the message `once` that `owner`'s conversation with the agent
/// of `outbox` at `target` holds already: one posted once as it, made again.
pub(crate) fn posted<'a>(
    outbox: impl Into<Outbox<'a>>,
    owner: &str,
    target: &DeskTarget,
    once: Once<'_>,
) -> eyre::Result<Option<String>> {
    let sessions = outbox.into().sessions;
    let Some(head) = sessions.find(&target.channel, owner)? else {
        return Ok(None);
    };
    Ok(sessions
        .get(&head.id)?
        .and_then(|s| s.messages.into_iter().find(|m| once.is(m)))
        .map(|m| m.id))
}

/// Where the message `asked` of `owner`'s conversation on `channel` came
/// from, which its answer there keeps too.
fn answered_origin(
    sessions: &dyn SessionStore,
    channel: &str,
    owner: &str,
    asked: uuid::Uuid,
) -> Option<workforce_core::origin::MessageOrigin> {
    let head = sessions.find(channel, owner).ok().flatten()?;
    let asked = asked.to_string();
    let live = head
        .messages
        .iter()
        .rev()
        .find(|m| m.id == asked || m.external_id.as_deref() == Some(asked.as_str()));
    match live {
        Some(message) => message.origin,
        None => sessions
            .read_archive_message(&head.id, &asked)
            .ok()
            .flatten()
            .and_then(|entry| entry.origin),
    }
}

/// [`deliver`], the message saved as `message_id`: what the caller keeps by
/// the message (its extras) is kept before it, so whoever reads the message
/// once it is announced reads it whole.
pub(crate) async fn deliver_as<'a>(
    outbox: impl Into<Outbox<'a>>,
    owner: &str,
    target: &DeskTarget,
    delivery: Delivery,
    message_id: String,
) -> eyre::Result<Delivered> {
    let outbox = outbox.into();
    let sessions = outbox.sessions;
    let closed = closed_room(sessions, &target.channel, owner)?;
    let (target, note) = routed(target, closed.as_deref());
    let place_mark = target.place.mark();
    let text = workforce_common::financial::scrubbed(&match note {
        Some(note) => format!("{note} {}", delivery.text),
        None => delivery.text,
    });
    let origin = delivery
        .in_reply_to
        .and_then(|asked| answered_origin(sessions, &target.channel, owner, asked));
    let message = SessionMessage {
        id: message_id,
        role: MessageRole::Assistant,
        content: text.clone(),
        tool_data: None,
        timestamp: chrono::Utc::now(),
        tokens: estimate_tokens(&text),
        external_id: None,
        attachments: (!delivery.files.is_empty())
            .then(|| delivery.files.iter().map(Into::into).collect()),
        trust_level: None,
        actor: None,
        desk: Some(DeskMark {
            in_reply_to: delivery.in_reply_to.or(place_mark.in_reply_to),
            delivery: Some(delivery.kind),
            request_id: delivery.request_id,
            files: delivery.files,
            told: delivery.told,
            turn: delivery.turn,
            card: delivery.card,
            alarm: delivery.alarm,
            notify: delivery.stamp.as_ref().map(|s| s.notify),
            said: delivery.stamp.and_then(|s| s.said).map(str::to_string),
            notification: delivery.notification,
            batch: delivery.batch,
            talk: delivery.talk,
            draft: delivery.draft,
            heard: delivery.heard,
            finishes: delivery.finishes,
            ..place_mark
        }),
        origin,
    };
    let session_id = save_on_head(
        sessions,
        || sessions.get_or_create(&target.channel, owner, outbox.agent_id),
        &message,
    )?;
    if let Err(e) = sessions.append_to_archive(&session_id, &message) {
        tracing::warn!(%session_id, error = %e, "archiving a Desk delivery");
    }
    let delivered = Delivered {
        session_id,
        message_id: message.id.clone(),
    };
    let mark = message.desk.unwrap_or_default();
    announce(
        outbox,
        owner,
        &target,
        &delivered,
        &text,
        delivery.kind,
        &mark.files,
    )
    .await;
    #[cfg(feature = "postgres")]
    if let Some(log) = crate::floor::turns() {
        crate::floor::agents::delivered(
            log.as_ref(),
            outbox.agent_id,
            owner,
            &delivered.session_id,
            &target.place,
            delivery.kind,
            &text,
        );
    }
    #[cfg(feature = "postgres")]
    if let Some(desk) = crate::desk_driver::desk() {
        let posted = into_own_room(desk, outbox.agent_id, &target, &delivered, &text, &mark).await;
        if let Err(e) = posted {
            tracing::warn!(error = %e, channel = %target.channel, "posting a delivery into its room");
        }
    }
    Ok(delivered)
}

/// Posts a delivery, saved with `mark`, into its room when the room is
/// `desk`'s, as Desk's drain would: under the agent's name, from this Mac's
/// hub, keyed by the session message so the drain's own post of it later is
/// a no-op. `false` when the room is not `desk`'s (another Mac's, or a
/// remote hub's agent).
#[cfg(feature = "postgres")]
pub(crate) async fn into_own_room(
    desk: &workforce_desk::Desk,
    agent_id: &str,
    target: &DeskTarget,
    delivered: &Delivered,
    text: &str,
    mark: &DeskMark,
) -> eyre::Result<bool> {
    use workforce_desk::rooms::{source_key, Member, NewMessage, LOCAL_HUB};
    let DeskPlace::Room { room, thread, .. } = &target.place else {
        return Ok(false);
    };
    if desk.room(*room).is_none_or(|r| r.channel != target.channel) {
        return Ok(false);
    }
    let attachments = mark
        .files
        .iter()
        .map(|file| workforce_desk::attachments::Attachment {
            hub: Some(LOCAL_HUB.into()),
            agent: Some(agent_id.into()),
            ..file.into()
        })
        .collect();
    let author = Member {
        hub: LOCAL_HUB.into(),
        agent: agent_id.into(),
    };
    desk.post(
        *room,
        NewMessage {
            author: author.key(),
            content: super::shown(text),
            thread_id: *thread,
            attachments,
            source: Some(source_key(LOCAL_HUB, agent_id, &delivered.message_id)),
            delivery: mark.delivery,
            request_id: mark.request_id.clone(),
            batch: mark.batch.clone(),
            ..NewMessage::default()
        },
    )
    .await?;
    Ok(true)
}

/// Deliver `file`, staged in the store of the agent of `outbox`, into
/// `owner`'s conversation at `target` as a message of its own, captioned,
/// and keep it there for the conversation's history.
pub(crate) async fn deliver_file<'a>(
    outbox: impl Into<Outbox<'a>>,
    owner: &str,
    target: &DeskTarget,
    file: StagedFile,
) -> eyre::Result<Delivered> {
    let outbox = outbox.into();
    let delivered = deliver(
        outbox,
        owner,
        target,
        Delivery {
            files: vec![file.delivered(outbox.agent_id)],
            ..Delivery::text(DeliveryKind::File, file.caption.clone().unwrap_or_default())
        },
    )
    .await?;
    into_desk_conversation(
        outbox.sessions,
        &DeskConversation {
            agent_id: outbox.agent_id.to_string(),
            session_id: delivered.session_id.clone(),
            message: Some(delivered.message_id.clone()),
        },
        &[file],
    )
    .await;
    Ok(delivered)
}

/// Tell whoever watches the conversation that `delivered`, `text` with
/// `files`, landed in it, and the person's Desk hub links on every replica.
/// Best effort: the message is saved already, and a Desk drains it whenever
/// it connects.
pub(crate) async fn announce(
    outbox: Outbox<'_>,
    owner: &str,
    target: &DeskTarget,
    delivered: &Delivered,
    text: &str,
    kind: DeliveryKind,
    files: &[DeskFile],
) {
    let Some(push) = crate::session_push::installed() else {
        return;
    };
    push.message(
        &delivered.session_id,
        &super::shown(text),
        Some(&delivered.message_id),
        files,
    )
    .await;
    signal(outbox, owner, target, delivered, kind).await;
}

/// Tell the person's Desk hub links on every replica that `delivered` landed
/// in their conversation at `target`, for them to drain it.
pub(crate) async fn signal(
    outbox: Outbox<'_>,
    owner: &str,
    target: &DeskTarget,
    delivered: &Delivered,
    kind: DeliveryKind,
) {
    let Some(push) = crate::session_push::installed() else {
        return;
    };
    push.delivered(
        owner,
        DeskDelivered {
            agent_id: outbox.agent_id.to_string(),
            channel: target.channel.clone(),
            session_id: delivered.session_id.clone(),
            message_id: delivered.message_id.clone(),
            kind,
            place: target.place.clone(),
            spoken: target.spoken,
        },
    )
    .await;
}

/// Hand `answer`, what a turn re-run after the fact in `session` said (an
/// approval's resume, a recovered turn), to the Desk conversation the
/// session answers to. A Desk conversation's own session holds the answer
/// already, so it is announced; any other (a job's run) delivers it there.
/// `false` when the session answers to no Desk conversation.
pub(crate) async fn resumed(
    service: &AgentService,
    session: &Session,
    owner: &str,
    answer: &str,
) -> eyre::Result<bool> {
    let Some(target) = session.desk_origin() else {
        return Ok(false);
    };
    if session.channel != target.channel {
        deliver(
            service,
            owner,
            &target,
            Delivery::text(DeliveryKind::Resumed, answer),
        )
        .await?;
        return Ok(true);
    }
    let saved = service.sessions.get(&session.id)?.and_then(|now| {
        now.messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant)
            .map(|m| (m.id.clone(), m.content.clone()))
    });
    if let Some((message_id, text)) = saved {
        let delivered = Delivered {
            session_id: session.id.clone(),
            message_id,
        };
        announce(
            service.into(),
            owner,
            &target,
            &delivered,
            &text,
            DeliveryKind::Resumed,
            &[],
        )
        .await;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_message_posted_once_is_known_by_its_id() {
        let store = workforce_common::session::InMemorySessionStore::new();
        let outbox = Outbox {
            agent_id: "scout",
            sessions: &store,
        };
        let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        let is_posted =
            |owner, id| posted(outbox, owner, &dm, Once::of(id)).unwrap().as_deref() == Some(id);
        assert!(!is_posted("p1", "reply-1"), "no conversation yet");
        let id = post_id(Some("reply-1"));
        assert_eq!(id, "reply-1");
        deliver_as(outbox, "p1", &dm, Delivery::told("Merged.", None), id)
            .await
            .unwrap();
        assert!(is_posted("p1", "reply-1"));
        assert!(!is_posted("p1", "reply-2"));
        assert!(!is_posted("p2", "reply-1"), "another's");
        assert_ne!(post_id(None), post_id(None));
    }

    /// A boss's reply to words given again after a lost turn is known by
    /// what its turn heard too, once it finished what they asked: the lost
    /// turn's reply, however worded. One that finished nothing, or words
    /// given for the first time, or other words heard, are known only by
    /// the id.
    #[tokio::test]
    async fn a_reply_that_finished_words_given_again_is_known_by_what_its_turn_heard() {
        let store = workforce_common::session::InMemorySessionStore::new();
        let outbox = Outbox {
            agent_id: "scout",
            sessions: &store,
        };
        let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        fn reply<'a>(id: &'a str, heard: &'a str, regiven: bool, finishes: bool) -> Once<'a> {
            Once {
                id,
                asks: &[],
                heard: Some(heard),
                regiven,
                finishes,
            }
        }
        let posted = |once: Once<'_>| posted(outbox, "p1", &dm, once).unwrap();
        let unfinished = reply("reply-1", "heard-1", true, false);
        let told = Delivery::told("Checking it now.", None).once(Some(unfinished));
        deliver_as(outbox, "p1", &dm, told, post_id(Some(unfinished.id)))
            .await
            .unwrap();
        for finishes in [false, true] {
            assert_eq!(
                posted(reply("reply-2", "heard-1", true, finishes)),
                None,
                "a reply that finished nothing stands for none"
            );
        }
        let finished = reply("reply-3", "heard-2", true, true);
        let told = Delivery::told("Billing is done.", None).once(Some(finished));
        deliver_as(outbox, "p1", &dm, told, post_id(Some(finished.id)))
            .await
            .unwrap();
        for finishes in [false, true] {
            let found = posted(reply("reply-4", "heard-2", true, finishes));
            assert_eq!(found.as_deref(), Some("reply-3"), "the one there is");
        }
        assert_eq!(
            posted(reply("reply-4", "heard-2", false, true)),
            None,
            "an answer to words given for the first time"
        );
        assert_eq!(
            posted(reply("reply-4", "heard-3", true, true)),
            None,
            "the reply of what another turn heard"
        );
        assert_eq!(posted(Once::of("reply-4")), None);
    }

    /// A delivery saved to a session a rollover sealed as it saved lands in
    /// the successor, where the conversation is read from.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delivery_racing_a_rollover_lands_in_the_successor() {
        use workforce_common::session_postgres::PostgresSessionStore;
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool, "scout")
                    .await
                    .expect("store");
                let store: &dyn SessionStore = store.as_ref();
                let mut first = store.get_or_create(DESK_CHANNEL, "p1", "scout").unwrap();
                first.add_user_message("hello", None);
                store.save(&first).unwrap();
                let loaded = store.get(&first.id).unwrap().unwrap();
                let successor = workforce_agent::rollover::roll_if_stale(
                    store,
                    loaded.clone(),
                    &workforce_common::session::CompactionConfig::default(),
                    chrono::Utc::now() + chrono::Duration::days(3),
                )
                .unwrap();
                assert_ne!(successor.id, first.id, "the conversation rolled over");
                let stale = std::sync::atomic::AtomicBool::new(true);
                let mut scratch = Session::new(DESK_CHANNEL, "p1", "scout");
                scratch.add_assistant_message("a reminder", 1);
                let message = scratch.messages.pop().unwrap();
                let landed = save_on_head(
                    store,
                    || match stale.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        true => Ok(loaded.clone()),
                        false => store.get_or_create(DESK_CHANNEL, "p1", "scout"),
                    },
                    &message,
                )
                .unwrap();
                assert_eq!(landed, successor.id);
                assert!(store
                    .get(&successor.id)
                    .unwrap()
                    .unwrap()
                    .messages
                    .iter()
                    .any(|m| m.id == message.id));
            },
        )
        .await;
    }

    fn room() -> DeskTarget {
        DeskTarget {
            place: DeskPlace::Room {
                room: Uuid::from_u128(1),
                name: "Planning".into(),
                thread: Some(Uuid::from_u128(2)),
            },
            channel: format!("desk:{}", Uuid::from_u128(1)),
            device: Some("device-1".into()),
            spoken: true,
        }
    }

    /// A delivery lands in the conversation's head as it is, marked with its
    /// place and kind, and is pushed to the session's watchers and signalled
    /// to its person's hub links. A deleted room's goes to the DM, named.
    #[tokio::test]
    async fn a_delivery_is_saved_marked_pushed_and_signalled() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let mut rx = crate::session_push::subscribe_for_tests();
        let mut stale = service
            .sessions
            .get_or_create(&room().channel, "person-1", service.agent_id.as_str())
            .unwrap();
        stale.updated_at -= chrono::Duration::days(30);
        service.sessions.save(&stale).unwrap();

        let delivered = deliver(
            &service,
            "person-1",
            &room(),
            Delivery {
                request_id: Some("r1".into()),
                ..Delivery::text(DeliveryKind::Reminder, "stand-up in five")
            },
        )
        .await
        .unwrap();
        assert_eq!(
            delivered.session_id, stale.id,
            "the head, never a rolled successor"
        );
        let head = service.sessions.get(&stale.id).unwrap().unwrap();
        let saved = head.messages.last().unwrap();
        assert_eq!(saved.id, delivered.message_id);
        assert_eq!(saved.content, "stand-up in five");
        assert_eq!(
            saved.desk,
            Some(DeskMark {
                delivery: Some(DeliveryKind::Reminder),
                request_id: Some("r1".into()),
                ..room().place.mark()
            })
        );
        let frames: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|f| f.session_id == stale.id || f.delivered.is_some())
            .collect();
        let message = frames.iter().find(|f| f.msg_type == "message").unwrap();
        assert_eq!(
            (message.session_id.as_str(), message.id.as_deref()),
            (stale.id.as_str(), Some(delivered.message_id.as_str()))
        );
        let signal = frames
            .iter()
            .filter(|f| f.target_identity.as_deref() == Some("person-1"))
            .find_map(|f| f.delivered.clone().filter(|d| d.session_id == stale.id))
            .expect("the hub links are told");
        assert_eq!(
            (signal.channel.as_str(), signal.kind, signal.spoken),
            (room().channel.as_str(), DeliveryKind::Reminder, true)
        );

        let mut patch = serde_json::Map::new();
        patch.insert(CLOSED_KEY.into(), serde_json::json!({"name": "Planning"}));
        service
            .sessions
            .merge_metadata(&stale.id, patch, &[])
            .unwrap();
        let moved = deliver(
            &service,
            "person-1",
            &room(),
            Delivery::text(DeliveryKind::Job, "done"),
        )
        .await
        .unwrap();
        let dm = service
            .sessions
            .find(DESK_CHANNEL, "person-1")
            .unwrap()
            .unwrap();
        assert_eq!(moved.session_id, dm.id);
        let note = dm.messages.last().unwrap();
        assert_eq!(note.content, "(for #Planning, which was deleted) done");
        assert_eq!(note.desk.as_ref().and_then(|m| m.room), None);
    }

    #[test]
    fn a_live_room_gets_its_delivery_and_a_gone_one_sends_it_to_the_dm() {
        assert_eq!(routed(&room(), None), (room(), None));
        assert_eq!(
            routed(&room(), Some("Planning")),
            (
                room().dm(),
                Some("(for #Planning, which was deleted)".to_string())
            )
        );
        let legacy = DeskTarget {
            place: DeskPlace::LegacyRoom {
                slug: "planning".into(),
            },
            channel: DESK_CHANNEL.into(),
            device: None,
            spoken: false,
        };
        assert_eq!(
            routed(&legacy, None),
            (legacy.dm(), Some("(from #planning)".to_string()))
        );
    }

    /// A delivery for a room of this hub's own desk is posted into it, in
    /// its thread, under the agent's name, with its files and its kind; the
    /// drain posting the same message again is a no-op on its source. A
    /// room this desk doesn't hold is left to the drain.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_delivery_for_a_room_of_this_hubs_desk_is_posted_into_its_thread() {
        use workforce_desk::rooms::{source_key, NewMessage, NewRoom};
        use workforce_postgres::test_support::with_test_pool;
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = crate::desk_crew::tests::desk(pool, dir.path()).await;
            let room = desk
                .create_room(NewRoom {
                    name: "Release".into(),
                    members: Vec::new(),
                    default_member: None,
                    ..Default::default()
                })
                .await
                .unwrap();
            let ask = desk
                .post(
                    room.id,
                    NewMessage {
                        author: "you".into(),
                        content: "remind me".into(),
                        ..NewMessage::default()
                    },
                )
                .await
                .unwrap()
                .message;
            let target = DeskTarget {
                place: DeskPlace::Room {
                    room: room.id,
                    name: room.name.clone(),
                    thread: Some(ask.id),
                },
                channel: room.channel.clone(),
                device: None,
                spoken: false,
            };
            let delivered = Delivered {
                session_id: "s1".into(),
                message_id: "m1".into(),
            };
            let file = DeskFile {
                artifact_id: "art_1".into(),
                agent_id: "scout".into(),
                filename: "chart.png".into(),
                media_type: "image/png".into(),
                size: 9,
                width: Some(2),
                height: Some(1),
                caption: None,
            };
            let mark = DeskMark {
                delivery: Some(DeliveryKind::Reminder),
                files: vec![file],
                ..target.place.mark()
            };
            for _ in 0..2 {
                let posted = into_own_room(
                    &desk,
                    "scout",
                    &target,
                    &delivered,
                    "🔔 Reminder: ship it",
                    &mark,
                )
                .await
                .unwrap();
                assert!(posted);
            }
            let thread = desk
                .room_messages(
                    room.id,
                    workforce_desk::rooms::Page::newest(Some(ask.id), 50),
                )
                .await
                .unwrap();
            assert_eq!(thread.len(), 1, "posted once");
            let reminder = &thread[0];
            assert_eq!(
                (
                    reminder.author.as_str(),
                    reminder.content.as_str(),
                    reminder.source.as_deref(),
                    reminder.delivery
                ),
                (
                    "local/scout",
                    "🔔 Reminder: ship it",
                    Some(source_key("local", "scout", "m1").as_str()),
                    Some(DeliveryKind::Reminder)
                )
            );
            let shown = &reminder.attachments[0];
            assert_eq!(
                (
                    shown.artifact_id.as_str(),
                    shown.hub.as_deref(),
                    shown.agent.as_deref()
                ),
                ("art_1", Some("local"), Some("scout"))
            );

            let elsewhere = DeskTarget {
                channel: format!("desk:{}", Uuid::new_v4()),
                ..target.clone()
            };
            let batch = DeskBatch {
                id: "b1".into(),
                since: chrono::Utc::now(),
                card: "m2".into(),
            };
            let approval = DeskMark {
                delivery: Some(DeliveryKind::Approval),
                request_id: Some("req-1".into()),
                batch: Some(batch.clone()),
                ..target.place.mark()
            };
            let asked = Delivered {
                message_id: "m2".into(),
                ..delivered.clone()
            };
            assert!(
                into_own_room(&desk, "scout", &target, &asked, "May I?", &approval)
                    .await
                    .unwrap()
            );
            let thread = desk
                .room_messages(
                    room.id,
                    workforce_desk::rooms::Page::newest(Some(ask.id), 50),
                )
                .await
                .unwrap();
            assert_eq!(thread[1].request_id.as_deref(), Some("req-1"));
            assert_eq!(
                thread[1].batch.as_ref(),
                Some(&batch),
                "the room's card reads its batch"
            );
            for elsewhere in [elsewhere, target.dm()] {
                assert!(
                    !into_own_room(&desk, "scout", &elsewhere, &delivered, "x", &approval)
                        .await
                        .unwrap()
                );
            }
        })
        .await;
    }
}
