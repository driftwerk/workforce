//! How a reminder or a scheduled job rings on Desk when it fires: a popup,
//! a sound or a voice, snoozed or dismissed there. Each agent's alarm
//! settings are kept in Desk; a job keeps only what it sets in their place.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where on the screen the popup shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlarmPosition {
    Center,
    TopLeft,
    Top,
    TopRight,
    BottomLeft,
    Bottom,
    BottomRight,
}

/// What is heard while it rings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlarmSound {
    Tone,
    Voice,
    ToneThenVoice,
    Silent,
}

/// Which of Desk's alarm tones plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlarmTone {
    Chime,
    Bell,
    Beacon,
    Pulse,
    Digital,
}

/// The longest a sound repeats, the longest snooze, the most snoozes and
/// the longest message the voice says.
pub const MAX_REPEAT_MINUTES: u32 = 60;
pub const MAX_SNOOZE_MINUTES: u32 = 24 * 60;
pub const MAX_SNOOZES: u32 = 20;
pub const MAX_SAY_CHARS: usize = 500;

const FIELDS: [&str; 8] = [
    "ring",
    "position",
    "sound",
    "tone",
    "say",
    "repeat_minutes",
    "snooze_minutes",
    "snoozes",
];

/// A job's own alarm: each setting left out rings as its agent's do in Desk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    /// Whether it rings at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<AlarmPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<AlarmSound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<AlarmTone>,
    /// What the voice says instead of the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub say: Option<String>,
    /// How long the sound repeats; 0 sounds it once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_minutes: Option<u32>,
    /// How many times it can be snoozed before it stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozes: Option<u32>,
}

impl Alarm {
    /// An alarm a tool or a request may leave out, as `from_input` reads it.
    pub fn from_optional(input: Option<Value>) -> Result<Option<Self>, String> {
        input.map(Self::from_input).transpose()
    }

    /// For `serde(deserialize_with)`: an optional alarm read as
    /// `from_optional` reads it, so a request refuses what a tool would.
    pub fn deserialize_optional<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Self>, D::Error> {
        Self::from_optional(Option::deserialize(d)?).map_err(serde::de::Error::custom)
    }

    /// An alarm as a tool or a request gives it, refused in words the
    /// asker can act on.
    pub fn from_input(input: Value) -> Result<Self, String> {
        let unknown: Vec<&str> = input
            .as_object()
            .ok_or("'alarm' must be an object")?
            .keys()
            .map(String::as_str)
            .filter(|k| !FIELDS.contains(k))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "Unknown alarm setting(s): {}. Use: {}",
                unknown.join(", "),
                FIELDS.join(", ")
            ));
        }
        let alarm: Self =
            serde_json::from_value(input).map_err(|e| format!("Invalid alarm: {e}"))?;
        alarm.check().map(|()| alarm)
    }

    /// Why Desk could not ring it as set, if it could not.
    pub fn check(&self) -> Result<(), String> {
        let over = |value: Option<u32>, range: std::ops::RangeInclusive<u32>, what: &str| {
            value
                .filter(|v| !range.contains(v))
                .map(|_| format!("'{what}' must be from {} to {}", range.start(), range.end()))
        };
        let say = self.say.as_deref().map(str::trim);
        [
            over(
                self.repeat_minutes,
                0..=MAX_REPEAT_MINUTES,
                "repeat_minutes",
            ),
            over(
                self.snooze_minutes,
                1..=MAX_SNOOZE_MINUTES,
                "snooze_minutes",
            ),
            over(self.snoozes, 0..=MAX_SNOOZES, "snoozes"),
            say.filter(|s| s.is_empty())
                .map(|_| "'say' must not be empty".to_string()),
            say.filter(|s| s.chars().count() > MAX_SAY_CHARS)
                .map(|_| format!("'say' must be at most {MAX_SAY_CHARS} characters")),
        ]
        .into_iter()
        .flatten()
        .next()
        .map_or(Ok(()), Err)
    }

    /// The JSON schema of an alarm, as the tools that take one offer it.
    pub fn input_schema() -> Value {
        serde_json::json!({
            "type": "object",
            "description": "How it rings in Desk when it fires: a popup with Snooze and Dismiss, and a sound. \
                            Leave out a setting to ring as the agent's own alarm settings in Desk say.",
            "properties": {
                "ring": { "type": "boolean", "description": "false: no popup or sound for this one" },
                "position": {
                    "type": "string",
                    "enum": ["center", "top_left", "top", "top_right", "bottom_left", "bottom", "bottom_right"],
                    "description": "Where on the screen the popup shows"
                },
                "sound": {
                    "type": "string",
                    "enum": ["tone", "voice", "tone_then_voice", "silent"],
                    "description": "An alarm tone, a voice saying the message, the tone then the voice, or no sound"
                },
                "tone": {
                    "type": "string",
                    "enum": ["chime", "bell", "beacon", "pulse", "digital"],
                    "description": "Which alarm tone plays"
                },
                "say": { "type": "string", "description": "What the voice says, if not the message itself" },
                "repeat_minutes": {
                    "type": "integer", "minimum": 0, "maximum": MAX_REPEAT_MINUTES,
                    "description": "How many minutes the sound repeats before it stops; 0 sounds it once"
                },
                "snooze_minutes": {
                    "type": "integer", "minimum": 1, "maximum": MAX_SNOOZE_MINUTES,
                    "description": "How long Snooze puts it off"
                },
                "snoozes": {
                    "type": "integer", "minimum": 0, "maximum": MAX_SNOOZES,
                    "description": "How many times it can be snoozed before it stops"
                }
            }
        })
    }
}

/// A firing's alarm as Desk is given it: the job's name and its own
/// settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskAlarm {
    pub name: String,
    #[serde(flatten)]
    pub alarm: Alarm,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_alarm_from_input_keeps_what_it_sets() {
        let alarm = Alarm::from_input(json!({
            "position": "bottom_left",
            "sound": "tone_then_voice",
            "tone": "bell",
            "say": "Stand-up",
            "repeat_minutes": 5,
            "snooze_minutes": 10,
            "snoozes": 3
        }))
        .unwrap();
        assert_eq!(
            alarm,
            Alarm {
                ring: None,
                position: Some(AlarmPosition::BottomLeft),
                sound: Some(AlarmSound::ToneThenVoice),
                tone: Some(AlarmTone::Bell),
                say: Some("Stand-up".into()),
                repeat_minutes: Some(5),
                snooze_minutes: Some(10),
                snoozes: Some(3),
            }
        );
    }

    #[test]
    fn a_request_refuses_what_a_tool_would() {
        #[derive(Debug, Deserialize)]
        struct Edit {
            #[serde(default, deserialize_with = "Alarm::deserialize_optional")]
            alarm: Option<Alarm>,
        }
        let read = |v| serde_json::from_value::<Edit>(v).map(|e| e.alarm);
        assert_eq!(read(json!({})).unwrap(), None);
        assert_eq!(read(json!({"alarm": null})).unwrap(), None);
        assert_eq!(
            read(json!({"alarm": {"snoozes": 2}})).unwrap(),
            Some(Alarm {
                snoozes: Some(2),
                ..Alarm::default()
            })
        );
        let refused = read(json!({"alarm": {"volume": 11}})).unwrap_err();
        assert!(refused.to_string().contains("volume"), "{refused}");
    }

    #[test]
    fn an_empty_alarm_is_every_default() {
        assert_eq!(Alarm::from_input(json!({})).unwrap(), Alarm::default());
        assert_eq!(serde_json::to_value(Alarm::default()).unwrap(), json!({}));
    }

    #[test]
    fn an_alarm_from_input_refuses_what_desk_cannot_ring() {
        let refused = |input: Value| Alarm::from_input(input).unwrap_err();
        assert!(refused(json!("loud")).contains("must be an object"));
        assert!(refused(json!({"volume": 11})).contains("Unknown alarm setting(s): volume"));
        assert!(refused(json!({"position": "left"})).starts_with("Invalid alarm"));
        assert!(refused(json!({"repeat_minutes": 61}))
            .contains("'repeat_minutes' must be from 0 to 60"));
        assert!(refused(json!({"snooze_minutes": 0})).contains("'snooze_minutes'"));
        assert!(refused(json!({"snoozes": 21})).contains("'snoozes'"));
        assert!(refused(json!({"say": "  "})).contains("must not be empty"));
        assert!(refused(json!({"say": "a".repeat(501)})).contains("at most 500"));
    }

    #[test]
    fn a_desk_alarm_is_its_name_beside_its_settings() {
        let alarm = DeskAlarm {
            name: "stand-up".into(),
            alarm: Alarm {
                snoozes: Some(2),
                ..Alarm::default()
            },
        };
        let wire = serde_json::to_value(&alarm).unwrap();
        assert_eq!(wire, json!({"name": "stand-up", "snoozes": 2}));
        assert_eq!(serde_json::from_value::<DeskAlarm>(wire).unwrap(), alarm);
    }

    #[test]
    fn the_schema_offers_every_setting() {
        let schema = Alarm::input_schema();
        let offered: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(offered.len(), FIELDS.len());
        assert!(FIELDS.iter().all(|f| offered.contains(f)));
    }
}
