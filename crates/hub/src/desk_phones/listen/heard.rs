//! What a phone is told of its person's DM as it happens: the frames a Desk
//! connection to it gets, with only what the conversation shows a phone. A
//! tool is its name alone, a question its tool, a failure that it failed;
//! what the turn costs, runs on, reads or plans isn't told.

use serde::Serialize;
use workforce_common::channels::desk::TurnPhase;
use workforce_common::stream_settled::{More, Settled};
use workforce_core::subscription::{ConnectPrompt, SubscriptionKind};

use super::super::messages::Message;
use crate::broadcast::{BroadcastMessage, TURN_ALIVE, TURN_END, TURN_SNAPSHOT, USER_MESSAGE};
use crate::hub_core::live_turns::TURN_STILL_RUNNING;

/// What a turn that failed is told as.
const FAILED: &str = "The agent couldn't finish its answer.";
const SHUTTING_DOWN: &str = "The hub is shutting down. Try again in a moment.";
/// The `kind` of a boss's own working note.
pub(super) const NOTE: &str = "note";

/// `text` as the conversation keeps it and shows it.
fn hidden(text: &str) -> String {
    crate::desk_surface::shown(&workforce_common::financial::scrubbed(text))
}

/// One frame, its fields named as a Desk connection's are.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(super) struct Frame {
    #[serde(rename = "type")]
    pub(super) msg_type: String,
    pub(super) content: String,
    pub(super) session_id: String,
    /// Whether it is the agent's words to the person, to be said aloud.
    pub(super) speakable: bool,
    /// The message it is of, as the conversation has it: the answer the
    /// turn is writing, or one of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    /// The turn it is of: for one the person's phone began, the id of the
    /// message it said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) turn_ref: Option<String>,
    /// The messages of the person's that what it is of answers, by the ids
    /// they were said under.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) answers: Vec<String>,
    /// Whether it is the answer to them, and not beside it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) answer: bool,
    /// Why a message came outside the answer (`quick_reply`, `reminder`, …),
    /// or [`NOTE`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) author: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status: Option<TurnPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) since: Option<String>,
    /// On a snapshot, the answer so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) text: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) command: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) connect_prompt: Option<Connect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) features: Vec<&'static str>,
    /// Where the phone's own messages stand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) messages: Option<Vec<Message>>,
    /// The one of them that stands otherwise now.
    #[serde(flatten)]
    pub(super) message: Option<Message>,
}

/// A sign-in the turn needs, which the person does on their computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Connect {
    kind: SubscriptionKind,
    agent_id: String,
    reason: String,
    resumes: bool,
}

impl From<ConnectPrompt> for Connect {
    fn from(asked: ConnectPrompt) -> Self {
        Self {
            kind: asked.kind,
            agent_id: asked.agent_id,
            reason: hidden(&asked.reason),
            resumes: asked.resumes,
        }
    }
}

impl Frame {
    pub(super) fn of(msg_type: &str, session_id: &str) -> Self {
        Self {
            msg_type: msg_type.into(),
            session_id: session_id.into(),
            ..Self::default()
        }
    }

    /// Where one of the phone's messages stands now.
    pub(super) fn stands(session_id: &str, message: Message) -> Self {
        Self {
            message: Some(message),
            ..Self::of("message_state", session_id)
        }
    }

    /// Whether it says which messages it answers.
    pub(super) fn answers_messages(&self) -> bool {
        matches!(self.msg_type.as_str(), "message" | "image")
            || [TURN_SNAPSHOT, TURN_ALIVE, TURN_END].contains(&self.msg_type.as_str())
    }
}

/// What a broadcast comes to for the phone.
#[derive(Debug, PartialEq)]
pub(super) enum Heard {
    Frame(Box<Frame>),
    /// The message kept under this id, told as the conversation has it.
    Kept(String),
    /// The answer reads differently than it was told: the turn is asked to
    /// say it again.
    Anew,
}

/// The id a message was said under, of the mark the DM keeps it by.
pub(super) fn said_under(mark: &str) -> String {
    mark.rsplit(':').next().unwrap_or(mark).to_string()
}

/// The turn that streams in the DM, as its latest snapshot had it.
#[derive(Debug, Default)]
struct Turn {
    reply_id: Option<String>,
    /// The messages it answers.
    answers: Vec<String>,
}

/// One DM as it is heard.
#[derive(Debug, Default)]
pub(super) struct Hearing {
    /// Its agent runs as one conversation: what its turns write is a note
    /// to itself, and what it tells the person is kept as a message.
    boss: bool,
    /// A turn's frames came, and not its end.
    open: bool,
    turn: Turn,
    /// What is being written; none before its start, or the turn as it
    /// stands, was heard: the rest of a word whose start wasn't can't be
    /// told from a secret's.
    answer: Option<Settled>,
    /// The end last told.
    ended: Option<(Option<String>, Option<String>)>,
}

impl Hearing {
    pub(super) fn of(boss: bool) -> Self {
        Self {
            boss,
            ..Self::default()
        }
    }

    pub(super) fn open(&self) -> bool {
        self.open
    }

    /// What was missed can't be told: nothing more of the answer is until
    /// it is said again.
    pub(super) fn missed(&mut self) {
        self.answer = None;
    }

    /// What `msg`, of the DM's session, comes to.
    pub(super) fn hears(&mut self, msg: BroadcastMessage) -> Vec<Heard> {
        self.open |= matches!(
            msg.msg_type.as_str(),
            "stream_start" | "stream_delta" | "tool_start" | "compact_start" | TURN_SNAPSHOT
        );
        let frame = match msg.msg_type.as_str() {
            "typing" | "compact_start" | "compact_end" => Some(self.frame(&msg)),
            "stream_start" => {
                let held = self.held_back(&msg);
                self.answer = Some(Settled::new(hidden));
                return held.into_iter().chain([told(self.frame(&msg))]).collect();
            }
            "stream_delta" => {
                let more = self.answer.as_mut().map(|a| a.goes_on(&msg.content));
                return more
                    .and_then(|more| self.more(more, &msg))
                    .into_iter()
                    .collect();
            }
            "stream_end" => {
                let held = self.held_back(&msg);
                return held.into_iter().chain([told(self.frame(&msg))]).collect();
            }
            "stream_discard" => {
                self.answer = None;
                Some(Frame {
                    content: msg.content.clone(),
                    ..self.frame(&msg)
                })
            }
            "tool_start" | "tool_end" => Some(Frame {
                content: tool(&msg.content).to_string(),
                ..self.frame(&msg)
            }),
            TURN_SNAPSHOT => self.stands(msg),
            TURN_ALIVE => msg.thread.is_none().then(|| Frame {
                since: msg.since.map(|since| since.to_rfc3339()),
                ..self.frame(&msg)
            }),
            TURN_END => return self.ends(&msg),
            USER_MESSAGE => Some(Frame {
                content: hidden(&msg.content),
                id: msg.id.clone(),
                author: msg.author.clone(),
                ..Frame::of(USER_MESSAGE, &msg.session_id)
            }),
            "message" | "image" => return self.message(&msg).into_iter().collect(),
            "permission_prompt" => Some(Frame {
                request_id: msg.request_id.clone(),
                tool_name: msg.tool_name.as_deref().map(|name| tool(name).to_string()),
                ..self.frame(&msg)
            }),
            "connect_prompt" => msg.connect_prompt.clone().map(|asked| Frame {
                connect_prompt: Some(asked.into()),
                ..self.frame(&msg)
            }),
            "error" => Some(Frame {
                content: failure(&msg.content).into(),
                ..self.frame(&msg)
            }),
            _ => None,
        };
        frame.map(told).into_iter().collect()
    }

    /// `msg` as a frame of the turn, with nothing of what it says.
    fn frame(&self, msg: &BroadcastMessage) -> Frame {
        Frame {
            id: msg.id.clone(),
            turn_ref: msg.turn_ref.clone(),
            ..Frame::of(&msg.msg_type, &msg.session_id)
        }
    }

    fn more(&mut self, more: More, msg: &BroadcastMessage) -> Option<Heard> {
        match more {
            More::Text(text) if text.is_empty() => None,
            More::Text(text) => Some(told(Frame {
                msg_type: "stream_delta".into(),
                content: text,
                speakable: !self.boss,
                answer: !self.boss,
                ..self.frame(msg)
            })),
            // No boss's turn can be asked how it stands: its note reads on.
            More::Changed(_) if self.boss => None,
            More::Changed(_) => {
                self.answer = None;
                Some(Heard::Anew)
            }
        }
    }

    /// The end of what was being written, held back until now, as one more
    /// piece of it ahead of `msg`.
    fn held_back(&mut self, msg: &BroadcastMessage) -> Option<Heard> {
        let rest = self.answer.take()?.ends();
        self.more(rest, msg)
    }

    fn stands(&mut self, msg: BroadcastMessage) -> Option<Frame> {
        let frame = self.frame(&msg);
        let snapshot = msg.snapshot?;
        // More of it may come, whatever the turn is doing now.
        let (answer, text) = Settled::so_far(hidden, &snapshot.text);
        self.answer = Some(answer);
        let joined = snapshot.joined.iter().map(|mark| said_under(mark));
        self.turn = Turn {
            answers: snapshot.stamp.turn_ref.into_iter().chain(joined).collect(),
            reply_id: Some(snapshot.stamp.reply_id),
        };
        Some(Frame {
            answers: self.turn.answers.clone(),
            status: Some(snapshot.status),
            since: Some(snapshot.since.to_rfc3339()),
            text: Some(text),
            ..frame
        })
    }

    fn ends(&mut self, msg: &BroadcastMessage) -> Vec<Heard> {
        let end = (msg.turn_ref.clone(), msg.id.clone());
        let named = end != (None, None);
        if named && !self.open && self.ended.as_ref() == Some(&end) {
            return Vec::new();
        }
        let stamped = BroadcastMessage {
            id: self.turn.reply_id.clone(),
            ..msg.clone()
        };
        let held = self.held_back(&stamped);
        self.open = false;
        self.ended = Some(end);
        let turn = std::mem::take(&mut self.turn);
        let end = Frame {
            answers: turn.answers,
            command: msg.command,
            ..self.frame(msg)
        };
        held.into_iter().chain([told(end)]).collect()
    }

    /// What a whole message comes to: the turn's own words, unless it is
    /// only its long wait it tells of, or a message kept already.
    fn message(&self, msg: &BroadcastMessage) -> Option<Heard> {
        if msg.check_in {
            return None;
        }
        let kept = msg
            .id
            .clone()
            .filter(|_| msg.turn_ref.is_none())
            .filter(|id| self.turn.reply_id.as_ref() != Some(id));
        Some(kept.map_or_else(
            || {
                told(Frame {
                    content: hidden(&msg.content),
                    speakable: msg.msg_type == "message" && !self.boss,
                    answer: !self.boss,
                    kind: self.boss.then(|| NOTE.into()),
                    answers: self.turn.answers.clone(),
                    ..self.frame(msg)
                })
            },
            Heard::Kept,
        ))
    }

    /// The messages the turn that streams answers.
    pub(super) fn answers(&self) -> &[String] {
        &self.turn.answers
    }
}

fn told(frame: Frame) -> Heard {
    Heard::Frame(Box::new(frame))
}

/// The tool a line about one names, without what it was asked or did.
fn tool(line: &str) -> &str {
    let named = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let end = line.find(|c| !named(c)).unwrap_or(line.len());
    &line[..end]
}

fn failure(why: &str) -> &'static str {
    if why.contains(TURN_STILL_RUNNING) {
        TURN_STILL_RUNNING
    } else if why.contains("shutting down") {
        SHUTTING_DOWN
    } else {
        FAILED
    }
}

#[cfg(test)]
mod tests {
    use workforce_agent::runner::ProgressEvent;
    use workforce_core::desk::{TurnEnd, TurnSnapshot, TurnStamp};

    use super::*;
    use crate::chat_worker::Published;
    use crate::gateway::chat_progress_to_broadcast;

    const TOKEN: &str = concat!("ghp_", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");

    fn frames(hearing: &mut Hearing, msg: BroadcastMessage) -> Vec<Frame> {
        let one = |heard| match heard {
            Heard::Frame(frame) => *frame,
            other => panic!("{other:?}"),
        };
        hearing.hears(msg).into_iter().map(one).collect()
    }

    fn msg(msg_type: &str, content: &str) -> BroadcastMessage {
        BroadcastMessage::new("s", msg_type, content)
    }

    fn snapshot(text: &str, joined: &[&str]) -> BroadcastMessage {
        let snapshot = TurnSnapshot {
            stamp: TurnStamp {
                turn_ref: Some("m1".into()),
                reply_id: "r1".into(),
            },
            since: chrono::Utc::now(),
            status: TurnPhase::Writing,
            text: text.into(),
            joined: joined.iter().map(ToString::to_string).collect(),
            progress: None,
        };
        BroadcastMessage::turn_snapshot("s", snapshot)
    }

    #[test]
    fn a_tool_is_told_by_its_name_alone() {
        let mut hearing = Hearing::default();
        for (said, name) in [
            ("exec.run: cat ~/.ssh/id_rsa", "exec.run"),
            ("web_fetch (https://a.test/?key=1)", "web_fetch"),
            ("shell", "shell"),
        ] {
            let told = frames(&mut hearing, msg("tool_start", said));
            assert_eq!(told[0].content, name);
        }
    }

    #[test]
    fn what_a_phone_isnt_shown_is_left_out() {
        let mut hearing = Hearing::default();
        for left_out in [
            "progress",
            "turn_progress",
            "route",
            "code_citations",
            "context_update",
            "rate_limited",
            "slow_model",
            "anything_new",
        ] {
            assert_eq!(hearing.hears(msg(left_out, "/etc/hosts")), []);
        }
        let failed = frames(&mut hearing, msg("error", "401 from /srv/app: sk-1"));
        assert_eq!(failed[0].content, FAILED);
        let asks = BroadcastMessage {
            request_id: Some("a1".into()),
            tool_name: Some("exec.run".into()),
            ..msg("permission_prompt", "rm -rf /srv/app")
        };
        let asks = frames(&mut hearing, asks).remove(0);
        assert_eq!(asks.request_id.as_deref(), Some("a1"));
        assert_eq!(asks.tool_name.as_deref(), Some("exec.run"));
        assert_eq!(asks.content, "");
    }

    #[test]
    fn a_sign_in_is_told_without_the_flow_that_makes_it() {
        let prompt: ConnectPrompt = serde_json::from_value(serde_json::json!({
            "kind": "chatgpt", "agent_id": "scout", "private": false, "resumes": true,
            "flow_id": "5f0d4d5e-0c58-4a55-a7a5-3f0f3b1f3c11",
            "reason": "Scout runs on your account.",
        }))
        .unwrap();
        let asks = BroadcastMessage {
            connect_prompt: Some(prompt),
            ..msg("connect_prompt", "")
        };
        let told = frames(&mut Hearing::default(), asks).remove(0);
        let told = serde_json::to_string(&told).unwrap();
        assert!(told.contains("Scout runs on your account."), "{told}");
        assert!(!told.contains("flow"), "{told}");
    }

    #[test]
    fn nothing_of_an_answer_is_told_before_where_it_stands() {
        let mut hearing = Hearing::default();
        assert_eq!(hearing.hears(msg("stream_delta", "ABCDEFGH rest ")), []);
        let stands = frames(&mut hearing, snapshot("The rest ", &["phone:p:m2"]));
        assert_eq!(stands[0].text.as_deref(), Some("The rest "));
        assert_eq!(stands[0].answers, ["m1", "m2"]);
        let more = frames(&mut hearing, msg("stream_delta", "is here "));
        assert_eq!(more[0].content, "is here ");
        hearing.missed();
        assert_eq!(hearing.hears(msg("stream_delta", "lost ")), []);
        assert!(hearing.open());
    }

    #[test]
    fn how_a_turn_stands_is_told_less_its_last_word_which_what_follows_completes() {
        let (half, rest) = TOKEN.split_at(20);
        for status in [TurnPhase::Writing, TurnPhase::Working, TurnPhase::Thinking] {
            let mut hearing = Hearing::default();
            let mut stands = snapshot(&format!("Use {half}"), &[]);
            stands.snapshot.as_mut().unwrap().status = status;
            let stands = frames(&mut hearing, stands);
            assert_eq!(stands[0].text.as_deref(), Some("Use "), "{status:?}");
            let more = frames(&mut hearing, msg("stream_delta", &format!("{rest} now ")));
            assert_eq!(more[0].content, "[REDACTED GITHUB_PAT] now ");
        }
        let mut hearing = Hearing::default();
        frames(&mut hearing, snapshot("All done", &[]));
        let told = frames(&mut hearing, msg("stream_start", ""));
        assert_eq!(told[0].content, "done");
    }

    /// Through the hub's bus, as from another copy of the hub: published
    /// word by word, then told so.
    #[test]
    fn a_secret_cut_anywhere_is_told_as_kept_from_a_turn_on_another_copy() {
        for secret in [TOKEN, "GB29 NWBK 6016 1331 9268 19", "4111 1111 1111 1111"] {
            let text = format!("Use {secret} for it, and tell Ada.");
            let ways =
                (1..text.len()).flat_map(|first| [1, 3, 8, 21, text.len()].map(|n| (first, n)));
            for (first, size) in ways {
                let mut published = Published::for_desk(true);
                let mut hearing = Hearing::default();
                let (head, tail) = text.split_at(first);
                let pieces = tail
                    .as_bytes()
                    .chunks(size)
                    .map(|p| std::str::from_utf8(p).unwrap());
                let told: String = std::iter::once(ProgressEvent::StreamStart)
                    .chain(
                        std::iter::once(head)
                            .chain(pieces)
                            .map(|text| ProgressEvent::StreamDelta { text: text.into() }),
                    )
                    .chain([ProgressEvent::StreamEnd])
                    .flat_map(|event| published.of(event))
                    .filter_map(|progress| chat_progress_to_broadcast(progress, "s"))
                    .flat_map(|msg| frames(&mut hearing, msg))
                    .map(|frame| frame.content)
                    .collect();
                assert_eq!(told, hidden(&text), "{first}, then {size}s");
            }
        }
    }

    #[test]
    fn a_turn_ends_once_with_what_was_held_back_and_what_it_answers() {
        let end = || {
            let end = TurnEnd {
                turn_ref: Some("m1".into()),
                reply_id: Some("r1".into()),
                command: false,
            };
            BroadcastMessage::turn_end("s", end)
        };
        let mut hearing = Hearing::default();
        frames(&mut hearing, snapshot("All ", &[]));
        assert_eq!(frames(&mut hearing, msg("stream_delta", "done")), []);
        let told = frames(&mut hearing, end());
        assert_eq!(told[0].content, "done");
        assert_eq!(told[1].msg_type, TURN_END);
        assert_eq!(told[1].answers, ["m1"]);
        assert!(!hearing.open());
        assert_eq!(hearing.hears(end()), []);
    }

    #[test]
    fn a_message_kept_beside_the_answer_is_read_where_it_is_kept() {
        let kept = |id: &str| BroadcastMessage {
            id: Some(id.into()),
            ..msg("message", "On it.")
        };
        let mut hearing = Hearing::default();
        frames(&mut hearing, snapshot("", &[]));
        assert_eq!(hearing.hears(kept("q1")), [Heard::Kept("q1".into())]);
        let own = frames(&mut hearing, kept("r1"));
        assert_eq!(own[0].answers, ["m1"]);
        assert!(own[0].speakable);
        let check_in = BroadcastMessage {
            check_in: true,
            ..msg("message", "Still at it.")
        };
        assert_eq!(hearing.hears(check_in), []);
    }

    #[test]
    fn what_a_boss_writes_is_a_note() {
        let mut hearing = Hearing::of(true);
        frames(&mut hearing, msg("stream_start", ""));
        let wrote = frames(&mut hearing, msg("stream_delta", "Looking. "));
        assert!(!wrote[0].speakable);
        let whole = frames(&mut hearing, msg("message", "Looked."));
        assert_eq!(whole[0].kind.as_deref(), Some(NOTE));
    }
}
