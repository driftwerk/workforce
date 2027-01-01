//! Where a person's message came from: the app it was sent from, and whether
//! it was spoken or typed.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The app a message was sent from. One this build doesn't know (a newer
/// hub's) reads as unknown, so a transcript always loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum App {
    /// Desk on a computer.
    Desk,
    /// Desk on an iPhone.
    Iphone,
    Slack,
    Web,
    Terminal,
    /// A voice box.
    VoiceDevice,
    /// The person's own MCP client.
    Mcp,
    #[serde(other)]
    Unknown,
}

/// How a message was put in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Spoken, and its answer heard.
    Voice,
    /// Spoken, and its answer read.
    Dictated,
    /// Typed.
    Text,
    #[serde(other)]
    Unknown,
}

impl App {
    pub const ALL: [Self; 8] = [
        Self::Desk,
        Self::Iphone,
        Self::Slack,
        Self::Web,
        Self::Terminal,
        Self::VoiceDevice,
        Self::Mcp,
        Self::Unknown,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desk => "desk",
            Self::Iphone => "iphone",
            Self::Slack => "slack",
            Self::Web => "web",
            Self::Terminal => "terminal",
            Self::VoiceDevice => "voice_device",
            Self::Mcp => "mcp",
            Self::Unknown => "unknown",
        }
    }

    /// The app called `name`, when there is one.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|app| app.as_str() == name)
    }
}

impl Mode {
    pub const ALL: [Self; 4] = [Self::Voice, Self::Dictated, Self::Text, Self::Unknown];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Dictated => "dictated",
            Self::Text => "text",
            Self::Unknown => "unknown",
        }
    }

    /// The mode called `name`, when there is one.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == name)
    }
}

/// Where a person's message came from. Only the hub sets it, from how the
/// device paired, the route or the channel: an app's word for which app it
/// is never counts. What isn't proven is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MessageOrigin {
    pub app: App,
    pub mode: Mode,
}

impl MessageOrigin {
    pub const fn new(app: App, mode: Mode) -> Self {
        Self { app, mode }
    }
}

/// What the id a message's client gave it starts with when a phone sent it
/// through the computer's Desk, before the phone's own id and a colon.
const RELAYED_BY_PHONE: &str = "desk-relay:phone:";

impl MessageOrigin {
    /// Where a person's message kept with no origin came from, as far as the
    /// id its client gave it proves: one a phone relayed, or Slack's own
    /// (`1700000000.000100`). Neither says how it was put in.
    pub fn of_record(external_id: &str) -> Option<Self> {
        let app = if let Some(rest) = external_id.strip_prefix(RELAYED_BY_PHONE) {
            let phone = rest.split_once(':')?.0;
            (phone.len() == 36
                && phone
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-')))
            .then_some(App::Iphone)?
        } else {
            let (secs, micros) = external_id.split_once('.')?;
            let digits = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
            (digits(secs, 10) && digits(micros, 6)).then_some(App::Slack)?
        };
        Some(Self::new(app, Mode::Unknown))
    }
}

/// Which messages are asked for, by the app they came from, how they were
/// put in, or both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OriginFilter {
    pub app: Option<App>,
    pub mode: Option<Mode>,
}

impl OriginFilter {
    /// Whether it asks for any message, wherever it came from.
    pub fn is_any(self) -> bool {
        self == Self::default()
    }

    /// The origins asked for; none for any.
    pub fn asked(self) -> Vec<MessageOrigin> {
        self.every(|origin| self.admits(origin))
    }

    /// The origins that may be asked for, as what would say isn't known.
    pub fn may_be(self) -> Vec<MessageOrigin> {
        self.every(|origin| {
            !self.admits(origin)
                && self
                    .app
                    .is_none_or(|app| [app, App::Unknown].contains(&origin.app))
                && self
                    .mode
                    .is_none_or(|mode| [mode, Mode::Unknown].contains(&origin.mode))
        })
    }

    fn admits(self, origin: MessageOrigin) -> bool {
        self.app.is_none_or(|app| app == origin.app)
            && self.mode.is_none_or(|mode| mode == origin.mode)
    }

    fn every(self, of: impl Fn(MessageOrigin) -> bool) -> Vec<MessageOrigin> {
        if self.is_any() {
            return Vec::new();
        }
        App::ALL
            .into_iter()
            .flat_map(|app| Mode::ALL.map(|mode| MessageOrigin::new(app, mode)))
            .filter(|origin| of(*origin))
            .collect()
    }
}

/// `app:mode`, as a store keeps it.
impl fmt::Display for MessageOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.app.as_str(), self.mode.as_str())
    }
}

/// Not an `app:mode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAnOrigin;

impl fmt::Display for NotAnOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an app:mode")
    }
}

impl std::error::Error for NotAnOrigin {}

/// Reads what [`fmt::Display`] writes; a part this build doesn't know is
/// unknown.
impl FromStr for MessageOrigin {
    type Err = NotAnOrigin;

    fn from_str(kept: &str) -> Result<Self, NotAnOrigin> {
        let (app, mode) = kept.split_once(':').ok_or(NotAnOrigin)?;
        Ok(Self {
            app: App::named(app).unwrap_or(App::Unknown),
            mode: Mode::named(mode).unwrap_or(Mode::Unknown),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_message_came_from_only_where_its_id_proves() {
        let of = MessageOrigin::of_record;
        let phone = "desk-relay:phone:0b7c1c52-6f0a-4c39-9d0e-1f2a3b4c5d6e";
        assert_eq!(
            of(&format!("{phone}:m-1")),
            Some(MessageOrigin::new(App::Iphone, Mode::Unknown))
        );
        assert_eq!(
            of("1700000000.000100"),
            Some(MessageOrigin::new(App::Slack, Mode::Unknown))
        );
        for unproven in [
            phone,
            "desk-relay:phone:someone:m-1",
            "1700000000.0001",
            "0b7c1c52-6f0a-4c39-9d0e-1f2a3b4c5d6e",
            "",
        ] {
            assert_eq!(of(unproven), None, "{unproven}");
        }
    }

    #[test]
    fn what_is_asked_for_and_what_may_be_never_overlap() {
        let voice = OriginFilter {
            mode: Some(Mode::Voice),
            ..OriginFilter::default()
        };
        assert_eq!(voice.asked().len(), App::ALL.len());
        assert!(voice.asked().iter().all(|o| o.mode == Mode::Voice));
        assert!(voice.may_be().iter().all(|o| o.mode == Mode::Unknown));
        let spoken_on_iphone = OriginFilter {
            app: Some(App::Iphone),
            ..voice
        };
        assert_eq!(
            spoken_on_iphone.asked(),
            [MessageOrigin::new(App::Iphone, Mode::Voice)]
        );
        assert_eq!(
            spoken_on_iphone.may_be(),
            [
                MessageOrigin::new(App::Iphone, Mode::Unknown),
                MessageOrigin::new(App::Unknown, Mode::Voice),
                MessageOrigin::new(App::Unknown, Mode::Unknown),
            ]
        );
        assert!(OriginFilter::default().asked().is_empty());
        assert!(OriginFilter::default().may_be().is_empty());
    }

    #[test]
    fn an_origin_reads_back_as_it_was_kept() {
        for app in App::ALL {
            for mode in Mode::ALL {
                let origin = MessageOrigin::new(app, mode);
                assert_eq!(origin.to_string().parse(), Ok(origin));
                let json = serde_json::to_value(origin).unwrap();
                assert_eq!(json["app"], app.as_str());
                assert_eq!(json["mode"], mode.as_str());
                assert_eq!(
                    serde_json::from_value::<MessageOrigin>(json).unwrap(),
                    origin
                );
            }
        }
    }

    /// A newer hub's app or mode never stops a transcript from loading.
    #[test]
    fn what_this_build_does_not_know_is_unknown() {
        let unknown = MessageOrigin::new(App::Unknown, Mode::Unknown);
        assert_eq!("watch:hummed".parse(), Ok(unknown));
        let json = serde_json::json!({ "app": "watch", "mode": "hummed" });
        assert_eq!(
            serde_json::from_value::<MessageOrigin>(json).unwrap(),
            unknown
        );
        assert_eq!("desk".parse::<MessageOrigin>(), Err(NotAnOrigin));
    }
}
