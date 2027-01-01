//! Where a person's message came from ([`MessageOrigin`]), settled where the
//! hub takes it in and kept with it from there.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use workforce_agent::origins::TurnOrigins;
use workforce_common::channels::desk::{DeskPlace, DeskReply, DeskSpeaker, DeskTurn};
use workforce_common::session::{MessageRole, Session};
use workforce_core::origin::{App, MessageOrigin, Mode, OriginFilter};

use crate::gateway::GatewayState;
use crate::hub_core::live_turns::HeardLog;

tokio::task_local! {
    /// Set around the turn a person's message starts: where it came from,
    /// until the turn takes it. A turn no person's message starts (a job, a
    /// notice) has none, whatever channel it runs on, and nor has one that
    /// runs inside this one.
    static CAME_FROM: Cell<Option<MessageOrigin>>;
}

/// Runs `turn`, which a person's message from `origin` starts.
pub(crate) async fn came_from<F: Future>(origin: Option<MessageOrigin>, turn: F) -> F::Output {
    CAME_FROM.scope(Cell::new(origin), turn).await
}

/// Where the message this turn starts on came from, for the turn itself
/// alone to take.
pub(crate) fn taken() -> Option<MessageOrigin> {
    CAME_FROM.try_with(Cell::take).ok().flatten()
}

/// Where what a turn keeps came from: the message it began on, from
/// `origin`, and the follow-ups it takes in, which `heard` logs. A boss's
/// turn begins on notices, so its are those of the person's words in them.
pub(crate) fn kept_from(
    origin: Option<MessageOrigin>,
    heard: Option<&HeardLog>,
) -> Arc<TurnOrigins> {
    let origins = match crate::boss::hands::boss_turn() {
        Some(turn) => turn.origins(),
        None => heard.map(HeardLog::origins).unwrap_or_default(),
    };
    origins.take_in(origin);
    origins
}

/// The app a connection's messages come from: what its device `device_id`
/// said it was as it paired; with no device, the `channel`. A device that
/// never said is unknown, whatever its channel or its message claims.
pub(crate) async fn app_of(
    state: &GatewayState,
    device_id: Option<&str>,
    channel: &str,
) -> eyre::Result<App> {
    let Some(device_id) = device_id else {
        return Ok(match channel {
            "web" => App::Web,
            "terminal" => App::Terminal,
            _ => App::Unknown,
        });
    };
    let held_as = state
        .identity_store
        .as_ref()
        .and_then(|store| crate::device_link::kind_said(store.as_ref(), device_id));
    let kind = match (held_as, state.device_pairing.as_ref()) {
        (Some(kind), _) => Some(kind.to_string()),
        (None, Some(pairing)) => pairing.stated_kind_async(device_id.to_string()).await?,
        (None, None) => None,
    };
    Ok(match kind.as_deref() {
        Some("desktop_device") => App::Desk,
        Some("ios_device") => App::Iphone,
        Some("voice_device") => App::VoiceDevice,
        _ => App::Unknown,
    })
}

/// Where a message on a connection of `app` came from: `sent` is the Desk
/// turn its app described, when it described one, and `voice_mode` the older
/// clients' word that it was spoken. None for another agent's hand-off.
pub(crate) fn of_turn(
    app: App,
    sent: Option<&DeskTurn>,
    voice_mode: Option<bool>,
) -> Option<MessageOrigin> {
    if sent.is_some_and(|turn| turn.speaker != DeskSpeaker::Person) {
        return None;
    }
    let mode = match sent {
        _ if voice_mode == Some(true) => Mode::Voice,
        Some(turn) => mode_of(app, turn),
        // Neither takes speech.
        None if matches!(app, App::Web | App::Terminal) => Mode::Text,
        None => Mode::Unknown,
    };
    Some(MessageOrigin::new(app, mode))
}

/// How the message of `turn`, described by its app, was put in. `voice`
/// says: an app names one on a message that was spoken, and on no other.
/// `spoken` alone says the answer is heard. Desk said that only of spoken
/// messages, before it named voices; the iPhone says it all through a spoken
/// conversation, so there it is the typed ones that name no voice. A call's
/// requests are said on it or typed in its chat, and Desk doesn't say which.
fn mode_of(app: App, turn: &DeskTurn) -> Mode {
    match &turn.voice {
        Some(voice) => match voice.reply {
            DeskReply::Spoken => Mode::Voice,
            DeskReply::Written => Mode::Dictated,
        },
        None if turn.place == DeskPlace::Call => Mode::Unknown,
        None if turn.spoken => match app {
            App::Desk => Mode::Voice,
            App::Iphone => Mode::Text,
            _ => Mode::Unknown,
        },
        None => Mode::Text,
    }
}

/// Where a message an iPhone sent over its own route came from: it says of
/// each whether it was `spoken` aloud.
pub(crate) fn of_phone(spoken: bool) -> MessageOrigin {
    MessageOrigin::new(
        App::Iphone,
        match spoken {
            true => Mode::Voice,
            false => Mode::Text,
        },
    )
}

/// Where a message sent in Slack with files of the MIME types `files` came
/// from: typed, but for one with a recording, fetched or not, which may be
/// all it says.
pub(crate) fn of_slack<'a>(mut files: impl Iterator<Item = &'a str>) -> MessageOrigin {
    match files.any(is_recording) {
        true => of_recording(),
        false => MessageOrigin::new(App::Slack, Mode::Text),
    }
}

/// Whether a file of `mime_type` may hold what someone said.
pub(crate) fn is_recording(mime_type: &str) -> bool {
    mime_type.starts_with("audio/") || mime_type.starts_with("video/")
}

/// Where a message sent in Slack with a recording came from.
pub(crate) const fn of_recording() -> MessageOrigin {
    MessageOrigin::new(App::Slack, Mode::Unknown)
}

/// Where the person's answer on a card came from, given on a phone
/// (`from_phone`) or not: nothing says how it was put in, nor, off a phone,
/// in which app.
pub(crate) const fn of_card(from_phone: bool) -> MessageOrigin {
    MessageOrigin::new(
        match from_phone {
            true => App::Iphone,
            false => App::Unknown,
        },
        Mode::Unknown,
    )
}

/// Where a message the person's own MCP client sent came from: nothing says
/// how it was put in there.
pub(crate) const fn of_mcp() -> MessageOrigin {
    MessageOrigin::new(App::Mcp, Mode::Unknown)
}

/// Where the message came from that the answer about to be kept last in
/// `session` answers: the one the client knows as `asked`, when it names
/// one there, else the last message given the model, past what the hub wrote
/// for an answer to go on. None when that is no person's, as a decided
/// approval isn't: which message asked for it isn't kept.
pub(crate) fn answered(session: &Session, asked: Option<uuid::Uuid>) -> Option<MessageOrigin> {
    let asked = asked.map(|id| id.to_string());
    let users = || {
        session
            .messages
            .iter()
            .rev()
            .filter(|m| m.role == MessageRole::User)
    };
    let named = asked
        .as_deref()
        .and_then(|id| users().find(|m| m.external_id.as_deref() == Some(id)));
    let last = || {
        users().find(|m| {
            m.is_replayed()
                && !m.content.starts_with(ORIENTATION)
                && !m
                    .content
                    .starts_with(crate::agent_turn::connect::CONNECTED_PROMPT)
                && !crate::turn_loop::carry_on::continues(&m.content)
        })
    };
    named.or_else(last).and_then(|m| m.origin)
}

/// Which messages an agent asks for: by app, by how they were put in, and
/// by when they were said. Each leaves fewer of those it may see.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Asked {
    pub origin: OriginFilter,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

impl Asked {
    /// Reads what a tool's call says, its days being those of `tz`; what is
    /// wrong with it when it asks for nothing there is, rather than finding
    /// everything. One left blank isn't asked for.
    pub(crate) fn of(
        app: Option<&str>,
        mode: Option<&str>,
        from: Option<&str>,
        to: Option<&str>,
        tz: Tz,
    ) -> Result<Self, String> {
        let [app, mode, from, to] =
            [app, mode, from, to].map(|said| said.map(str::trim).filter(|s| !s.is_empty()));
        let day = |day: &str| {
            NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .map_err(|_| format!("'{day}' is not a date: use YYYY-MM-DD"))
        };
        let app = app
            .map(|name| {
                App::named(name)
                    .filter(|app| *app != App::Unknown)
                    .ok_or_else(|| format!("No app '{name}'. Use: {}", apps().join(", ")))
            })
            .transpose()?;
        let mode = mode
            .map(|name| {
                Mode::named(name)
                    .filter(|mode| *mode != Mode::Unknown)
                    .ok_or_else(|| format!("No mode '{name}'. Use: {}", modes().join(", ")))
            })
            .transpose()?;
        let from = from.map(day).transpose()?.map(|from| starts(from, tz));
        // To the start of the next day, but for its first instant.
        let to = to
            .map(day)
            .transpose()?
            .map(|to| starts(to.succ_opt().unwrap_or(to), tz) - TimeDelta::microseconds(1));
        if from.zip(to).is_some_and(|(from, to)| from > to) {
            return Err("'from' is after 'to'".into());
        }
        Ok(Self {
            origin: OriginFilter { app, mode },
            from,
            to,
        })
    }

    /// Whether it asks for any message at all.
    pub(crate) fn is_any(&self) -> bool {
        self.origin.is_any() && self.from.is_none() && self.to.is_none()
    }
}

/// When `day` starts in `tz`: an hour in, where the clocks skip midnight.
fn starts(day: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let midnight = day.and_time(chrono::NaiveTime::MIN);
    [midnight, midnight + TimeDelta::hours(1)]
        .into_iter()
        .find_map(|at| tz.from_local_datetime(&at).earliest())
        .map_or_else(|| midnight.and_utc(), |at| at.to_utc())
}

/// The names of the apps and modes that can be asked for.
pub(crate) fn apps() -> Vec<&'static str> {
    let known = App::ALL.into_iter().filter(|app| *app != App::Unknown);
    known.map(App::as_str).collect()
}

pub(crate) fn modes() -> Vec<&'static str> {
    let known = Mode::ALL.into_iter().filter(|mode| *mode != Mode::Unknown);
    known.map(Mode::as_str).collect()
}

/// Where the person's messages came from that `session` ends on, with no
/// answer after them.
pub(crate) fn unanswered(session: &Session) -> Vec<MessageOrigin> {
    let after = session.messages.iter().rev();
    after
        .take_while(|m| m.role != MessageRole::Assistant)
        .filter(|m| m.role == MessageRole::User)
        .filter_map(|m| m.origin)
        .collect()
}

/// What compaction and the runner open the notes with that they leave in a
/// conversation.
const ORIENTATION: &str = "[System note:";

/// What the agent is told of where the message it answers came from; None
/// when nothing is known of it.
pub(crate) fn note(origin: MessageOrigin) -> Option<String> {
    known(origin).map(|known| format!("[This message came by: {known}]"))
}

/// What is known of `origin`, in words; None when nothing is.
pub(crate) fn known(origin: MessageOrigin) -> Option<String> {
    let known = [
        Some(origin.app.as_str()).filter(|_| origin.app != App::Unknown),
        Some(origin.mode.as_str()).filter(|_| origin.mode != Mode::Unknown),
    ];
    let known: Vec<_> = known.into_iter().flatten().collect();
    (!known.is_empty()).then(|| known.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::channels::desk::DeskVoice;

    fn turn(spoken: bool, reply: Option<DeskReply>) -> DeskTurn {
        DeskTurn {
            spoken,
            voice: reply.map(|reply| DeskVoice {
                reply,
                speech: None,
            }),
            ..DeskTurn::in_dm()
        }
    }

    fn of(app: App, turn: &DeskTurn) -> Mode {
        of_turn(app, Some(turn), None).unwrap().mode
    }

    /// What each app sends for a typed, a spoken and a dictated message, and
    /// for one typed in a spoken conversation.
    #[test]
    fn a_message_is_known_by_what_its_app_sends_for_it() {
        let typed = turn(false, None);
        let voice = turn(true, Some(DeskReply::Spoken));
        let dictated = turn(false, Some(DeskReply::Written));
        let heard_only = turn(true, None);
        for app in [App::Desk, App::Iphone] {
            assert_eq!(of(app, &typed), Mode::Text);
            assert_eq!(of(app, &voice), Mode::Voice);
            assert_eq!(of(app, &dictated), Mode::Dictated);
        }
        // An older Desk said only that the answer is heard, and only of a
        // spoken message; the iPhone says it of typed ones too.
        assert_eq!(of(App::Desk, &heard_only), Mode::Voice);
        assert_eq!(of(App::Iphone, &heard_only), Mode::Text);
        assert_eq!(of(App::Unknown, &heard_only), Mode::Unknown);
    }

    /// A call's request may be typed in its chat or said on it.
    #[test]
    fn a_calls_request_is_never_taken_for_typed() {
        let call = DeskTurn {
            place: DeskPlace::Call,
            ..turn(false, None)
        };
        assert_eq!(of(App::Desk, &call), Mode::Unknown);
    }

    #[test]
    fn a_turn_its_app_never_described_proves_only_what_voice_mode_says() {
        assert_eq!(
            of_turn(App::Iphone, None, Some(true)).unwrap().mode,
            Mode::Voice
        );
        for app in [App::Iphone, App::Desk, App::Unknown] {
            assert_eq!(of_turn(app, None, None).unwrap().mode, Mode::Unknown);
        }
        assert_eq!(of_turn(App::Terminal, None, None).unwrap().mode, Mode::Text);
    }

    #[test]
    fn another_agents_hand_off_came_from_no_person() {
        let handed = DeskTurn {
            speaker: DeskSpeaker::Agent {
                name: "Scout".into(),
            },
            ..turn(false, None)
        };
        assert_eq!(of_turn(App::Desk, Some(&handed), None), None);
    }

    #[test]
    fn a_recording_in_slack_is_not_taken_for_typed() {
        let of = |files: &[&'static str]| of_slack(files.iter().copied()).mode;
        assert_eq!(of(&[]), Mode::Text);
        assert_eq!(of(&["image/png"]), Mode::Text);
        assert_eq!(of(&["image/png", "audio/mp4"]), Mode::Unknown);
    }

    /// A card says neither how its answer was put in nor, off a phone, where.
    #[test]
    fn a_cards_answer_is_known_only_as_far_as_it_is_proven() {
        assert_eq!(of_card(true).to_string(), "iphone:unknown");
        assert_eq!(of_card(false).to_string(), "unknown:unknown");
    }

    /// The turn a message starts takes its origin once: a turn run inside
    /// it, as another agent's or a job's is, has none.
    #[tokio::test]
    async fn an_origin_is_its_own_turns_alone() {
        let origin = of_phone(true);
        let (first, nested) = came_from(Some(origin), async { (taken(), taken()) }).await;
        assert_eq!(first, Some(origin));
        assert_eq!(nested, None);
        assert_eq!(taken(), None);
    }

    /// An answer has its message's origin, past what the hub put between
    /// them; an answer to a job in the same conversation has none.
    #[test]
    fn an_answer_has_the_origin_of_what_it_answers() {
        let mut session = Session::new("desk", "person-1", "agent-a");
        let asked = uuid::Uuid::new_v4();
        session.add_user_message("aloud", Some(&asked.to_string()));
        session.came_from(Some(of_phone(true)));
        session.add_user_message("[System note: context was compacted.]", None);
        assert_eq!(answered(&session, None), Some(of_phone(true)));
        session.add_user_message("typed since", None);
        session.came_from(Some(of_phone(false)));
        assert_eq!(answered(&session, None), Some(of_phone(false)));
        assert_eq!(answered(&session, Some(asked)), Some(of_phone(true)));
        session.add_user_message("[Approval] Sam approved your request", None);
        assert_eq!(answered(&session, None), None);
        session.add_user_message("the nightly report is due", None);
        assert_eq!(answered(&session, None), None);
    }

    #[test]
    fn what_cannot_be_asked_for_is_refused() {
        let of = |app, mode, from, to| Asked::of(app, mode, from, to, Tz::UTC);
        assert!(of(None, None, None, None).unwrap().is_any());
        assert!(of(Some(""), Some(" "), Some(""), Some(""))
            .unwrap()
            .is_any());
        let day = of(None, Some("voice"), Some("2026-01-05"), Some("2026-01-05")).unwrap();
        assert!(!day.is_any());
        assert_eq!(day.from.unwrap().to_rfc3339(), "2026-01-05T00:00:00+00:00");
        assert!(day.to > day.from);
        for wrong in [
            of(Some("fax"), None, None, None),
            of(Some("unknown"), None, None, None),
            of(None, Some("spoken"), None, None),
            of(None, None, Some("yesterday"), None),
            of(None, None, Some("2026-01-06"), Some("2026-01-05")),
        ] {
            assert!(wrong.is_err(), "{wrong:?}");
        }
    }

    /// A day is the person's own, as long as it is where they are.
    #[test]
    fn a_day_asked_for_is_the_persons() {
        let bounds = |day: &str, tz| {
            let asked = Asked::of(None, None, Some(day), Some(day), tz).unwrap();
            let to = asked.to.unwrap() + TimeDelta::microseconds(1);
            (asked.from.unwrap().to_rfc3339(), to.to_rfc3339())
        };
        let utc = |from: &str, to: &str| (format!("{from}:00+00:00"), format!("{to}:00+00:00"));
        assert_eq!(
            bounds("2026-07-01", Tz::Asia__Tokyo),
            utc("2026-06-30T15:00", "2026-07-01T15:00")
        );
        // The day the clocks go forward has 23 hours.
        assert_eq!(
            bounds("2026-03-29", Tz::Europe__London),
            utc("2026-03-29T00:00", "2026-03-29T23:00")
        );
    }

    #[test]
    fn the_agent_is_told_only_what_is_known() {
        let told = |app, mode| note(MessageOrigin::new(app, mode));
        assert_eq!(
            told(App::Iphone, Mode::Voice).as_deref(),
            Some("[This message came by: iphone, voice]")
        );
        assert_eq!(
            told(App::Desk, Mode::Unknown).as_deref(),
            Some("[This message came by: desk]")
        );
        assert_eq!(told(App::Unknown, Mode::Unknown), None);
    }
}
