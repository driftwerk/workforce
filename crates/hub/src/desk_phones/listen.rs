//! `GET /api/desk/dm/{agent}/listen`: a phone hears its person's own DM with
//! an agent that takes its messages, as the turns there are written, on a
//! WebSocket that only listens. What it says and stops goes through the
//! routes for those; all it may send here is `{"type": "ping"}`, answered
//! `{"type": "pong"}`.
//!
//! It gets the frames a Desk connection to the DM gets, less what the
//! conversation doesn't show a phone and with what that hides hidden
//! ([`heard`]): `connected` first, then, joining a running turn, its
//! `turn_snapshot`. A turn's frames carry its `turn_ref`, the id of the
//! message the phone said, and `answers`, those of every message it answers,
//! the ones that joined it included. A message that isn't the turn's answer
//! has its `kind`, as an agent's quick reply does, and what is has `answer`.
//! After `resync` or `session_rollover` the conversation is read again.
//!
//! Where each message the phone sent stands ([`super::messages`]) is told as
//! it connects and after `resync`, then as that changes: `message_state`.
//!
//! Whether the phone may still hear it is looked at throughout, and the
//! socket closed once it may not (1008). A phone that can't keep up is told
//! to read again, then closed (1013).

mod heard;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;
use workforce_common::channels::desk::{DeliveryKind, DeskMark};
use workforce_common::channels::DESK_CHANNEL;
use workforce_desk::conversations::Author;
use workforce_desk::phone::{Phone, PhoneRefused};
use workforce_desk::Speaker;
use workforce_nats::chat::TurnControl;

use self::heard::{said_under, Frame, Heard, Hearing, NOTE};
use super::messages::{Message as Sent, Sent as Messages};
use super::reach::{Reach, Unreached};
use crate::boss::helpers::is_helper;
use crate::boss::is_again;
use crate::boss::store::NoticeState;
use crate::boss::work::asks::{is_ask, message_of, messages_in, messages_of};
use crate::boss::work::held;
use crate::broadcast::{BroadcastMessage, RESYNC, TURN_END, USER_MESSAGE};
use crate::desk_crew::conversing::cards::{made_in, MadeIn};
use crate::desk_crew::deliver::sent_from;
use crate::desk_crew::{name_of, CrewHub};
use crate::desk_surface::Stamp;
use crate::gateway::{room_to_resync, steer, GatewayState, WatchGuard};
use crate::serve::AgentService;
use crate::socket_limits::bounded;

/// What a computer that has this route, and takes a message said aloud as
/// `spoken`, offers its phones.
pub(crate) const FEATURE: &str = "desk.phone_listen";

/// The largest message a phone sends here.
const SENT_MAX: usize = 4 * 1024;
/// The most messages a phone names to be told where they stand.
const NAMED_MAX: usize = 50;
/// How often it is looked at whether the phone may still listen, to which
/// session, and where its messages stand.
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

/// The messages of its own the phone asks after, by the ids it gave them.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Asks {
    #[serde(default)]
    messages: String,
}

impl Asks {
    /// None when that names no messages, or too many.
    fn named(&self) -> Option<Vec<Uuid>> {
        let ids = self.messages.split(',').filter(|id| !id.is_empty());
        let named: Vec<Uuid> = ids.map(str::parse).collect::<Result<_, _>>().ok()?;
        (named.len() <= NAMED_MAX).then_some(named)
    }
}

pub(super) async fn listen(
    ws: WebSocketUpgrade,
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
    Query(asks): Query<Asks>,
) -> Response {
    let Some(named) = asks.named() else {
        let why = "Those aren't messages this phone can ask after.";
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response();
    };
    let dm = match Dm::of(state, phone, agent, named).await {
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
    /// The turn a boss runs, as last read when it was heard to begin a call
    /// of its model: the next may have begun by the time its end is heard.
    turn: Option<String>,
    heard_at: Instant,
    standing: Standing,
    /// The ids the phone gave messages sent again, by those they are kept
    /// under.
    firsts: HashMap<Uuid, Uuid>,
}

/// Where the phone was told its messages stand.
#[derive(Default)]
struct Standing {
    /// Those it asked after.
    named: Vec<Uuid>,
    told: HashMap<Uuid, Sent>,
    /// Those seen to be over, their turn's end not heard.
    over: HashSet<Uuid>,
    /// What the turn that just ended answers: told of at once.
    ended: Option<Vec<String>>,
}

impl Standing {
    /// The phone is told all of `now`.
    fn all(&mut self, now: &[Sent]) {
        self.told = now.iter().map(|m| (m.id, m.clone())).collect();
        self.over.clear();
        self.ended = None;
    }

    /// Those of `now` that stand otherwise than the phone was told. The end
    /// of a turn that streams is told first: one over in the turn `open`
    /// streams waits for it, and one whose turn wasn't heard waits a look
    /// for what is on its way.
    fn changed(&mut self, now: Vec<Sent>, streams: bool, open: Option<&[String]>) -> Vec<Sent> {
        let ended = self.ended.take().unwrap_or_default();
        let named = |ids: &[String], id: Uuid| ids.iter().any(|i| *i == id.to_string());
        let (told, over) = (&self.told, &mut self.over);
        let changed: Vec<Sent> = now
            .into_iter()
            .filter(|m| told.get(&m.id) != Some(m))
            .filter(|m| {
                // Sent again, it has an end of its own.
                let before = told.get(&m.id).filter(|t| t.under == m.under);
                let ends = m.over() && m.kept && !before.is_some_and(Sent::over);
                if !streams || !ends || named(&ended, m.under) {
                    return true;
                }
                let seen = !over.insert(m.id);
                seen && !open.is_some_and(|open| named(open, m.under))
            })
            .collect();
        for m in &changed {
            self.over.remove(&m.id);
            self.told.insert(m.id, m.clone());
        }
        changed
    }
}

impl Dm {
    async fn of(
        state: Arc<GatewayState>,
        phone: Phone,
        agent: String,
        named: Vec<Uuid>,
    ) -> Result<Self, Response> {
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
            turn: None,
            heard_at: Instant::now(),
            standing: Standing {
                named,
                ..Standing::default()
            },
            firsts: HashMap::new(),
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
                ..self.anew("connected").await
            };
            let mut frames = vec![connected];
            self.asks();
            let drained = self.state.drain_token.clone();
            loop {
                for frame in frames.drain(..) {
                    let frame = self.as_named(frame).await;
                    self.send(&mut sender, &frame).await?;
                }
                if self.standing.ended.is_some() {
                    frames = self.stand_now().await;
                    continue;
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
                            self.turn = None;
                            self.asks();
                            vec![self.anew(RESYNC).await]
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

    fn sent(&self) -> Messages<'_> {
        Messages {
            state: &self.state,
            crew: &self.crew,
            service: &self.service,
            phone: self.phone.id(),
            person: &self.person,
        }
    }

    /// `frame`, its turn and what it answers by the ids the phone gave them.
    async fn as_named(&mut self, mut frame: Frame) -> Frame {
        for id in frame.turn_ref.iter_mut().chain(&mut frame.answers) {
            let Some(again) = id.parse::<Uuid>().ok().filter(|_| is_again(id)) else {
                continue;
            };
            let first = match self.firsts.get(&again).copied() {
                Some(first) => first,
                None => {
                    let all = self.sent().sent_again().await;
                    let first = match all {
                        Ok(all) => all.first(again),
                        Err(e) => {
                            tracing::warn!(agent = %self.agent, error = %format!("{e:#}"), "which message a phone sent again couldn't be read");
                            continue;
                        }
                    };
                    self.firsts.insert(again, first);
                    first
                }
            };
            *id = first.to_string();
        }
        frame
    }

    /// Where the phone's messages stand; none when that can't be read.
    async fn messages(&self) -> Option<Vec<Sent>> {
        self.sent().read(&self.standing.named)
            .await
            .inspect_err(|e| {
                tracing::warn!(agent = %self.agent, error = %format!("{e:#}"), "where a listening phone's messages stand couldn't be read");
            })
            .ok()
    }

    /// The frame `msg_type`, with where all the phone's messages stand.
    async fn anew(&mut self, msg_type: &str) -> Frame {
        let messages = self.messages().await;
        self.standing.all(messages.as_deref().unwrap_or_default());
        Frame {
            messages,
            ..Frame::of(msg_type, &self.on.sid)
        }
    }

    /// Those of the phone's messages that stand otherwise than it was told.
    async fn stand_now(&mut self) -> Vec<Frame> {
        let Some(now) = self.messages().await else {
            self.standing.ended = None;
            return Vec::new();
        };
        let open = self.hearing.open().then(|| self.hearing.answers());
        let streams = self.crew.runs_classic(&self.agent);
        self.standing
            .changed(now, streams, open)
            .into_iter()
            .map(|m| Frame::stands(&self.on.sid, m))
            .collect()
    }

    /// Asks the turn running in the DM, wherever it runs, how it stands.
    fn asks(&self) {
        let (state, service) = (Arc::clone(&self.state), Arc::clone(&self.service));
        let sid = self.on.sid.clone();
        tokio::spawn(async move {
            steer(state.nats.as_ref(), &service, &sid, TurnControl::Snapshot).await;
        });
    }

    /// Looks again at whether the phone may listen, at which session the DM
    /// is on, and at where the phone's messages stand. While what it may do
    /// can't be read it listens on, until its link takes it for gone.
    async fn look(&mut self) -> Result<Vec<Frame>, Over> {
        let mut frames = self.follows().await?;
        frames.extend(self.stand_now().await);
        Ok(frames)
    }

    async fn follows(&mut self) -> Result<Vec<Frame>, Over> {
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
        let moved = head != self.on.sid;
        if !moved {
            self.next = None;
        } else if self.next.as_ref().is_none_or(|next| next.sid != head) {
            self.next = Some(self.watched(head).await);
        }
        // Its end never came. No boss's turn can be asked whether it runs,
        // so only one it moved on from is.
        let asks = moved || self.crew.runs_classic(&self.agent);
        let quiet = self.hearing.open() && self.heard_at.elapsed() > QUIET;
        if quiet && asks && !self.runs().await {
            self.hearing = self.unheard();
            // It may only have been slow to say it runs.
            self.asks();
        }
        Ok(match self.hearing.open() {
            true => Vec::new(),
            false => self.moves_on().into_iter().collect(),
        })
    }

    fn unheard(&self) -> Hearing {
        Hearing::of(!self.crew.runs_classic(&self.agent))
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
        self.hearing = self.unheard();
        self.turn = None;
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
        if msg.msg_type == "typing" {
            self.turn = self.latest().await;
        }
        for heard in self.hearing.hears(msg) {
            match heard {
                Heard::Frame(frame) => frames.push(self.credited(*frame).await),
                Heard::Kept(id) => frames.extend(self.kept(id).await),
                Heard::Anew => self.asks(),
            }
        }
        if over {
            self.turn = None;
            let ended = frames.iter().filter(|f| f.msg_type == TURN_END);
            self.standing.ended = Some(ended.flat_map(|f| f.answers.clone()).collect());
            frames.extend(self.moves_on());
        }
        frames
    }

    /// The message of the DM kept under `id`, as the conversation shows it;
    /// none for one it doesn't show there, that is in a thread, or that has
    /// neither words nor files.
    async fn kept(&self, id: String) -> Option<Frame> {
        let (service, sid) = (Arc::clone(&self.service), self.on.sid.clone());
        let read = tokio::task::spawn_blocking(move || {
            let store = service.sessions.as_ref();
            let agent = Speaker::agent(service.agent_id.as_str(), &name_of(&service));
            let kept = crate::desk_surface::message_in_chain(store, &sid, &id)?;
            let said = kept
                .and_then(|(_, entry)| crate::desk_conversations::shown_as(store, &entry, &agent));
            eyre::Ok(said)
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
        let says_nothing = said.text.is_empty() && said.attachments.is_empty();
        if mark.thread_of.is_some() || mark.reacts_to.is_some() || says_nothing {
            return None;
        }
        let theirs = said.from == Author::User;
        let aside = mark.note || mark.notice.is_some();
        let quiet = is_quiet(&mark);
        let kind = match aside {
            true => Some(NOTE.to_string()),
            false => mark.delivery.and_then(|kind| {
                let kind = serde_json::to_value(kind).ok()?;
                kind.as_str().map(str::to_string)
            }),
        };
        let quick = mark.delivery == Some(DeliveryKind::QuickReply);
        // A helper tells the person in the DM, under what they asked.
        let helps = mark.told && mark.in_reply_to.is_some();
        let answers = match (theirs, mark.turn.as_deref()) {
            (true, _) => Vec::new(),
            (false, Some(turn)) => {
                let mut given = self.given(turn).await;
                if mark.told {
                    // What it answers of theirs from phones is kept, and only
                    // that is named. Of those written on a computer nothing
                    // is kept, so all its turn is on are named, one it
                    // doesn't answer too.
                    given.retain(|mark| sent_from(mark).is_none());
                }
                let mut answers: Vec<String> = given.iter().map(|mark| said_under(mark)).collect();
                if mark.told {
                    answers.extend(self.answered_by(&said.id).await);
                }
                match mark.in_reply_to.filter(|_| helps && answers.is_empty()) {
                    Some(row) => self.answered_beside(turn, row).await,
                    None => answers,
                }
            }
            (false, None) if self.crew.runs_classic(&self.agent) => match quick {
                true => self.hearing.answers().to_vec(),
                false => Vec::new(),
            },
            // A roundup is of no message.
            (false, None) if mark.told => Vec::new(),
            (false, None) => {
                let cards = said.desk.iter().flat_map(|desk| &desk.suggestions);
                let card = cards.map(|card| card.id.as_str()).next();
                self.raised_on(card).await
            }
        };
        // A boss's own word to the person is kept as an update whichever it
        // is: one that answers them is weighed as no report.
        let answer = match mark.told {
            true => mark.said.is_none() && (helps || !answers.is_empty()),
            false => !theirs && kind.is_none(),
        };
        let msg_type = match (theirs, said.attachments.is_empty()) {
            (true, _) => USER_MESSAGE,
            (false, true) => "message",
            (false, false) => "image",
        };
        Some(Frame {
            content: said.text,
            speakable: !theirs && !aside && !quiet,
            id: Some(said.id),
            author: theirs
                .then(|| serde_json::to_value(&said.author).ok())
                .flatten(),
            answers,
            answer,
            kind: kind.filter(|_| !answer),
            request_id: mark.request_id,
            ..Frame::of(msg_type, &self.on.sid)
        })
    }

    /// `frame`, of the turn a boss runs, naming what that answers when it
    /// says it of none.
    async fn credited(&mut self, frame: Frame) -> Frame {
        if !frame.answers_messages() || !frame.answers.is_empty() {
            return frame;
        }
        if self.turn.is_none() {
            self.turn = self.latest().await;
        }
        let answers = match &self.turn {
            Some(turn) => self.given(turn).await,
            None => Vec::new(),
        };
        let answers = answers.iter().map(|mark| said_under(mark)).collect();
        Frame { answers, ..frame }
    }

    /// The messages that something put before the person, in no turn's name,
    /// is about: what its helper was asked, when one made the `card`, else
    /// those of the turn that runs.
    async fn raised_on(&self, card: Option<&str>) -> Vec<String> {
        let maker = match card {
            Some(card) => self.maker_of(card).await,
            None => None,
        };
        let helped = match maker {
            Some(maker) => self.asked_of(maker, false).await,
            None => None,
        };
        match helped {
            Some(asked) => asked,
            None => self.given_now().await,
        }
    }

    /// The conversation here that the boss's card `id` was made in.
    async fn maker_of(&self, id: &str) -> Option<Uuid> {
        let card = self.crew.desk().store().suggestion(id).await;
        let card = card
            .inspect_err(|e| {
                tracing::warn!(card = id, error = %format!("{e:#}"), "where a boss's card was made couldn't be read for a phone");
            })
            .ok()??;
        match made_in(&card)? {
            MadeIn::Conversation(c) => Some(c),
            MadeIn::Link { .. } => None,
        }
    }

    /// What a helper answered in its `turn`, under the DM's `row`, when that
    /// is kept as the answer to no phone's message.
    async fn answered_beside(&self, turn: &str, row: Uuid) -> Vec<String> {
        let helper = turn.split(':').next().and_then(|id| id.parse().ok());
        let asked = match helper {
            Some(helper) => self.asked_of(helper, true).await,
            None => None,
        };
        asked.unwrap_or_else(|| vec![row.to_string()])
    }

    /// The person's messages in the DM that the helper `conversation` was
    /// asked, or the row it hangs on there when they asked it elsewhere;
    /// `beside` those from phones, unless one is all it was asked. None when
    /// it is no helper.
    async fn asked_of(&self, conversation: Uuid, beside: bool) -> Option<Vec<String>> {
        let read = async {
            let Some(bosses) = self.crew.bosses() else {
                return Ok(None);
            };
            let store = bosses.store.as_ref();
            let helper = store.conversation(conversation).await?;
            let Some(helper) = helper.filter(is_helper) else {
                return Ok(None);
            };
            let mut asks = held(store, &helper).await?;
            asks.retain(is_ask);
            let any = !beside || asks.len() == 1;
            let marks = asks.iter().filter_map(message_of);
            let named: Vec<String> = marks
                .filter(|mark| any || sent_from(mark).is_none())
                .map(said_under)
                .collect();
            eyre::Ok(Some(match named.is_empty() {
                true => helper.anchor().map(str::to_string).into_iter().collect(),
                false => named,
            }))
        };
        read.await.unwrap_or_else(|e| {
            tracing::warn!(%conversation, error = %format!("{e:#}"), "what a helper was asked couldn't be read for a phone");
            None
        })
    }

    /// The messages from phones that `row` is kept as the answer to: those a
    /// helper answers, and those its boss names.
    async fn answered_by(&self, row: &str) -> Vec<String> {
        let store = self.crew.desk().store();
        let read = store.phone_messages_answered_by(&self.agent, row).await;
        let ids = read
            .inspect_err(|e| {
                tracing::warn!(agent = %self.agent, error = %format!("{e:#}"), "which messages a boss's word answers couldn't be read for a phone");
            })
            .unwrap_or_default();
        ids.iter().map(Uuid::to_string).collect()
    }

    /// The latest turn of the boss's conversation; none of an agent that
    /// runs as none.
    async fn latest(&self) -> Option<String> {
        if self.crew.runs_classic(&self.agent) {
            return None;
        }
        let conversation = self.on.sid.parse::<Uuid>().ok()?;
        let read = self.crew.bosses()?.store.conversation(conversation).await;
        let read = read.inspect_err(|e| {
            tracing::warn!(%conversation, error = %format!("{e:#}"), "which turn a boss runs couldn't be read for a phone");
        });
        read.ok()?.map(|c| c.latest_turn())
    }

    /// The person's messages in the DM that the turn a boss runs answers:
    /// the one heard of, or its latest, while it has still to settle what
    /// it was given.
    async fn given_now(&self) -> Vec<String> {
        if let Some(turn) = &self.turn {
            if let Some(named) = self.given_still(turn).await {
                return named;
            }
        }
        match self.latest().await {
            Some(turn) => self.given_still(&turn).await.unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// The person's messages in the DM that `turn` of the boss's
    /// conversation answers, while it has still to settle some of what it was
    /// given.
    async fn given_still(&self, turn: &str) -> Option<Vec<String>> {
        let conversation = self.on.sid.parse().ok()?;
        let bosses = self.crew.bosses()?;
        let store = bosses.store.as_ref();
        let read = async {
            let given = store.given(conversation, turn).await?;
            if !given.iter().any(|n| n.state == NoticeState::Given) {
                return eyre::Ok(None);
            }
            messages_in(store, conversation, given).await.map(Some)
        };
        let marks = read.await.inspect_err(|e| {
            tracing::warn!(%turn, error = %format!("{e:#}"), "whether a boss's turn runs couldn't be read for a phone");
        });
        let marks = marks.ok()??;
        Some(marks.iter().map(|mark| said_under(mark)).collect())
    }

    /// The person's messages in the DM that `turn` of the boss's
    /// conversation answers, by the marks the DM keeps them under.
    async fn given(&self, turn: &str) -> Vec<String> {
        let (Ok(conversation), Some(bosses)) = (self.on.sid.parse(), self.crew.bosses()) else {
            return Vec::new();
        };
        let marks = messages_of(bosses.store.as_ref(), conversation, turn).await;
        marks
            .inspect_err(|e| {
                tracing::warn!(%turn, error = %format!("{e:#}"), "which messages a boss's turn answers couldn't be read for a phone");
            })
            .unwrap_or_default()
    }
}

/// Whether the message `mark` is of is there only to read: one of a session
/// the person muted, or a notice its sender posted quietly.
/// One of a talk or a draft isn't, whose stamp only leaves the pop-up to the
/// person's Needs you list; nor one that points to a channel, all the DM has
/// of what was said there; nor a report a boss weighed, whose stamp is the
/// person's setting for pop-ups.
fn is_quiet(mark: &DeskMark) -> bool {
    let tells_of_something = mark.talk.is_some() || mark.draft.is_some() || mark.pointer.is_some();
    let quietly = mark.delivery == Some(DeliveryKind::Notice)
        && mark.notify == Some(false)
        && mark.said.is_none()
        && !tells_of_something;
    quietly || mark.said.as_deref() == Stamp::MUTED.said
}

/// Whether `text`, from the phone, asks if the hub is still there.
fn pings(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).is_ok_and(|asked| asked["type"] == "ping")
}

#[cfg(test)]
mod tests {
    use workforce_desk::phone_message_store::{MessageState, PhoneMessage};
    use workforce_desk::store::build_pool;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::desk_phones::tests::hub;

    /// A look alone finds that the phone may listen no longer, before its
    /// link is taken for gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_look_ends_it_for_a_phone_removed_or_kept_from_the_agent_or_anothers() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub(pool, dir.path()).await;
            let dm = async || {
                let phone = hub.paired(true).await;
                let connected = hub.phones.connect(phone).await.unwrap();
                let state = Arc::clone(&hub.phones.state);
                let dm = Dm::of(state, connected, "scout".into(), Vec::new()).await;
                let mut dm = dm.expect("it may listen");
                assert!(dm.follows().await.is_ok());
                (phone, dm)
            };
            let refused = Some(Over::Closed(Closing::NotAllowed));

            let (_, mut anothers) = dm().await;
            anothers.person = Uuid::new_v4().to_string();
            assert_eq!(anothers.follows().await.err(), refused);

            let (phone, mut removed) = dm().await;
            let store = hub.other.store();
            assert!(store.phone_remove(&hub.person, phone).await.unwrap());
            assert_eq!(removed.follows().await.err(), refused);

            let (_, mut kept_from) = dm().await;
            hub.keep_from_scout();
            assert_eq!(kept_from.follows().await.err(), refused);
        })
        .await;
    }

    fn sent(id: Uuid, state: MessageState, kept: bool) -> Sent {
        Sent::from(PhoneMessage {
            id,
            state,
            kept,
            replies: Vec::new(),
            quiet: false,
        })
    }

    #[test]
    fn a_message_is_told_over_after_the_turn_that_answers_it_and_each_change_once() {
        let id = Uuid::new_v4();
        let open = [id.to_string()];
        let mut standing = Standing::default();
        let mut told = |state, streams, open: Option<&[String]>, ended: Option<&[String]>| {
            standing.ended = ended.map(<[String]>::to_vec);
            let told = standing.changed(vec![sent(id, state, true)], streams, open);
            told.len()
        };
        assert_eq!(told(MessageState::Answering, true, None, None), 1);
        assert_eq!(told(MessageState::Answering, true, None, None), 0);
        for _ in 0..3 {
            assert_eq!(told(MessageState::Answered, true, Some(&open), None), 0);
        }
        assert_eq!(told(MessageState::Answered, true, None, Some(&open)), 1);
        assert_eq!(told(MessageState::Answered, true, None, None), 0);

        // Another's turn, whose frames never came: told a look later.
        assert_eq!(told(MessageState::Answering, true, None, None), 1);
        assert_eq!(told(MessageState::Failed, true, None, None), 0);
        assert_eq!(told(MessageState::Failed, true, None, None), 1);
        // A boss's turn streams nothing that is waited for.
        assert_eq!(told(MessageState::Answering, false, None, None), 1);
        assert_eq!(told(MessageState::Answered, false, Some(&open), None), 1);
    }

    /// Told over before it was sent again, its answer still waits for the end
    /// of the turn that gives it.
    #[test]
    fn a_message_sent_again_is_told_over_after_its_own_turn() {
        let (id, under) = (Uuid::new_v4(), Uuid::new_v4());
        let mut standing = Standing::default();
        standing.all(&[sent(id, MessageState::Failed, true)]);
        let again = || {
            let mut again = sent(under, MessageState::Answered, true);
            again.id = id;
            again
        };
        let open = [under.to_string()];
        for _ in 0..3 {
            let told = standing.changed(vec![again()], true, Some(&open));
            assert!(told.is_empty(), "{told:?}");
        }
        standing.ended = Some(open.to_vec());
        assert_eq!(standing.changed(vec![again()], true, None).len(), 1);
    }

    #[test]
    fn a_message_that_never_had_a_turn_is_told_at_once() {
        let mut standing = Standing::default();
        let stopped = sent(Uuid::new_v4(), MessageState::Stopped, false);
        assert_eq!(standing.changed(vec![stopped], true, None).len(), 1);
    }

    #[test]
    fn a_phone_asks_after_a_few_messages_by_their_ids() {
        let named = |messages: &str| {
            let messages = messages.to_string();
            Asks { messages }.named().map(|ids| ids.len())
        };
        let ids = |n: usize| vec![Uuid::new_v4().to_string(); n].join(",");
        assert_eq!(named(""), Some(0));
        assert_eq!(named(&ids(2)), Some(2));
        assert_eq!(named(&ids(NAMED_MAX)), Some(NAMED_MAX));
        assert_eq!(named(&ids(NAMED_MAX + 1)), None);
        assert_eq!(named("m1"), None);
    }
}
