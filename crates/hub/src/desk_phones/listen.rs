//! `GET /api/desk/dm/{agent}/listen`: a phone hears its person's own DM with
//! an agent that takes its messages, as the turns there are written, on a
//! WebSocket that only listens. What it says and stops goes through the
//! routes for those; all it may send here is `{"type": "ping"}`, answered
//! `{"type": "pong"}`.
//!
//! It gets the frames a Desk connection to the DM gets, less what the
//! conversation doesn't show a phone ([`heard`]) and with what that hides
//! hidden ([`hidden`]): `connected` first, then, joining a running turn, its
//! `turn_snapshot`. A turn's frames carry its `turn_ref`, the id of the
//! message the phone said, and `answers`, those of every message it answers,
//! the ones that joined it included. A message that isn't the turn's answer
//! has its `kind`, as an agent's quick reply does. After `resync` or
//! `session_rollover` the conversation is read again.
//!
//! Whether the phone may still hear it is looked at throughout, and the
//! socket closed once it may not (1008). A phone that can't keep up is told
//! to read again, then closed (1013).

mod heard;
mod hidden;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_desk::conversations::Author;
use workforce_desk::phone::{Phone, PhoneRefused};
use workforce_desk::Speaker;
use workforce_nats::chat::TurnControl;

use self::heard::{said_under, Frame, Heard, Hearing, NOTE};
use super::reach::{Reach, Unreached};
use crate::boss::newer_word::given_to_turn;
use crate::boss::person::Via;
use crate::boss::work::asks::GIVEN_WITHIN;
use crate::broadcast::{BroadcastMessage, TURN_END, USER_MESSAGE};
use crate::desk_crew::{name_of, CrewHub};
use crate::gateway::{room_to_resync, steer, GatewayState, WatchGuard};
use crate::serve::AgentService;
use crate::socket_limits::bounded;

/// What a computer that has this route, and takes a message said aloud as
/// `spoken`, offers its phones.
pub(crate) const FEATURE: &str = "desk.phone_listen";

/// The largest message a phone sends here.
const SENT_MAX: usize = 4 * 1024;
/// How often it is looked at whether the phone may still listen, and to
/// which session.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How long a phone may take to receive one frame.
const TAKEN_WITHIN: Duration = Duration::from_secs(30);
/// How long a turn in a session the DM went on from may say nothing before
/// it is asked whether it still runs.
const QUIET: Duration = Duration::from_secs(20);

/// Why the hub closes the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closing {
    NotAllowed,
    TooSlow,
    Stopping,
}

impl Closing {
    fn frame(self) -> CloseFrame {
        let (code, reason) = match self {
            Self::NotAllowed => (close_code::POLICY, "This phone may no longer listen here."),
            Self::TooSlow => (close_code::AGAIN, "The phone fell behind."),
            Self::Stopping => (close_code::AGAIN, "The hub is restarting."),
        };
        CloseFrame {
            code,
            reason: reason.into(),
        }
    }
}

/// How the socket ends: closed by the hub, or gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    Closed(Closing),
    Gone,
}

pub(super) async fn listen(
    ws: WebSocketUpgrade,
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
) -> Response {
    let dm = match Dm::of(state, phone, agent).await {
        Ok(dm) => dm,
        Err(refused) => return refused,
    };
    let Some(view) = dm.phone.view() else {
        let why = "This phone has too much open at once.";
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": why }))).into_response();
    };
    bounded(ws, SENT_MAX)
        .on_upgrade(move |socket| async move {
            let _view = view;
            dm.told(socket).await
        })
        .into_response()
}

/// A session of the DM, its progress held on this copy of the hub.
struct Watched {
    sid: String,
    _progress: Option<WatchGuard>,
}

/// The DM a phone listens to.
struct Dm {
    state: Arc<GatewayState>,
    phone: Phone,
    agent: String,
    person: String,
    service: Arc<AgentService>,
    crew: Arc<CrewHub>,
    on: Watched,
    /// The session the DM went on to, while a turn in the one before is
    /// heard to its end.
    next: Option<Watched>,
    hearing: Hearing,
    heard_at: Instant,
}

impl Dm {
    async fn of(state: Arc<GatewayState>, phone: Phone, agent: String) -> Result<Self, Response> {
        let allowed = phone
            .standing()
            .await
            .map_err(IntoResponse::into_response)?;
        let crew =
            crate::desk_crew::for_state(&state).ok_or_else(|| Unreached::Unseen.into_response())?;
        let service = Reach::new(&state, &crew, &allowed)
            .talks_with(&agent)
            .map_err(IntoResponse::into_response)?;
        let session = service
            .sessions
            .get_or_create(DESK_CHANNEL, &allowed.person, &agent)
            .map_err(|e| {
                tracing::warn!(%agent, error = %format!("{e:#}"), "an agent's DM couldn't be read for a phone to listen");
                let why = "Desk couldn't open this conversation just now. Try again.";
                (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": why }))).into_response()
            })?;
        Ok(Self {
            on: Watched {
                sid: session.id,
                _progress: None,
            },
            hearing: Hearing::of(!crew.runs_classic(&agent)),
            person: allowed.person,
            next: None,
            heard_at: Instant::now(),
            state,
            phone,
            agent,
            service,
            crew,
        })
    }

    /// Tells `socket` the DM until either side ends it.
    async fn told(mut self, socket: WebSocket) {
        let (mut sender, mut receiver) = socket.split();
        let over = async {
            // Heard from before it is said to be, so nothing is missed.
            let mut broadcasts = self.state.broadcast_tx.subscribe();
            self.on = self.watched(self.on.sid.clone()).await;
            let mut looks = tokio::time::interval(LOOK_EVERY);
            looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut resynced = VecDeque::new();
            let connected = Frame {
                features: vec![FEATURE],
                ..Frame::of("connected", &self.on.sid)
            };
            let mut frames = vec![connected];
            self.asks();
            let drained = self.state.drain_token.clone();
            loop {
                for frame in frames.drain(..) {
                    self.send(&mut sender, &frame).await?;
                }
                frames = tokio::select! {
                    biased;
                    () = self.phone.gone() => return Err(Over::Closed(Closing::NotAllowed)),
                    () = drained.cancelled() => return Err(Over::Closed(Closing::Stopping)),
                    _ = looks.tick() => self.look().await?,
                    sent = receiver.next() => match sent {
                        Some(Ok(Message::Text(text))) if pings(&text) => {
                            vec![Frame::of("pong", &self.on.sid)]
                        }
                        Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Over::Gone),
                        Some(Ok(_)) => Vec::new(),
                    },
                    broadcast = broadcasts.recv() => match broadcast {
                        Ok(msg) => self.hears(msg).await,
                        Err(RecvError::Lagged(missed)) => {
                            tracing::warn!(phone = %self.phone.id(), missed, "a listening phone fell behind");
                            if !room_to_resync(&mut resynced, std::time::Instant::now()) {
                                return Err(Over::Closed(Closing::TooSlow));
                            }
                            self.hearing.missed();
                            self.asks();
                            vec![Frame::resync(&self.on.sid)]
                        }
                        Err(RecvError::Closed) => return Err(Over::Closed(Closing::Stopping)),
                    },
                };
            }
        };
        let over: Result<std::convert::Infallible, Over> = over.await;
        if let Err(Over::Closed(why)) = over {
            let close = sender.send(Message::Close(Some(why.frame())));
            let _ = tokio::time::timeout(LOOK_EVERY, close).await;
        }
    }

    /// Sends `frame`, unless the phone is let in no longer or doesn't take
    /// it in time.
    async fn send(
        &self,
        sender: &mut SplitSink<WebSocket, Message>,
        frame: &Frame,
    ) -> Result<(), Over> {
        let text = match serde_json::to_string(frame) {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(error = %e, "encoding a frame for a listening phone");
                return Ok(());
            }
        };
        tokio::select! {
            biased;
            () = self.phone.gone() => Err(Over::Closed(Closing::NotAllowed)),
            sent = tokio::time::timeout(TAKEN_WITHIN, sender.send(Message::Text(text.into()))) => {
                match sent {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => Err(Over::Gone),
                    Err(_) => Err(Over::Closed(Closing::TooSlow)),
                }
            }
        }
    }

    async fn watched(&self, sid: String) -> Watched {
        let progress = match self.state.nats.as_ref() {
            Some(nats) => Some(
                self.state
                    .progress_forwarders
                    .watch(
                        nats,
                        workforce_nats::subjects::agent_progress(&self.agent, &sid),
                        &sid,
                        self.state.broadcast_tx.clone(),
                    )
                    .await,
            ),
            None => None,
        };
        Watched {
            sid,
            _progress: progress,
        }
    }

    /// Asks the turn running in the DM, wherever it runs, how it stands.
    fn asks(&self) {
        let (state, service) = (Arc::clone(&self.state), Arc::clone(&self.service));
        let sid = self.on.sid.clone();
        tokio::spawn(async move {
            steer(state.nats.as_ref(), &service, &sid, TurnControl::Snapshot).await;
        });
    }

    /// Looks again at whether the phone may listen, and at which session the
    /// DM is on. While what it may do can't be read it listens on, until its
    /// link takes it for gone.
    async fn look(&mut self) -> Result<Vec<Frame>, Over> {
        let out = Over::Closed(Closing::NotAllowed);
        let allowed = match self.phone.standing().await {
            Ok(allowed) if allowed.person == self.person => allowed,
            Err(PhoneRefused::Unavailable) => return Ok(Vec::new()),
            _ => return Err(out),
        };
        self.crew = crate::desk_crew::for_state(&self.state).ok_or(out)?;
        self.service = Reach::new(&self.state, &self.crew, &allowed)
            .talks_with(&self.agent)
            .map_err(|_| out)?;
        let head = match self.service.sessions.find(DESK_CHANNEL, &self.person) {
            Ok(Some(head)) => head.id,
            Ok(None) => return Ok(Vec::new()),
            Err(e) => {
                tracing::warn!(agent = %self.agent, error = %format!("{e:#}"), "an agent's DM couldn't be read for a phone that listens");
                return Ok(Vec::new());
            }
        };
        if head == self.on.sid {
            self.next = None;
            return Ok(Vec::new());
        }
        if self.next.as_ref().is_none_or(|next| next.sid != head) {
            self.next = Some(self.watched(head).await);
        }
        let ended = !self.hearing.open() || (self.heard_at.elapsed() > QUIET && !self.runs().await);
        Ok(match ended {
            true => self.moves_on().into_iter().collect(),
            false => Vec::new(),
        })
    }

    /// Whether a turn runs in the session listened to.
    async fn runs(&mut self) -> bool {
        self.heard_at = Instant::now();
        let nats = self.state.nats.as_ref();
        steer(nats, &self.service, &self.on.sid, TurnControl::Snapshot)
            .await
            .applied()
    }

    /// Goes on in the session the DM went on to.
    fn moves_on(&mut self) -> Option<Frame> {
        self.on = self.next.take()?;
        self.hearing = Hearing::of(!self.crew.runs_classic(&self.agent));
        self.asks();
        Some(Frame {
            content: self.on.sid.clone(),
            ..Frame::of("session_rollover", &self.on.sid)
        })
    }

    /// What `msg` tells the phone: nothing, unless it is of the DM.
    async fn hears(&mut self, msg: BroadcastMessage) -> Vec<Frame> {
        if msg.target_channel.is_some() || msg.target_identity.is_some() {
            return Vec::new();
        }
        let next = self.next.as_ref().is_some_and(|n| n.sid == msg.session_id);
        // A turn that moved to a new session as it began is heard there.
        let moved = match next && !self.hearing.open() {
            true => self.moves_on(),
            false => None,
        };
        if msg.session_id != self.on.sid {
            return Vec::new();
        }
        self.heard_at = Instant::now();
        let mut frames: Vec<Frame> = moved.into_iter().collect();
        let over = msg.msg_type == TURN_END;
        for heard in self.hearing.hears(msg) {
            match heard {
                Heard::Frame(frame) => frames.push(*frame),
                Heard::Kept(id) => frames.extend(self.kept(id).await),
                Heard::Anew => self.asks(),
            }
        }
        if !self.crew.runs_classic(&self.agent) {
            for frame in frames
                .iter_mut()
                .filter(|f| f.answers_messages() && f.answers.is_empty())
            {
                frame.answers = self.given(None).await;
            }
        }
        if over {
            frames.extend(self.moves_on());
        }
        frames
    }

    /// The message of the DM kept under `id`, as the conversation shows it;
    /// none for one it doesn't show there, or that is in a thread.
    async fn kept(&self, id: String) -> Option<Frame> {
        let (service, sid) = (Arc::clone(&self.service), self.on.sid.clone());
        let read =
            tokio::task::spawn_blocking(move || {
                let store = service.sessions.as_ref();
                let agent = Speaker::agent(service.agent_id.as_str(), &name_of(&service));
                let kept = crate::desk_surface::message_in_chain(store, &sid, &id)?;
                eyre::Ok(kept.and_then(|(_, entry)| {
                    crate::desk_conversations::shown_as(store, &entry, &agent)
                }))
            })
            .await;
        let said = read
            .map_err(eyre::Report::from)
            .and_then(|read| read)
            .inspect_err(|e| {
                tracing::warn!(agent = %self.agent, error = %format!("{e:#}"), "a message couldn't be read for a phone that listens");
            })
            .ok()??;
        let mark = said.mark.unwrap_or_default();
        if mark.thread_of.is_some() || mark.reacts_to.is_some() {
            return None;
        }
        let theirs = said.from == Author::User;
        let aside = mark.note || mark.notice.is_some();
        let kind = match aside {
            true => Some(NOTE.to_string()),
            false => mark.delivery.and_then(|kind| {
                let kind = serde_json::to_value(kind).ok()?;
                kind.as_str().map(str::to_string)
            }),
        };
        let quick =
            mark.delivery == Some(workforce_common::channels::desk::DeliveryKind::QuickReply);
        let msg_type = match (theirs, said.attachments.is_empty()) {
            (true, _) => USER_MESSAGE,
            (false, true) => "message",
            (false, false) => "image",
        };
        Some(Frame {
            content: said.text,
            speakable: !theirs && !aside,
            id: Some(said.id),
            author: theirs
                .then(|| serde_json::to_value(&said.author).ok())
                .flatten(),
            answers: match (theirs, mark.turn) {
                (true, _) => Vec::new(),
                (false, Some(turn)) => self.given(Some(turn)).await,
                (false, None) if quick => self.hearing.answers().to_vec(),
                (false, None) => Vec::new(),
            },
            kind,
            request_id: mark.request_id,
            ..Frame::of(msg_type, &self.on.sid)
        })
    }

    /// The person's messages in the DM that `turn` of the boss's
    /// conversation answers, or its latest.
    async fn given(&self, turn: Option<String>) -> Vec<String> {
        let read = async {
            let conversation = self.on.sid.parse::<Uuid>().ok()?;
            let store = &self.crew.bosses()?.store;
            let turn = match turn {
                Some(turn) => turn,
                None => store.conversation(conversation).await.ok()??.latest_turn(),
            };
            let since = store.now().await.ok()? - GIVEN_WITHIN;
            let words = store.person_words(conversation, since).await.ok()?;
            let given = words
                .iter()
                .filter(|n| {
                    n.given_turn
                        .as_deref()
                        .is_some_and(|g| given_to_turn(g, &turn))
                })
                .filter_map(|n| match Via::of_dedupe(&n.notice.dedupe)? {
                    (Via::Desk, mark) => Some(said_under(mark)),
                    _ => None,
                })
                .collect();
            Some(given)
        };
        read.await.unwrap_or_default()
    }
}

/// Whether `text`, from the phone, asks if the hub is still there.
fn pings(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).is_ok_and(|asked| asked["type"] == "ping")
}
