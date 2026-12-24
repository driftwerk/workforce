//! Posting to Slack for the person (DW-1020 §2.4): as them with their own
//! token, marked "Desk, on <name>'s behalf", or as an agent with its own
//! bot. Nothing posts without the person's OK, given on a draft's card,
//! unless a rule they set for that place lets it, and never from a turn
//! that outside content steered. Every draft is the person's alone, in
//! Postgres, so any replica sends it once.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::api::Failed;

/// The longest message Desk posts.
pub const TEXT_MAX: usize = 12_000;
/// The longest text one of Slack's section blocks takes.
const SECTION_MAX: usize = 3000;
/// The most drafts a person has waiting on them at once.
pub const HELD_MAX: i64 = 20;
/// How long a send may take before Desk can't tell whether it went.
pub const SENDING_FOR_SECS: f64 = 120.0;
/// The longest name a draft's place is kept by.
const NAME_MAX: usize = 80;

/// Who a post is from in Slack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Voice {
    /// The person, with their own token, marked as sent by Desk for them.
    Person,
    /// The agent, with its own Slack bot.
    Agent,
}

impl Voice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
        }
    }

    pub fn of(s: &str) -> Option<Self> {
        match s {
            "person" => Some(Self::Person),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }
}

/// What the person lets agents do when posting to one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Ask on a card first: the default.
    #[default]
    Ask,
    Send,
    Never,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Send => "send",
            Self::Never => "never",
        }
    }

    pub fn of(s: &str) -> Option<Self> {
        match s {
            "ask" => Some(Self::Ask),
            "send" => Some(Self::Send),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// Where a draft stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftState {
    /// Waiting on the person.
    Held,
    Sending,
    Sent,
    Discarded,
    /// Slack couldn't say whether it went: never sent again.
    Unsure,
}

impl DraftState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Discarded => "discarded",
            Self::Unsure => "unsure",
        }
    }

    pub fn of(s: &str) -> Option<Self> {
        match s {
            "held" => Some(Self::Held),
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            "discarded" => Some(Self::Discarded),
            "unsure" => Some(Self::Unsure),
            _ => None,
        }
    }
}

/// A rule the person keeps for posting to one place in one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendRule {
    pub team: String,
    /// A channel's id, or for a direct message the other person's.
    pub target: String,
    #[serde(default)]
    pub target_name: String,
    pub voice: Voice,
    pub rule: Rule,
}

impl SendRule {
    /// This rule with what the person sent made whole, or why it can't be
    /// kept.
    pub fn checked(self) -> Result<Self, String> {
        if !(super::rules::is_channel_id(&self.target) || is_user_id(&self.target)) {
            return Err("That isn't a Slack channel or person.".into());
        }
        Ok(Self {
            target_name: named(&self.target_name, &self.target),
            ..self
        })
    }
}

/// A message an agent drafted for the person to post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub id: Uuid,
    #[serde(skip)]
    pub person: String,
    pub agent: String,
    pub voice: Voice,
    pub team: String,
    pub workspace: String,
    /// The agent's bot's workspace, as its Slack setup names it.
    #[serde(skip)]
    pub bot: Option<String>,
    /// The boss conversation it was drafted in, told what came of it.
    #[serde(skip)]
    pub boss: Option<Uuid>,
    /// The conversation it goes to; none for a direct message not yet
    /// opened.
    pub channel: Option<String>,
    pub target: String,
    pub target_name: String,
    pub direct: bool,
    pub thread_ts: Option<String>,
    /// The message it answers, when it was read.
    pub quote: Option<Uuid>,
    pub text: String,
    pub state: DraftState,
    pub why: Option<String>,
    pub sent_ts: Option<String>,
    pub permalink: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Whether `id` is shaped like a Slack user's (`U0123ABCD`, `W0123ABCD`).
pub fn is_user_id(id: &str) -> bool {
    (3..=24).contains(&id.len())
        && id.starts_with(['U', 'W'])
        && id
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// `name` as a draft's place is kept: bounded, its `id` when empty.
pub fn named(name: &str, id: &str) -> String {
    match name.trim() {
        "" => id.to_string(),
        name => name.chars().take(NAME_MAX).collect(),
    }
}

impl Draft {
    /// Where it goes, as an agent is told: a person by their Slack id and a
    /// channel by the characters Slack allows in a channel's name, never by
    /// what anyone in the workspace may write as their name.
    pub fn spoken_place(&self) -> String {
        match (self.direct, self.target_name.strip_prefix('#')) {
            (true, _) => format!("<@{}>", self.target),
            (false, Some(name)) => std::iter::once('#')
                .chain(
                    name.chars()
                        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')),
                )
                .collect(),
            (false, None) => self.target_name.clone(),
        }
    }
}

/// `text` as a message is posted, or why it can't be.
pub fn checked_text(text: &str) -> Result<String, String> {
    let text = text.trim();
    match text.chars().count() {
        0 => Err("Say what the message says (`text`).".into()),
        n if n > TEXT_MAX => Err(format!(
            "That message is {n} characters: Desk posts at most {TEXT_MAX}."
        )),
        _ => Ok(text.to_string()),
    }
}

/// `text` with Slack's broadcasts (`<!here>`, `<!channel>`, `<!everyone>`)
/// made plain words, so a draft never pings a whole channel.
pub fn defused(text: &str) -> String {
    ["here", "channel", "everyone"]
        .iter()
        .fold(text.to_string(), |text, word| {
            let open = format!("<!{word}");
            let mut out = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(at) = rest.find(&open) {
                let after = &rest[at + open.len()..];
                match after
                    .find('>')
                    .filter(|end| after[..*end].is_empty() || after.starts_with('|'))
                {
                    Some(end) => {
                        out.push_str(&rest[..at]);
                        out.push('@');
                        out.push_str(word);
                        rest = &after[end + 1..];
                    }
                    None => {
                        out.push_str(&rest[..at + open.len()]);
                        rest = after;
                    }
                }
            }
            out.push_str(rest);
            out
        })
}

/// The line every post carries, saying who it is from and for whom.
pub fn attribution(voice: Voice, person: Option<&str>) -> String {
    match (voice, person.map(str::trim).filter(|n| !n.is_empty())) {
        (Voice::Person, Some(name)) => format!("Desk, on {name}'s behalf"),
        (Voice::Person, None) => "Desk, on behalf of the person it works for".into(),
        (Voice::Agent, Some(name)) => format!("For {name}, from Desk"),
        (Voice::Agent, None) => "Sent from Desk".into(),
    }
}

/// `text` cut into pieces of at most [`SECTION_MAX`] characters, each at a
/// line's end where one falls in it.
fn sections(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + SECTION_MAX).min(chars.len());
        let cut = match end == chars.len() {
            true => end,
            false => chars[start..end]
                .iter()
                .rposition(|c| *c == '\n')
                .map_or(end, |at| start + at + 1),
        };
        pieces.push(chars[start..cut].iter().collect::<String>());
        start = cut;
    }
    pieces
}

/// What `chat.postMessage` is given for `text`, marked with `line`: a
/// section per piece of it and a context block with the line, which no
/// markup in a name can change; the fallback text, which notifications
/// show, ends with the line too.
pub fn message(text: &str, line: &str) -> (String, Vec<Value>) {
    let blocks = sections(text)
        .into_iter()
        .map(|piece| json!({ "type": "section", "text": { "type": "mrkdwn", "text": piece } }))
        .chain(std::iter::once(json!({
            "type": "context",
            "elements": [{ "type": "plain_text", "text": line, "emoji": false }],
        })))
        .collect();
    (format!("{text}\n\n_{line}_"), blocks)
}

/// Whether a call posts now under `rule`, in a turn outside content did
/// not steer when `clean`: only "send", in a clean turn. "Never" is refused
/// in words.
pub fn posts_now(rule: Rule, clean: bool, place: &str, workspace: &str) -> Result<bool, String> {
    match rule {
        Rule::Never => Err(format!(
            "The person doesn't let agents post to {place} in {workspace}. They can change that in Settings → Connections → Slack."
        )),
        Rule::Send => Ok(clean),
        Rule::Ask => Ok(false),
    }
}

/// The errors Slack answers with when part of a call may have gone through.
const MAYBE_DONE: [&str; 4] = [
    "internal_error",
    "fatal_error",
    "service_unavailable",
    "request_timeout",
];

/// Whether Slack's refusal `failed` leaves the message surely unposted.
pub fn surely_unposted(failed: &Failed) -> bool {
    match failed {
        Failed::Unreachable => false,
        Failed::Said(error) => !MAYBE_DONE.contains(&error.as_str()),
        Failed::Limited(_) => true,
    }
}

/// Why Slack didn't take a post in `workspace` from `voice` (its bot
/// `bot`), in the person's words.
pub fn refused(failed: &Failed, voice: Voice, workspace: &str, bot: &str) -> String {
    match (failed, voice) {
        (Failed::Limited(wait), _) => format!(
            "Slack asked Desk to slow down in {workspace}: send it again in {} seconds.",
            wait.as_secs().max(1)
        ),
        (Failed::Said(error), voice) if surely_unposted(failed) => match (error.as_str(), voice) {
            (
                "invalid_auth" | "not_authed" | "token_revoked" | "token_expired"
                | "account_inactive",
                Voice::Person,
            ) => format!(
                "{workspace} signed Desk out. Approve it again in Settings → Connections → Slack."
            ),
            (
                "invalid_auth" | "not_authed" | "token_revoked" | "token_expired"
                | "account_inactive",
                Voice::Agent,
            ) => format!(
                "{bot}'s Slack bot was signed out of {workspace}. Connect it again in Settings → Connections → Slack."
            ),
            ("missing_scope", Voice::Person) => format!(
                "Desk's sign-in to {workspace} doesn't let it send yet. Press Let Desk send in Settings → Connections → Slack."
            ),
            ("missing_scope", Voice::Agent) => {
                format!("{bot}'s Slack app isn't allowed to post in {workspace}.")
            }
            ("not_in_channel", Voice::Person) => {
                format!("You aren't in that conversation in {workspace}.")
            }
            ("not_in_channel", Voice::Agent) => format!(
                "{bot} isn't in that channel in {workspace}: invite it there first."
            ),
            ("channel_not_found" | "user_not_found" | "cannot_dm_bot", _) => {
                format!("That conversation can't be reached in {workspace}.")
            }
            ("is_archived", _) => format!("That channel is archived in {workspace}."),
            ("thread_not_found" | "message_not_found", _) => {
                format!("That thread isn't in {workspace} any more.")
            }
            ("msg_too_long", _) => "That message is too long for Slack.".into(),
            ("restricted_action" | "restricted_action_read_only_channel", _) => {
                format!("{workspace} doesn't allow posting there.")
            }
            (other, _) => format!("Slack refused the message in {workspace} ({other})."),
        },
        (Failed::Unreachable | Failed::Said(_), _) => format!(
            "Slack didn't answer for {workspace}, so Desk can't tell whether it went. Check Slack before sending it again."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_marked_with_who_it_is_from_in_its_blocks_and_its_text() {
        let line = attribution(Voice::Person, Some("Sam *Lee*"));
        assert_eq!(line, "Desk, on Sam *Lee*'s behalf");
        let (text, blocks) = message("Notes are ready.", &line);
        assert!(text.ends_with("_Desk, on Sam *Lee*'s behalf_"), "{text}");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"]["text"], "Notes are ready.");
        assert_eq!(blocks[1]["type"], "context");
        assert_eq!(blocks[1]["elements"][0]["type"], "plain_text");
        assert_eq!(blocks[1]["elements"][0]["text"], line);
        assert_eq!(
            attribution(Voice::Person, Some("  ")),
            "Desk, on behalf of the person it works for"
        );
        assert_eq!(attribution(Voice::Agent, Some("Sam")), "For Sam, from Desk");
        assert_eq!(attribution(Voice::Agent, None), "Sent from Desk");
    }

    #[test]
    fn a_long_message_is_cut_into_sections_at_line_ends() {
        let line = "a".repeat(SECTION_MAX - 10);
        let text = format!("{line}\n{}", "b".repeat(SECTION_MAX + 5));
        let pieces = sections(&text);
        assert_eq!(pieces.len(), 3);
        assert_eq!(pieces[0], format!("{line}\n"));
        assert!(pieces.iter().all(|p| p.chars().count() <= SECTION_MAX));
        assert_eq!(pieces.concat(), text);
        assert_eq!(sections("é".repeat(SECTION_MAX).as_str()).len(), 1);
        assert!(sections("").is_empty());
    }

    #[test]
    fn a_message_is_checked_for_words_and_length() {
        assert_eq!(checked_text("  hi \n").unwrap(), "hi");
        assert!(checked_text(" \n ").is_err());
        assert!(checked_text(&"x".repeat(TEXT_MAX)).is_ok());
        assert!(checked_text(&"x".repeat(TEXT_MAX + 1))
            .unwrap_err()
            .contains("at most"));
    }

    #[test]
    fn broadcasts_are_made_plain_words() {
        assert_eq!(
            defused("<!here> ship it <!channel|channel> and <!everyone>"),
            "@here ship it @channel and @everyone"
        );
        assert_eq!(
            defused("<!subteam^S1|eng> <@U1>"),
            "<!subteam^S1|eng> <@U1>"
        );
        assert_eq!(defused("<!heresy> <!here"), "<!heresy> <!here");
    }

    #[test]
    fn only_a_send_rule_in_a_clean_turn_posts_at_once() {
        assert_eq!(posts_now(Rule::Send, true, "#ops", "Acme"), Ok(true));
        assert_eq!(posts_now(Rule::Send, false, "#ops", "Acme"), Ok(false));
        assert_eq!(posts_now(Rule::Ask, true, "#ops", "Acme"), Ok(false));
        assert!(posts_now(Rule::Never, true, "#ops", "Acme")
            .unwrap_err()
            .contains("doesn't let agents post to #ops in Acme"));
    }

    #[test]
    fn a_rule_is_for_a_channel_or_a_person() {
        let rule = |target: &str| SendRule {
            team: "T1".into(),
            target: target.into(),
            target_name: String::new(),
            voice: Voice::Person,
            rule: Rule::Send,
        };
        assert_eq!(rule("C011").checked().unwrap().target_name, "C011");
        assert!(rule("U011").checked().is_ok());
        assert!(rule("D011").checked().is_err());
        assert!(rule("#ops").checked().is_err());
    }

    #[test]
    fn a_refusal_is_said_in_words_for_its_voice() {
        let said = |e: &str, v| refused(&Failed::Said(e.into()), v, "Acme", "Lattice");
        assert!(said("not_in_channel", Voice::Agent).contains("invite it"));
        assert!(said("not_in_channel", Voice::Person).contains("You aren't in"));
        assert!(said("missing_scope", Voice::Person).contains("Let Desk send"));
        assert!(said("token_revoked", Voice::Agent).contains("Lattice's Slack bot"));
        assert!(refused(&Failed::Unreachable, Voice::Person, "Acme", "").contains("Check Slack"));
        assert!(said("internal_error", Voice::Person).contains("Check Slack"));
        assert!(surely_unposted(&Failed::Said("x".into())));
        assert!(surely_unposted(&Failed::Limited(
            super::super::api::DEFAULT_WAIT
        )));
        assert!(!surely_unposted(&Failed::Unreachable));
        for maybe in MAYBE_DONE {
            assert!(!surely_unposted(&Failed::Said(maybe.into())), "{maybe}");
        }
    }

    #[test]
    fn names_kinds_and_states_read_back() {
        for v in [Voice::Person, Voice::Agent] {
            assert_eq!(Voice::of(v.as_str()), Some(v));
        }
        for r in [Rule::Ask, Rule::Send, Rule::Never] {
            assert_eq!(Rule::of(r.as_str()), Some(r));
        }
        for s in [
            DraftState::Held,
            DraftState::Sending,
            DraftState::Sent,
            DraftState::Discarded,
            DraftState::Unsure,
        ] {
            assert_eq!(DraftState::of(s.as_str()), Some(s));
        }
        assert!(is_user_id("U0ABC") && is_user_id("W0ABC") && !is_user_id("C0ABC"));
        assert_eq!(named(&"n".repeat(100), "C1").chars().count(), NAME_MAX);
    }
}
