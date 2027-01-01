//! `/ws/desk`: a Desk's hub link, one socket per paired hub, over which the
//! hub tells the person's Desk that one of their conversations gained a
//! message outside a live turn, and that their floor or their plans' usage
//! changed. It anchors no session and takes no chat; the Desk drains the
//! conversation it names through the conversation routes, and reads the
//! floor's routes again.
//!
//! Server → client: `{"type": "hello", "features": [...]}` once, then
//! `{"type": "desk_delivered", "agent_id", "channel", "session_id",
//! "message_id", "kind", "place", "spoken"}` per delivery,
//! `{"type": "floor_changed"}` / `{"type": "usage_changed"}` per change (the
//! first also when a boss is added, changed or gone, and to a phone when
//! whether it may run things changes, as which agents take its messages does
//! then: it reads `/api/agents` again too),
//! `{"type": "channels_changed", "agent_id", "channel"}` when a boss's
//! work channel or thread begins a turn the person didn't start there or
//! ends one, `{"type": "threads_changed", "agent_id", "channel"}` beside each,
//! a delivery to a DM thread and a read moved on one or on the DM, whose
//! answers its threads count unread, and with neither field
//! beside `notices_changed`, since what waits on the person marks threads,
//! `{"type": "talks_changed"}` when one of their talks between agents
//! changed, `{"type": "drafts_changed"}` when one of their Slack drafts or
//! sending rules changed, and `{"type": "pong"}` for each `{"type": "ping"}`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;
use workforce_common::channels::desk::{DeskDelivered, DeskSignal, DESK_CHANNEL};
use workforce_desk::phone::{gone, switched, Needs, Phone};

use crate::broadcast::{BroadcastMessage, DESK_DELIVERED};
use crate::desk_phones::listen;
use crate::desk_phones::reach::Reach;
use crate::gateway::{authenticate_ws, desk_features, ws_token, GatewayState};
use crate::signed_in_by::{self, SignedInBy, UNREAD_FOR};
use crate::socket_limits::{admit, bounded, Origin};

#[derive(Debug, Deserialize)]
pub(crate) struct LinkQuery {
    token: Option<String>,
}

/// What the hub sends on a link.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LinkFrame<'a> {
    Hello {
        features: Vec<String>,
    },
    DeskDelivered(&'a DeskDelivered),
    FloorChanged,
    UsageChanged,
    ReadChanged {
        agent_id: &'a str,
        channel: &'a str,
    },
    NoticesChanged,
    ChannelsChanged {
        agent_id: &'a str,
        channel: &'a str,
    },
    ThreadsChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        channel: Option<&'a str>,
    },
    LibraryChanged,
    CalendarsChanged,
    PipelinesChanged,
    TalksChanged,
    DraftsChanged,
    AppearanceChanged,
    VoicesChanged,
    Pong,
}

impl<'a> LinkFrame<'a> {
    /// Whether a phone hears it: what it says changed is on a route a phone
    /// may read ([`crate::desk_phones::routes`]), as its person's Needs you is
    /// of [`Self::NoticesChanged`].
    fn for_phones(&self) -> bool {
        match self {
            Self::Hello { .. }
            | Self::DeskDelivered(_)
            | Self::FloorChanged
            | Self::ReadChanged { .. }
            | Self::NoticesChanged
            | Self::ChannelsChanged { .. }
            | Self::ThreadsChanged { .. }
            | Self::AppearanceChanged
            | Self::VoicesChanged
            | Self::Pong => true,
            Self::UsageChanged
            | Self::LibraryChanged
            | Self::CalendarsChanged
            | Self::PipelinesChanged
            | Self::TalksChanged
            | Self::DraftsChanged => false,
        }
    }

    /// The `threads_changed` sent beside it, when what it says moved a DM
    /// thread's replies, mark or unread: of that thread when it names one,
    /// of any of the agent's when it names the DM, whose answers are unread
    /// in their threads until read there, else of every thread.
    fn threads_moved(&self) -> Option<Self> {
        let of = |agent_id: &'a str, channel: &'a str| Self::ThreadsChanged {
            agent_id: Some(agent_id),
            channel: Some(channel),
        };
        let a_thread = |channel: &str| workforce_core::desk::dm_thread_parent(channel).is_some();
        match self {
            Self::ChannelsChanged { agent_id, channel } => Some(of(agent_id, channel)),
            Self::ReadChanged { agent_id, channel }
                if a_thread(channel) || *channel == DESK_CHANNEL =>
            {
                Some(of(agent_id, channel))
            }
            Self::DeskDelivered(d) if a_thread(&d.channel) => Some(of(&d.agent_id, &d.channel)),
            Self::NoticesChanged => Some(Self::ThreadsChanged {
                agent_id: None,
                channel: None,
            }),
            _ => None,
        }
    }

    /// The frame `signal`, as `msg` carries it, is sent as.
    fn signal(signal: DeskSignal, msg: &'a BroadcastMessage) -> Self {
        match signal {
            DeskSignal::Floor => Self::FloorChanged,
            DeskSignal::Usage => Self::UsageChanged,
            DeskSignal::Read => Self::ReadChanged {
                agent_id: msg.agent_id.as_deref().unwrap_or_default(),
                channel: &msg.content,
            },
            DeskSignal::Notices => Self::NoticesChanged,
            DeskSignal::Channels => Self::ChannelsChanged {
                agent_id: msg.agent_id.as_deref().unwrap_or_default(),
                channel: &msg.content,
            },
            DeskSignal::Library => Self::LibraryChanged,
            DeskSignal::Calendars => Self::CalendarsChanged,
            DeskSignal::Pipelines => Self::PipelinesChanged,
            DeskSignal::Talks => Self::TalksChanged,
            DeskSignal::Drafts => Self::DraftsChanged,
            DeskSignal::Appearance => Self::AppearanceChanged,
            DeskSignal::Voices => Self::VoicesChanged,
        }
    }
}

/// Whose link it is: a person, and whether they hold this hub, so hear
/// what changed of its own (its Desk sessions, its shared logins).
#[derive(Debug)]
struct Listener {
    identity: String,
    holding: Holding,
}

/// How long a look at whether they hold the hub may take. A link that opens
/// waits for it; missing one costs little, as the next ping looks again.
const LOOKS_WITHIN: Duration = Duration::from_secs(2);

/// What is said to those who hold the hub and to no one else.
static HOLDERS: [LinkFrame<'static>; 4] = [
    LinkFrame::FloorChanged,
    LinkFrame::UsageChanged,
    LinkFrame::AppearanceChanged,
    LinkFrame::VoicesChanged,
];

/// Whether a link's person holds this hub, as last read.
#[derive(Debug)]
struct Holding {
    holds: bool,
    read_at: Instant,
    /// Held by the look under way, for as long as its thread runs.
    looking: Arc<tokio::sync::Mutex<()>>,
}

impl Holding {
    fn unread() -> Self {
        Self {
            holds: false,
            read_at: Instant::now(),
            looking: Arc::default(),
        }
    }

    /// Whether they hold it, as last read, which they do for [`UNREAD_FOR`]
    /// at most: each ping reads it again.
    fn now(&self) -> bool {
        self.holds && self.read_at.elapsed() < UNREAD_FOR
    }

    /// Reads it again, one read at a time.
    async fn look(&mut self, read: impl FnOnce() -> eyre::Result<bool> + Send + 'static) {
        let Ok(looking) = Arc::clone(&self.looking).try_lock_owned() else {
            return;
        };
        let read = tokio::task::spawn_blocking(move || {
            let _looking = looking;
            read()
        });
        if let Ok(Ok(Ok(holds))) = tokio::time::timeout(LOOKS_WITHIN, read).await {
            self.holds = holds;
            self.read_at = Instant::now();
        }
    }
}

impl Listener {
    async fn new(state: &GatewayState, identity: String) -> Self {
        let mut listener = Self {
            identity,
            holding: Holding::unread(),
        };
        listener.look(state).await;
        listener
    }

    /// Reads again whether they hold the hub.
    async fn look(&mut self, state: &GatewayState) {
        let has_desk = crate::desk_driver::desk().is_some();
        let (people, person) = (state.identity_store.clone(), self.identity.clone());
        self.holding
            .look(move || match has_desk {
                true => crate::desk_floor::holder_read(people.as_ref(), Some(&person)),
                false => Ok(false),
            })
            .await;
    }
}

/// What a client sends on a link.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LinkRequest {
    Ping,
}

impl LinkRequest {
    /// What a phone needs to send it.
    fn needs(&self) -> Needs {
        match self {
            Self::Ping => Needs::Nothing,
        }
    }
}

/// What a broadcast tells `listener`'s link, if it is for them.
fn admitted<'a>(msg: &'a BroadcastMessage, listener: &Listener) -> Option<LinkFrame<'a>> {
    let theirs = msg.target_identity.as_deref() == Some(listener.identity.as_str());
    match DeskSignal::of_frame(&msg.msg_type) {
        Some(signal) if signal.personal() => theirs.then(|| LinkFrame::signal(signal, msg)),
        Some(signal) => (theirs
            || (msg.target_identity.is_none() && (listener.holding.now() || signal.everyones())))
        .then(|| LinkFrame::signal(signal, msg)),
        None => (msg.msg_type == DESK_DELIVERED && theirs)
            .then_some(msg.delivered.as_ref())
            .flatten()
            .map(LinkFrame::DeskDelivered),
    }
}

/// Upgrade a hub link. It is a person's: a device paired to nobody, or a
/// token naming nobody, is refused with 403 `link_requires_identity`.
pub(crate) async fn handler(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    Query(query): Query<LinkQuery>,
    State(state): State<Arc<GatewayState>>,
    extensions: axum::http::Extensions,
) -> Response {
    // The token the handshake was admitted with, header or query: each ping
    // checks it again, so it must be the same one.
    let token = ws_token(&headers, query.token.as_deref());
    let origin = Origin::of(&state, &headers, &extensions);
    let (caller, slot) = match admit(&state, "/ws/desk", origin, &token).await {
        Ok(admitted) => admitted,
        Err(refused) => return refused,
    };
    let Some(identity) = caller.identity_id else {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "link_requires_identity" })),
        )
            .into_response();
    };
    if caller
        .scopes
        .as_ref()
        .is_some_and(|scopes| !crate::jwt::has_scope(scopes, crate::jwt::SCOPE_SESSIONS))
    {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "link_requires_sessions" })),
        )
            .into_response();
    }
    let listener = Listener::new(&state, identity).await;
    let by = By::Token {
        token,
        signed_in_by: caller.signed_in_by,
    };
    bounded(ws, LINK_MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            run(socket, state, listener, by).await
        })
        .into_response()
}

/// [`handler`] on the routes built for a phone: its person's link, whatever
/// the request carries, for as long as the phone is let in.
pub(crate) async fn phone_handler(
    ws: WebSocketUpgrade,
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
) -> Response {
    let person = match phone.standing().await {
        Ok(allowed) => allowed.person,
        Err(refused) => return refused.into_response(),
    };
    let listener = Listener::new(&state, person).await;
    bounded(ws, LINK_MAX_MESSAGE)
        .on_upgrade(move |socket| run(socket, state, listener, By::Phone(phone)))
        .into_response()
}

/// What a link was admitted with.
enum By {
    Token {
        token: String,
        signed_in_by: Option<SignedInBy>,
    },
    Phone(Phone),
}

impl By {
    fn phone(&self) -> Option<&Phone> {
        match self {
            Self::Phone(phone) => Some(phone),
            Self::Token { .. } => None,
        }
    }

    /// The device whose own token it is.
    fn device(&self) -> Option<&SignedInBy> {
        match self {
            Self::Token { signed_in_by, .. } => signed_in_by.as_ref(),
            Self::Phone(_) => None,
        }
    }

    /// Whether it still names `person`.
    async fn names(&self, state: &GatewayState, person: &str) -> bool {
        match self {
            Self::Token { token, .. } => authenticate_ws(state, token)
                .await
                .is_ok_and(|caller| caller.identity_id.as_deref() == Some(person)),
            Self::Phone(phone) => phone.standing().await.is_ok_and(|a| a.person == person),
        }
    }
}

/// The largest message a hub link takes: its client only pings.
const LINK_MAX_MESSAGE: usize = 64 * 1024;

/// Whether what the link was admitted `by` still names `listener`'s person,
/// read again on each ping so a revoked device, an expired token or a
/// suspension ends their link; and, when it does, whether they hold the hub
/// is read again too.
async fn still_theirs(state: &GatewayState, by: &By, listener: &mut Listener) -> bool {
    let still = match by.device() {
        Some(device) => device.still_used().await,
        None => by.names(state, &listener.identity).await,
    };
    if still && by.device().is_none_or(SignedInBy::is_read) {
        listener.look(state).await;
    }
    still
}

/// The agents the phone a link was admitted `by` talks with now.
async fn talks_with(state: &Arc<GatewayState>, by: &By) -> Vec<String> {
    let Some(allowed) = by.phone().map(Phone::standing) else {
        return Vec::new();
    };
    let (Ok(allowed), Some(crew)) = (allowed.await, crate::desk_crew::for_state(state)) else {
        return Vec::new();
    };
    let reach = Reach::new(state, &crew, &allowed);
    let mut agents: Vec<String> = state
        .registry
        .agent_ids()
        .into_iter()
        .map(|id| id.0)
        .filter(|agent| reach.talks_with(agent).is_ok())
        .collect();
    agents.sort();
    agents
}

async fn send(
    socket: &mut futures::stream::SplitSink<WebSocket, Message>,
    frame: &LinkFrame<'_>,
) -> bool {
    match serde_json::to_string(frame) {
        Ok(text) => socket.send(Message::Text(text.into())).await.is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "encoding a hub link frame");
            true
        }
    }
}

/// Serve one link until either side ends it. A link that falls behind the
/// broadcast is closed rather than left silently short of signals: the Desk
/// reconnects and drains what changed since.
async fn run(socket: WebSocket, state: Arc<GatewayState>, mut listener: Listener, by: By) {
    let (mut sender, mut receiver) = socket.split();
    let mut broadcasts = state.broadcast_tx.subscribe();
    let mut runs = by.phone().and_then(Phone::runs);
    let mut talks = talks_with(&state, &by).await;
    let hello = LinkFrame::Hello {
        features: desk_features(true)
            .into_iter()
            .chain(by.phone().map(|_| listen::FEATURE.to_string()))
            .collect(),
    };
    if !send(&mut sender, &hello).await {
        return;
    }
    let over = signed_in_by::over(by.device());
    tokio::pin!(over);
    loop {
        tokio::select! {
            () = &mut over => {
                let _ = sender.send(Message::Close(None)).await;
                return;
            }
            () = gone(by.phone()) => {
                let _ = sender.send(Message::Close(None)).await;
                return;
            }
            now = switched(by.phone(), runs) => {
                runs = Some(now);
                talks = talks_with(&state, &by).await;
                if !send(&mut sender, &LinkFrame::FloorChanged).await {
                    return;
                }
            }
            broadcast = broadcasts.recv() => match broadcast {
                Ok(msg) => {
                    let frames = admitted(&msg, &listener)
                        .filter(|f| by.phone().is_none() || f.for_phones())
                        .map(|f| [f.threads_moved(), Some(f)])
                        .into_iter()
                        .flatten()
                        .flatten()
                        .rev();
                    for frame in frames {
                        if !send(&mut sender, &frame).await {
                            return;
                        }
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "a Desk hub link fell behind; closing it to be drained");
                    let _ = sender.send(Message::Close(None)).await;
                    return;
                }
                Err(RecvError::Closed) => return,
            },
            incoming = receiver.next() => match incoming {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<LinkRequest>(&text) {
                    Ok(asked) if by.phone().is_some_and(|p| !p.has(asked.needs())) => {}
                    Ok(LinkRequest::Ping) => {
                        let held = listener.holding.now();
                        if !still_theirs(&state, &by, &mut listener).await {
                            return;
                        }
                        // What changed while they didn't was not said.
                        let is_new = !held && listener.holding.now();
                        let missed = HOLDERS
                            .iter()
                            .filter(|f| by.phone().is_none() || f.for_phones());
                        for frame in missed.take_while(|_| is_new) {
                            if !send(&mut sender, frame).await {
                                return;
                            }
                        }
                        let now = talks_with(&state, &by).await;
                        // Said once: what was missed begins with it.
                        let has_moved = talks != now && !is_new;
                        talks = now;
                        if has_moved && !send(&mut sender, &LinkFrame::FloorChanged).await {
                            return;
                        }
                        if !send(&mut sender, &LinkFrame::Pong).await {
                            return;
                        }
                    }
                    Err(e) => tracing::debug!(error = %e, "an unreadable hub link frame"),
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::channels::desk::{DeliveryKind, DeskPlace};

    fn delivered() -> DeskDelivered {
        DeskDelivered {
            agent_id: "scout".into(),
            channel: "desk".into(),
            session_id: "s1".into(),
            message_id: "m1".into(),
            kind: DeliveryKind::Job,
            place: DeskPlace::Dm { thread: None },
            spoken: false,
        }
    }

    fn listener(identity: &str, holds: bool) -> Listener {
        Listener {
            identity: identity.into(),
            holding: Holding {
                holds,
                ..Holding::unread()
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn who_holds_the_hub_while_it_cannot_be_read() {
        let mut holding = Holding::unread();
        assert!(!holding.now());
        holding.look(|| Ok(true)).await;
        tokio::time::advance(UNREAD_FOR - Duration::from_secs(1)).await;
        holding.look(|| eyre::bail!("no")).await;
        assert!(holding.now());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!holding.now());
        holding.look(|| Ok(true)).await;
        assert!(holding.now());
        holding.look(|| Ok(false)).await;
        assert!(!holding.now());
    }

    #[tokio::test(start_paused = true)]
    async fn one_look_at_a_time() {
        let mut holding = Holding::unread();
        holding.look(|| Ok(true)).await;
        let another = Arc::clone(&holding.looking).lock_owned().await;
        holding.look(|| Ok(false)).await;
        assert!(holding.now());
        drop(another);
        holding.look(|| Ok(false)).await;
        assert!(!holding.now());
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_that_takes_long() {
        let mut holding = Holding::unread();
        holding.look(|| Ok(true)).await;
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let long = holding.look(move || {
            let _ = ended.recv();
            Ok(false)
        });
        let time_passes = async {
            tokio::task::yield_now().await;
            tokio::time::advance(LOOKS_WITHIN).await;
        };
        tokio::join!(long, time_passes);
        assert!(holding.now());
        assert!(holding.looking.try_lock().is_err(), "its thread still runs");
        drop(end);
        drop(holding.looking.lock().await);
        holding.look(|| Ok(false)).await;
        assert!(!holding.now());
    }

    fn heard(msg: &BroadcastMessage, listener: &Listener) -> Option<serde_json::Value> {
        admitted(msg, listener).map(|frame| serde_json::to_value(frame).unwrap())
    }

    #[test]
    fn a_change_in_a_conversation_is_heard_by_its_persons_links_alone_and_names_it() {
        for (signal, frame) in [
            (DeskSignal::Read, "read_changed"),
            (DeskSignal::Channels, "channels_changed"),
        ] {
            let moved = BroadcastMessage::desk_changed_in(signal, "person-1", "allan", "desk");
            assert_eq!(
                heard(&moved, &listener("person-1", false)),
                Some(serde_json::json!({ "type": frame, "agent_id": "allan", "channel": "desk" }))
            );
            assert_eq!(
                heard(&moved, &listener("person-2", true)),
                None,
                "not even the holder's"
            );
            assert!(moved.for_links_only());
        }
    }

    /// What moves a DM thread's replies, mark or unread says so beside
    /// itself; what moves no thread doesn't.
    #[test]
    fn a_change_to_a_thread_says_threads_changed_beside_itself() {
        let thread = "desk:thread:7c9e6679-7425-40de-944b-e07fc1f90ae7";
        let moved = |frame: LinkFrame<'_>| {
            frame
                .threads_moved()
                .map(|f| serde_json::to_value(f).unwrap())
        };
        let of_thread = Some(serde_json::json!({
            "type": "threads_changed", "agent_id": "scout", "channel": thread,
        }));
        assert_eq!(
            moved(LinkFrame::ChannelsChanged {
                agent_id: "scout",
                channel: thread
            }),
            of_thread
        );
        assert_eq!(
            moved(LinkFrame::ReadChanged {
                agent_id: "scout",
                channel: thread
            }),
            of_thread
        );
        assert_eq!(
            moved(LinkFrame::ReadChanged {
                agent_id: "scout",
                channel: "desk"
            }),
            Some(serde_json::json!({
                "type": "threads_changed", "agent_id": "scout", "channel": "desk",
            })),
            "an answer read in the DM is read in its thread"
        );
        assert_eq!(
            moved(LinkFrame::ReadChanged {
                agent_id: "scout",
                channel: "desk:boss:general"
            }),
            None
        );
        let into_thread = DeskDelivered {
            agent_id: "scout".into(),
            channel: thread.into(),
            ..delivered()
        };
        assert_eq!(moved(LinkFrame::DeskDelivered(&into_thread)), of_thread);
        assert_eq!(moved(LinkFrame::DeskDelivered(&delivered())), None);
        assert_eq!(
            moved(LinkFrame::NoticesChanged),
            Some(serde_json::json!({ "type": "threads_changed" }))
        );
        for unmoved in [
            LinkFrame::FloorChanged,
            LinkFrame::TalksChanged,
            LinkFrame::Pong,
        ] {
            assert_eq!(moved(unmoved), None);
        }
        assert!(LinkFrame::ThreadsChanged {
            agent_id: None,
            channel: None
        }
        .for_phones());
    }

    #[test]
    fn a_link_hears_only_its_own_persons_deliveries() {
        let signal = BroadcastMessage::desk_delivered("person-1", delivered());
        assert_eq!(
            heard(&signal, &listener("person-1", false)),
            Some(serde_json::to_value(LinkFrame::DeskDelivered(&delivered())).unwrap())
        );
        assert_eq!(heard(&signal, &listener("person-2", true)), None);
        let message = BroadcastMessage::new("s1", "message", "hi");
        assert_eq!(heard(&message, &listener("person-1", true)), None);
    }

    #[test]
    fn a_link_hears_its_persons_changes_and_its_hubs_own_when_they_hold_it() {
        for (signal, frame) in [
            (DeskSignal::Floor, "floor_changed"),
            (DeskSignal::Usage, "usage_changed"),
        ] {
            let theirs = BroadcastMessage::desk_signal(signal, Some("person-1"));
            let hubs = BroadcastMessage::desk_signal(signal, None);
            let said = Some(serde_json::json!({ "type": frame }));
            assert_eq!(heard(&theirs, &listener("person-1", false)), said);
            assert_eq!(heard(&theirs, &listener("person-2", true)), None);
            assert_eq!(heard(&hubs, &listener("person-1", true)), said);
            assert_eq!(
                heard(&hubs, &listener("person-1", false)),
                None,
                "a hub's own change is only its holder's"
            );
        }
    }

    #[test]
    fn a_pipeline_moving_is_heard_by_whoever_may_read_it() {
        let own = BroadcastMessage::desk_signal(DeskSignal::Pipelines, Some("person-1"));
        let shared = BroadcastMessage::desk_signal(DeskSignal::Pipelines, None);
        let said = Some(serde_json::json!({ "type": "pipelines_changed" }));
        assert_eq!(heard(&own, &listener("person-1", false)), said);
        assert_eq!(heard(&own, &listener("person-2", true)), None);
        for listener in [listener("person-1", true), listener("person-2", false)] {
            assert_eq!(heard(&shared, &listener), said);
        }
    }

    #[test]
    fn a_link_hears_only_its_own_persons_notices() {
        let theirs = BroadcastMessage::desk_signal(DeskSignal::Notices, Some("person-1"));
        let hubs = BroadcastMessage::desk_signal(DeskSignal::Notices, None);
        assert_eq!(
            heard(&theirs, &listener("person-1", false)),
            Some(serde_json::json!({ "type": "notices_changed" }))
        );
        assert_eq!(heard(&theirs, &listener("person-2", true)), None);
        assert_eq!(heard(&hubs, &listener("person-1", true)), None);
    }

    #[test]
    fn only_the_holders_links_hear_that_desks_theme_or_voices_changed() {
        for (signal, frame) in [
            (DeskSignal::Appearance, "appearance_changed"),
            (DeskSignal::Voices, "voices_changed"),
        ] {
            let changed = BroadcastMessage::desk_signal(signal, None);
            assert_eq!(
                heard(&changed, &listener("person-1", true)),
                Some(serde_json::json!({ "type": frame }))
            );
            assert_eq!(heard(&changed, &listener("person-2", false)), None);
        }
    }

    #[test]
    fn those_who_hold_the_hub_are_told_what_no_one_else_is() {
        let told = |holds| {
            HOLDERS.each_ref().map(|frame| {
                let frame = serde_json::to_value(frame).unwrap();
                let signal = DeskSignal::of_frame(frame["type"].as_str().unwrap()).unwrap();
                let changed = BroadcastMessage::desk_signal(signal, None);
                heard(&changed, &listener("person-1", holds)) == Some(frame)
            })
        };
        assert_eq!([told(true), told(false)], [[true; 4], [false; 4]]);
    }

    #[test]
    fn a_link_hears_only_its_own_persons_talks_and_drafts() {
        for (signal, frame) in [
            (DeskSignal::Talks, "talks_changed"),
            (DeskSignal::Drafts, "drafts_changed"),
        ] {
            let theirs = BroadcastMessage::desk_signal(signal, Some("person-1"));
            let hubs = BroadcastMessage::desk_signal(signal, None);
            assert_eq!(
                heard(&theirs, &listener("person-1", false)),
                Some(serde_json::json!({ "type": frame }))
            );
            assert_eq!(heard(&theirs, &listener("person-2", true)), None);
            assert_eq!(heard(&hubs, &listener("person-1", true)), None);
        }
    }

    #[test]
    fn the_device_of_a_desk_hubs_administrator_hears_its_sessions_change() {
        use workforce_identity::store::IdentityStore;
        use workforce_identity::types::{Identity, IdentityRole};
        let store = workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap();
        let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
        let member = Identity::new("Member", IdentityRole::Member);
        store.create(&admin).unwrap();
        store.create(&member).unwrap();
        let store: Arc<dyn IdentityStore> = Arc::new(store);
        let link = |who: &Identity| {
            let identity = who.id.to_string();
            let holds = crate::desk_floor::holds_the_hub(Some(&store), true, Some(&identity));
            listener(&identity, holds)
        };
        let sessions = BroadcastMessage::desk_signal(DeskSignal::Floor, None);
        assert_eq!(
            heard(&sessions, &link(&admin)),
            Some(serde_json::json!({"type": "floor_changed"}))
        );
        assert_eq!(heard(&sessions, &link(&member)), None);
    }

    /// A Desk's link on a hub running Desk: what it hears of the hub's own
    /// sessions, as whose hub it is changes and can't be read.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_goes_by_who_holds_the_hub_now() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::remote_mcp::testing::{fixture_with_devices, pair_device, Fixture};
        use tokio_tungstenite::tungstenite::Message as Ws;
        use workforce_identity::store::IdentityStore;
        use workforce_identity::types::{Identity, IdentityRole};
        use workforce_pairing::{ApprovedDevice, PairingStore};
        use workforce_postgres::test_support::with_test_pool;

        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let desk = crate::desk_crew::tests::desk(pool, dir.path()).await;
            crate::desk_driver::install_desk_for_test(desk);
            let (fixture, devices) = fixture_with_devices(true);
            let mut sam = Identity::new("Sam", IdentityRole::SystemAdmin);
            fixture.identities.create(&sam).unwrap();
            let (mac, token) = pair_device(&fixture, &devices, &mut sam, "mac");
            let mac = ApprovedDevice {
                scopes: crate::jwt::device_scopes(),
                ..mac
            };
            devices.register_device(&mac).unwrap();

            let Fixture {
                state, identities, ..
            } = fixture;
            let unread = Arc::new(AtomicUsize::new(0));
            let state = Arc::new(GatewayState {
                identity_store: Some(Arc::new(crate::boss_links::tests::Flaky {
                    inner: identities.clone(),
                    fail: Arc::default(),
                    fails_by_id: Arc::clone(&unread),
                })),
                ..Arc::try_unwrap(state)
                    .ok()
                    .expect("the fixture's only handle")
            });
            let app = axum::Router::new()
                .route("/ws/desk", axum::routing::get(handler))
                .with_state(Arc::clone(&state));
            let served = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "ws://{}/ws/desk?token={token}",
                served.local_addr().unwrap()
            );
            tokio::spawn(async move { axum::serve(served, app).await });

            let open = async || tokio_tungstenite::connect_async(&url).await.unwrap().0;
            let ping = || Ws::text(r#"{"type":"ping"}"#);
            let says = |signal, whose: Option<&str>| {
                let said = BroadcastMessage::desk_signal(signal, whose);
                state.broadcast_tx.send(said).unwrap();
            };
            // What a link hears of the hub's own, before what is Sam's.
            let person = sam.id.to_string();
            let changes = || {
                says(DeskSignal::Floor, None);
                says(DeskSignal::Notices, Some(&person));
            };
            macro_rules! hears {
                ($link:ident, $($kind:literal),+) => {$(
                    let next = tokio::time::timeout(Duration::from_secs(20), $link.next());
                    let said = next.await.expect("in time").unwrap().unwrap();
                    let said: serde_json::Value =
                        serde_json::from_str(said.to_text().unwrap()).unwrap();
                    assert_eq!(said["type"], $kind);
                )+};
            }

            let mut link = open().await;
            hears!(link, "hello");
            changes();
            hears!(link, "floor_changed", "notices_changed", "threads_changed");

            for role in [IdentityRole::Member, IdentityRole::SystemAdmin] {
                let holds = role == IdentityRole::SystemAdmin;
                sam.set_role(role);
                identities.update(&sam).unwrap();
                link.send(ping()).await.unwrap();
                if holds {
                    hears!(link, "floor_changed", "usage_changed");
                    hears!(link, "appearance_changed", "voices_changed");
                }
                hears!(link, "pong");
                changes();
                if holds {
                    hears!(link, "floor_changed");
                }
                hears!(link, "notices_changed", "threads_changed");
            }

            unread.store(usize::MAX, Ordering::SeqCst);
            let mut link = open().await;
            hears!(link, "hello");
            changes();
            hears!(link, "notices_changed", "threads_changed");
            unread.store(0, Ordering::SeqCst);
            link.send(ping()).await.unwrap();
            hears!(link, "floor_changed", "usage_changed");
            hears!(link, "appearance_changed", "voices_changed", "pong");
            changes();
            hears!(link, "floor_changed", "notices_changed", "threads_changed");
        })
        .await;
    }

    #[test]
    fn the_frames_are_flat_and_typed() {
        assert_eq!(
            serde_json::to_value(LinkFrame::DeskDelivered(&delivered())).unwrap(),
            serde_json::json!({
                "type": "desk_delivered", "agent_id": "scout", "channel": "desk",
                "session_id": "s1", "message_id": "m1", "kind": "job",
                "place": {"kind": "dm"}, "spoken": false,
            })
        );
        assert_eq!(
            serde_json::to_value(LinkFrame::Hello {
                features: vec!["desk.place".into()]
            })
            .unwrap(),
            serde_json::json!({"type": "hello", "features": ["desk.place"]})
        );
        assert_eq!(
            serde_json::to_value(LinkFrame::Pong).unwrap(),
            serde_json::json!({"type": "pong"})
        );
        assert!(matches!(
            serde_json::from_str::<LinkRequest>(r#"{"type":"ping"}"#),
            Ok(LinkRequest::Ping)
        ));
    }
}
