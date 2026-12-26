//! What the hub pushes to connected gateway clients.

use serde::Serialize;
use workforce_gateway_client::protocol::Attachment;

/// The frame a message of the DM the person didn't type goes out live as:
/// `{"type": "user_message", "content", "session_id", "id", "author"}`, its
/// `content` and `id` as the DM's history gives them.
pub const USER_MESSAGE: &str = "user_message";

/// A message broadcast to connected clients.
#[derive(Debug, Clone, Serialize)]
pub struct BroadcastMessage {
    pub session_id: String,
    pub msg_type: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_max: Option<u32>,
    /// What to say for this frame instead of `content`, voice directions
    /// included: set on a spoken turn's text frames where the two differ.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech: Option<String>,
    /// A spoken turn's text frame. A client that doesn't read `speech` says its
    /// `content`, so that's what it gets made for speech.
    #[serde(skip)]
    pub spoken_turn: bool,
    /// What a client that says `content` hears of a spoken turn's text frame:
    /// its speech as such a client always heard it, made for speech. Never sent
    /// as it is: it becomes that client's `content`.
    #[serde(skip)]
    pub heard: Option<String>,
    /// Whether the client should read this message aloud in audio/voice mode.
    /// Tool events and empty markers are `false`; response text is `true`.
    pub speakable: bool,
    /// Approval request id — set on `permission_prompt` messages so the
    /// client can echo it back in `permission_response`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Tool being approved — set on `permission_prompt` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Typed button payload for `permission_prompt` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_options: Option<workforce_core::policy::PermissionPromptOptions>,
    /// Which agent triggered the broadcast — set on `permission_prompt`
    /// messages so multi-agent sessions can label which agent is asking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Inline image attachments — set on `image` broadcasts so the WS
    /// forwarder carries them through to `ServerMessage.attachments`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,
    /// Deterministic code citations — set on `code_citations` broadcasts (one per
    /// turn, after the answer). The WS forwarder carries them through to
    /// `ServerMessage.code_citations` so the client renders the source chips.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_citations: Option<Vec<workforce_core::code_citation::CodeCitation>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_prompt: Option<workforce_core::subscription::ConnectPrompt>,
    /// What ran the answer, set on `route` broadcasts with empty `content`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// What a Desk overseer's answer mentions to act on in place, carried
    /// through to `ServerMessage.desk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desk: Option<serde_json::Value>,
    /// The message a `user_message` is, by the id the DM's history gives it,
    /// carried through to `ServerMessage.id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Who said a `user_message`, carried through to `ServerMessage.author`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<serde_json::Value>,
    /// The Desk client's id for the turn this frame belongs to, carried
    /// through to `ServerMessage.turn_ref` on Desk connections only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_ref: Option<String>,
    /// Voice-bridge channel this message is addressed to. When set, the WS
    /// forwarder delivers ONLY to connections that registered the channel via
    /// `voice_listen` (and admit `target_identity`) — never to session
    /// clients, and never serialized toward any client.
    #[serde(skip_serializing)]
    pub target_channel: Option<String>,
    /// Identity the targeted content belongs to (a reminder's owner). Gates
    /// delivery alongside `target_channel`; routing metadata only, so it is
    /// never serialized.
    #[serde(skip_serializing)]
    pub target_identity: Option<String>,
    /// On a `desk_delivered` signal, the delivery a person's Desk hub links
    /// are told of; routing metadata like the target fields.
    #[serde(skip_serializing)]
    pub delivered: Option<workforce_core::desk::DeskDelivered>,
    /// On a `turn_snapshot`, the live Desk turn as it stands.
    #[serde(skip_serializing)]
    pub snapshot: Option<workforce_core::desk::TurnSnapshot>,
    /// On a `turn_end`: the turn was a command the hub answered itself, kept
    /// nowhere ([`workforce_core::desk::TurnEnd::command`]).
    #[serde(skip_serializing)]
    pub command: bool,
    /// On a `turn_progress`, the live Desk turn's card.
    #[serde(skip_serializing)]
    pub progress: Option<workforce_core::desk::TurnProgress>,
    /// A long turn's check-in message: a Desk that shows the turn's card
    /// shows this there, and is not sent it.
    #[serde(skip_serializing)]
    pub check_in: bool,
    /// On a `turn_alive`, when the turn still running began.
    #[serde(skip_serializing)]
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    /// On a boss's own turn's `turn_alive`, the thread of the DM it answers
    /// the person in.
    #[serde(skip_serializing)]
    pub thread: Option<String>,
    /// On a boss's own turn's `turn_alive`, what it is doing once it has
    /// said nothing for a while.
    #[serde(skip_serializing)]
    pub doing: Option<workforce_core::desk::Doing>,
}

/// The frame that closes a Desk turn's frames.
pub const TURN_END: &str = "turn_end";

/// The frame a Desk that connects mid-turn is sent the turn's state in.
pub const TURN_SNAPSHOT: &str = "turn_snapshot";

/// The frame saying a turn begun at its `since` still runs.
pub const TURN_ALIVE: &str = "turn_alive";

/// The frame a live Desk turn's card comes in, whenever it changes.
pub const TURN_PROGRESS: &str = "turn_progress";

/// The frame telling a Desk whose socket fell behind that frames were
/// missed: its running turn, if any, follows as a `turn_snapshot`.
pub const RESYNC: &str = "resync";

/// The frame telling a person's Desk that a conversation of theirs gained a
/// message outside a live turn.
pub const DESK_DELIVERED: &str = "desk_delivered";

impl BroadcastMessage {
    /// Create a broadcast message that should be spoken in audio mode.
    pub fn new(
        session_id: impl Into<String>,
        msg_type: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            msg_type: msg_type.into(),
            content: content.into(),
            speech: None,
            spoken_turn: false,
            heard: None,
            context_tokens: None,
            context_max: None,
            speakable: true,
            request_id: None,
            tool_name: None,
            prompt_options: None,
            agent_id: None,
            attachments: None,
            code_citations: None,
            connect_prompt: None,
            route: None,
            desk: None,
            id: None,
            author: None,
            turn_ref: None,
            target_channel: None,
            target_identity: None,
            delivered: None,
            snapshot: None,
            command: false,
            progress: None,
            check_in: false,
            since: None,
            thread: None,
            doing: None,
        }
    }

    /// Build an `image` broadcast carrying inline image attachments for a
    /// session. The WS forwarder maps it to a `ServerMessage` with the same
    /// attachments; the in-process broadcast path delivers it to the client
    /// connected to `session_id`.
    pub fn image(
        session_id: impl Into<String>,
        agent_id: Option<String>,
        caption: Option<String>,
        attachments: Vec<Attachment>,
    ) -> Self {
        Self {
            agent_id,
            attachments: Some(attachments),
            // Images are visual, not spoken.
            ..Self::silent(session_id, "image", caption.unwrap_or_default())
        }
    }

    /// Create a broadcast message that should NOT be read aloud in audio mode.
    pub fn silent(
        session_id: impl Into<String>,
        msg_type: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            speakable: false,
            ..Self::new(session_id, msg_type, content)
        }
    }

    /// Build a typed `permission_prompt` broadcast — the WS forwarder maps
    /// this to a `ServerMessage::permission_prompt` for typed-button clients.
    /// `content` carries the human-readable detail for surfaces that don't
    /// render typed buttons (Slack fallback path is handled separately).
    pub fn permission_prompt(
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        request_id: impl Into<String>,
        tool_name: impl Into<String>,
        reason: impl Into<String>,
        options: workforce_core::policy::PermissionPromptOptions,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            msg_type: "permission_prompt".to_string(),
            content: reason.into(),
            speech: None,
            spoken_turn: false,
            heard: None,
            context_tokens: None,
            context_max: None,
            speakable: false,
            request_id: Some(request_id.into()),
            tool_name: Some(tool_name.into()),
            prompt_options: Some(options),
            agent_id: Some(agent_id.into()),
            attachments: None,
            code_citations: None,
            connect_prompt: None,
            route: None,
            desk: None,
            id: None,
            author: None,
            turn_ref: None,
            target_channel: None,
            target_identity: None,
            delivered: None,
            snapshot: None,
            command: false,
            progress: None,
            check_in: false,
            since: None,
            thread: None,
            doing: None,
        }
    }

    /// Build a device request for the connections of `owner` alone, whatever
    /// session each is in: the person's camera or location is asked of their
    /// own devices and shown to nobody else's.
    pub fn node_invoke(owner: &str, request: impl Into<String>) -> Self {
        Self {
            target_identity: Some(owner.to_string()),
            ..Self::silent("", "node_invoke", request)
        }
    }

    /// Build the frame of the message `id` of `session_id`'s DM, said by
    /// `author` elsewhere than on a connection to it.
    pub fn user_message(
        session_id: impl Into<String>,
        id: String,
        text: impl Into<String>,
        author: Option<serde_json::Value>,
    ) -> Self {
        Self {
            id: Some(id),
            author,
            ..Self::silent(session_id, USER_MESSAGE, text)
        }
    }

    /// This frame as one of the Desk turn `stamp` names: its client's turn
    /// id and the id its answer is saved under. Unchanged without one, and
    /// for a [`USER_MESSAGE`], which has its own id.
    pub fn stamped(self, stamp: Option<&workforce_core::desk::TurnStamp>) -> Self {
        match stamp.filter(|_| self.msg_type != USER_MESSAGE) {
            Some(stamp) => Self {
                turn_ref: stamp.turn_ref.clone(),
                id: Some(stamp.reply_id.clone()),
                ..self
            },
            None => self,
        }
    }

    /// Build the snapshot of a live Desk turn for `session_id`'s watchers.
    pub fn turn_snapshot(
        session_id: impl Into<String>,
        snapshot: workforce_core::desk::TurnSnapshot,
    ) -> Self {
        let stamp = snapshot.stamp.clone();
        Self {
            snapshot: Some(snapshot),
            ..Self::silent(session_id, TURN_SNAPSHOT, String::new())
        }
        .stamped(Some(&stamp))
    }

    /// Build the frame saying `session_id`'s turn begun at `since` still
    /// runs, answering in `thread` of the DM when it names one.
    pub fn turn_alive(
        session_id: impl Into<String>,
        since: chrono::DateTime<chrono::Utc>,
        thread: Option<String>,
        doing: Option<workforce_core::desk::Doing>,
    ) -> Self {
        Self {
            since: Some(since),
            thread,
            doing,
            ..Self::silent(session_id, TURN_ALIVE, String::new())
        }
    }

    /// Build the frame carrying a live Desk turn's card to `session_id`'s
    /// watchers.
    pub fn turn_progress(
        session_id: impl Into<String>,
        progress: workforce_core::desk::TurnProgress,
    ) -> Self {
        Self {
            progress: Some(progress),
            ..Self::silent(session_id, TURN_PROGRESS, String::new())
        }
    }

    /// Build a long turn's check-in message for `session_id`.
    pub fn check_in(session_id: impl Into<String>, note: impl Into<String>) -> Self {
        Self {
            check_in: true,
            ..Self::new(session_id, "message", note)
        }
    }

    /// Build the frame closing a Desk turn in `session_id`; its `id` is the
    /// saved answer's, when one was saved.
    pub fn turn_end(session_id: impl Into<String>, end: workforce_core::desk::TurnEnd) -> Self {
        Self {
            turn_ref: end.turn_ref,
            id: end.reply_id,
            command: end.command,
            ..Self::silent(session_id, TURN_END, String::new())
        }
    }

    /// Build the signal that `delivered` landed in a conversation of
    /// `owner`'s, for their Desk hub links alone.
    pub fn desk_delivered(owner: &str, delivered: workforce_core::desk::DeskDelivered) -> Self {
        Self {
            target_identity: Some(owner.to_string()),
            delivered: Some(delivered),
            ..Self::silent("", DESK_DELIVERED, String::new())
        }
    }

    /// Build the signal that `signal` changed for `owner`, for their Desk
    /// hub links alone; with no owner, for the links of whoever holds this
    /// hub (its Desk sessions, its shared logins).
    pub fn desk_signal(signal: workforce_core::desk::DeskSignal, owner: Option<&str>) -> Self {
        Self {
            target_identity: owner.map(str::to_string),
            ..Self::silent("", signal.frame(), String::new())
        }
    }

    /// Build the signal that `signal` changed in `owner`'s conversation with
    /// `agent` on `channel` (how far they have read it, or a turn it began),
    /// for their Desk hub links alone.
    pub fn desk_changed_in(
        signal: workforce_core::desk::DeskSignal,
        owner: &str,
        agent: &str,
        channel: &str,
    ) -> Self {
        Self {
            target_identity: Some(owner.to_string()),
            agent_id: Some(agent.to_string()),
            ..Self::silent("", signal.frame(), channel)
        }
    }

    /// Whether only a Desk hub link may hear it, never a chat connection.
    pub fn for_links_only(&self) -> bool {
        self.msg_type == DESK_DELIVERED
            || workforce_core::desk::DeskSignal::of_frame(&self.msg_type).is_some()
    }

    /// Build a spoken announcement targeted at the voice-bridge connection(s)
    /// registered for `channel` and belonging to `target_identity` — the
    /// delivery half of a voice reminder. Session-less by design: routing runs
    /// on the target fields instead.
    pub fn voice_announce(channel: &str, target_identity: &str, text: impl Into<String>) -> Self {
        Self {
            target_channel: Some(channel.to_string()),
            target_identity: Some(target_identity.to_string()),
            ..Self::new("", "reminder", text)
        }
    }

    /// Build a `code_citations` broadcast carrying the turn's deterministic code
    /// citations. Emitted once per turn AFTER the answer; the WS forwarder maps
    /// it to a `ServerMessage` the client attaches to the completed answer.
    pub fn code_citations(
        session_id: impl Into<String>,
        citations: Vec<workforce_core::code_citation::CodeCitation>,
    ) -> Self {
        Self {
            code_citations: Some(citations),
            ..Self::silent(session_id, "code_citations", String::new())
        }
    }

    /// Build a `route` broadcast: the line saying what ran the answer, in
    /// its own field.
    pub fn route(session_id: impl Into<String>, line: String) -> Self {
        Self {
            route: Some(line),
            ..Self::silent(session_id, "route", String::new())
        }
    }

    /// Build a `connect_prompt` broadcast asking the person a turn was for to
    /// connect the login it needed. Its text is the turn's answer, sent apart.
    pub fn connect_prompt(
        session_id: impl Into<String>,
        prompt: workforce_core::subscription::ConnectPrompt,
    ) -> Self {
        Self {
            connect_prompt: Some(prompt),
            ..Self::silent(session_id, "connect_prompt", String::new())
        }
    }
}
