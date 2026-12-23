//! What a person lets agents read in one Slack workspace, and the one
//! check every read goes through: their direct messages, the messages that
//! mention them, and the channels they chose. Any other channel stays
//! closed, even one they can see.

use serde::{Deserialize, Serialize};

/// The most channels a person chooses in one workspace.
pub const MAX_CHANNELS: usize = 200;

/// A channel a person chose, by its id and the name it had then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub name: String,
}

/// What agents may read in one workspace. Nothing until the person says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reading {
    /// Their direct messages, group ones too.
    pub dms: bool,
    /// Messages that mention them, in any conversation they are in.
    pub mentions: bool,
    pub channels: Vec<Channel>,
}

/// Where a message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place<'a> {
    /// A direct message, or a group one.
    Direct,
    Channel(&'a str),
}

/// What is read: a message, which may mention the person, or all of a
/// conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    Message { mentions_me: bool },
    Conversation,
}

impl Reading {
    /// Whether channel `id` is one the person chose.
    pub fn chose(&self, id: &str) -> bool {
        self.channels.iter().any(|c| c.id == id)
    }

    /// The name the person knows channel `id` by, as they chose it.
    fn named(&self, id: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.as_str())
    }

    /// These rules, with what the person sent made whole: each channel
    /// once, named, at most [`MAX_CHANNELS`]; or why they can't be kept.
    pub fn checked(self) -> Result<Self, String> {
        if self.channels.len() > MAX_CHANNELS {
            return Err(format!(
                "Agents read at most {MAX_CHANNELS} channels in a workspace."
            ));
        }
        if let Some(bad) = self.channels.iter().find(|c| !is_channel_id(&c.id)) {
            return Err(format!("{} isn't a Slack channel.", bad.name));
        }
        let mut seen = std::collections::BTreeSet::new();
        let channels = self
            .channels
            .into_iter()
            .filter(|c| seen.insert(c.id.clone()))
            .map(|c| Channel {
                name: match c.name.trim().trim_start_matches('#') {
                    "" => c.id.clone(),
                    name => name.chars().take(80).collect(),
                },
                id: c.id,
            })
            .collect();
        Ok(Self { channels, ..self })
    }
}

/// Whether `id` is shaped like a Slack channel's (`C0123ABCD`, `G0123ABCD`).
pub fn is_channel_id(id: &str) -> bool {
    (3..=24).contains(&id.len())
        && id.starts_with(['C', 'G'])
        && id
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Whether agents may read `read` at `place` in `workspace` under `rules`,
/// or why not, in the person's words.
pub fn readable(
    rules: &Reading,
    workspace: &str,
    place: Place<'_>,
    read: Read,
) -> Result<(), String> {
    let mentioned = matches!(read, Read::Message { mentions_me: true }) && rules.mentions;
    match place {
        Place::Direct if rules.dms => Ok(()),
        Place::Direct => Err(format!(
            "You haven't let agents read your direct messages in {workspace}. You can in Settings → Connections → Slack."
        )),
        Place::Channel(id) if rules.chose(id) || mentioned => Ok(()),
        Place::Channel(id) => Err(format!(
            "{} isn't one of the channels you let agents read in {workspace}. You can add it in Settings → Connections → Slack.",
            rules
                .named(id)
                .map_or_else(|| "That channel".to_string(), |n| format!("#{n}"))
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(dms: bool, mentions: bool, channels: &[&str]) -> Reading {
        Reading {
            dms,
            mentions,
            channels: channels
                .iter()
                .map(|id| Channel {
                    id: id.to_string(),
                    name: id.to_lowercase(),
                })
                .collect(),
        }
    }

    const MSG: Read = Read::Message { mentions_me: false };
    const MENTION: Read = Read::Message { mentions_me: true };

    #[test]
    fn nothing_is_read_until_the_person_says() {
        let none = Reading::default();
        for (place, read) in [
            (Place::Direct, MSG),
            (Place::Channel("C1"), MSG),
            (Place::Channel("C1"), MENTION),
            (Place::Channel("C1"), Read::Conversation),
        ] {
            assert!(readable(&none, "Acme", place, read).is_err());
        }
    }

    #[test]
    fn direct_messages_mentions_and_chosen_channels_are_read() {
        let r = rules(true, true, &["C1"]);
        assert!(readable(&r, "Acme", Place::Direct, Read::Conversation).is_ok());
        assert!(readable(&r, "Acme", Place::Channel("C1"), Read::Conversation).is_ok());
        assert!(readable(&r, "Acme", Place::Channel("C2"), MENTION).is_ok());
    }

    #[test]
    fn a_channel_not_chosen_is_refused_in_words_even_with_mentions_on() {
        let r = rules(true, true, &["C1"]);
        let why = readable(&r, "Acme", Place::Channel("C2"), Read::Conversation).unwrap_err();
        assert!(
            why.contains("isn't one of the channels you let agents read in Acme"),
            "{why}"
        );
        assert!(readable(&r, "Acme", Place::Channel("C2"), MSG).is_err());
        let off = rules(false, false, &["C1"]);
        assert!(readable(&off, "Acme", Place::Channel("C2"), MENTION).is_err());
        assert!(readable(&off, "Acme", Place::Direct, MSG)
            .unwrap_err()
            .contains("direct messages in Acme"));
    }

    #[test]
    fn rules_kept_are_each_channel_once_named_and_bounded() {
        let sent = Reading {
            dms: true,
            mentions: false,
            channels: vec![
                Channel {
                    id: "C011".into(),
                    name: " #ops ".into(),
                },
                Channel {
                    id: "C011".into(),
                    name: "ops".into(),
                },
                Channel {
                    id: "G022".into(),
                    name: "".into(),
                },
            ],
        };
        let kept = sent.checked().unwrap();
        assert_eq!(
            kept.channels,
            [
                Channel {
                    id: "C011".into(),
                    name: "ops".into()
                },
                Channel {
                    id: "G022".into(),
                    name: "G022".into()
                }
            ]
        );
        let bad = rules(false, false, &["D011"]);
        assert!(bad.checked().is_err(), "a DM isn't a channel to choose");
        let many = rules(
            false,
            false,
            &(0..=MAX_CHANNELS)
                .map(|n| format!("C{n}"))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert!(many.checked().is_err());
    }
}
