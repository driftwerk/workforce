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
