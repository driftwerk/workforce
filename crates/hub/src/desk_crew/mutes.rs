//! What the person muted (DW-1303, [`workforce_desk::mutes`]), as the crew
//! keeps to it: a muted session's cards wait, durably, until its mute is
//! over; its popups never come; its boss is told, and what it asks them of
//! the session is held the same. Its boss still answers what it can.
//!
//! `crew.mute` sets it from chat: the person says "mute acme-web until
//! tomorrow" and the boss does, only in a turn answering their own words.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_desk::crew::{Extras, MentionedSuggestion, PartyKind, Suggestion};
use workforce_desk::mutes::{until_words, MuteFor, MuteOf};
use workforce_desk::open_item::OpenItem;
use workforce_desk::update_store::HeldCard;

use super::tools::Bound;
use super::CrewHub;
use crate::boss::deliver::Delivered;
use crate::desk_surface::{Delivery, Stamp};

pub const NAME: &str = "crew.mute";

pub const DESCRIPTION: &str = "Mute a session for the person, or its whole project (its folder and every worktree and session in it, also those to come), or turn it back on, when they say so in their own message to you: session_id, project: true for the project, and for: hour, tomorrow (tomorrow morning), always (until they turn it back on) or off; or minutes for another time. Muted, nothing of it pops up, sounds, is said aloud or goes to their phone; what you ask them of it is held and comes to them once the mute is over. With nothing else it lists what is muted. It changes it only in a turn answering their own message; then tell them in one line what you changed.";

/// How long a held card is put off for at a time: it is looked at again
/// then, so one whose mute was turned off early goes soon after.
const LOOK_AGAIN: Duration = Duration::minutes(1);

pub fn schema() -> Value {
    json!({ "type": "object", "properties": {
        "session_id": { "type": "string", "description": "The session to mute, or one in the project to mute" },
        "project": { "type": "boolean", "description": "true: its whole project, not the session alone" },
        "for": { "type": "string", "enum": ["hour", "tomorrow", "always", "off"], "description": "How long: always is until they turn it back on, off turns it back on now" },
        "minutes": { "type": "integer", "minimum": 1, "description": "How long in minutes, when it is neither an hour nor until tomorrow" }
    } })
}

/// How long `input` says; none to only read what is muted.
fn how_of(input: &Value) -> Result<Option<MuteFor>, String> {
    match (&input["for"], &input["minutes"]) {
        (Value::Null, Value::Null) => Ok(None),
        (Value::Null, m) => m
            .as_i64()
            .map(|m| Some(MuteFor::Minutes(m)))
            .ok_or_else(|| "minutes is a whole number.".into()),
        (how, Value::Null) => match how.as_str().map(str::trim) {
            Some("hour") => Ok(Some(MuteFor::Hour)),
            Some("tomorrow") => Ok(Some(MuteFor::Tomorrow)),
            Some("always") => Ok(Some(MuteFor::Always)),
            Some("off") => Ok(Some(MuteFor::Off)),
            _ => Err("for is hour, tomorrow, always or off.".into()),
        },
        _ => Err("Say for or minutes, not both.".into()),
    }
}

/// Whether the call with `input` only reads what is muted.
pub(crate) fn only_reads(input: &Value) -> bool {
    input["for"].is_null() && input["minutes"].is_null()
}

/// Whether the session `id`, as a notice names it, is muted on a Desk this
/// hub runs.
pub(crate) fn session_muted(id: &str) -> bool {
    let Ok(id) = id.parse::<Uuid>() else {
        return false;
    };
    super::crews()
        .iter()
        .any(|crew| crew.desk.muted(id).is_some())
}

/// What a boss is told of a session the person muted `until` then.
pub(crate) fn told(until: &str) -> String {
    format!(
        "The person muted it {until}: don't tell them of it. Answer what you may yourself; what \
         only they can decide, ask as ever: Desk holds it and puts it to them once the mute is over."
    )
}

/// What the boss is told of a question of a muted session's that waits for
/// the mute to be over.
pub(crate) const HELD: &str = "The person muted its session, so it is held, not lost: its card \
     comes to your chat with them once, silently, when the mute is over. Don't ask it again or \
     tell them of it, and carry on with what doesn't need them.";

impl CrewHub {
    /// What the boss is told of session `id` when the person muted it.
    pub(crate) fn muted_words(&self, id: Uuid) -> Option<String> {
        self.desk
            .muted(id)
            .map(|m| told(&m.until_words(Utc::now(), &self.desk.timezone())))
    }

    /// Whether `item` is about a session muted now: it isn't put to the
    /// person until that is over.
    pub(crate) fn item_muted(&self, item: &OpenItem) -> bool {
        item.session.is_some_and(|s| self.desk.muted(s).is_some())
    }

    /// Whether `item` came while its session was muted: no popup of its
    /// opening, then or when the mute is over, so what one held back never
    /// comes all at once.
    pub(super) fn item_hushed(&self, item: &OpenItem) -> bool {
        item.session
            .is_some_and(|s| self.desk.hushed(s, item.opened_at))
    }

    /// The items that came while their session was muted and whose card is
    /// still held: said by that card first, and by nothing before it.
    pub(super) async fn held_by_mute(&self, items: &[OpenItem]) -> HashSet<Uuid> {
        let hushed: Vec<&OpenItem> = items.iter().filter(|i| self.item_hushed(i)).collect();
        let bosses: HashSet<&str> = hushed.iter().map(|i| i.boss.as_str()).collect();
        let mut held = HashSet::new();
        for boss in bosses {
            match self.desk.store().cards_held_items(boss).await {
                Ok(ids) => held.extend(ids),
                Err(e) => {
                    tracing::info!(%boss, error = %format!("{e:#}"), "the cards a mute holds couldn't be read");
                }
            }
        }
        hushed
            .into_iter()
            .map(|i| i.id)
            .filter(|id| held.contains(id))
            .collect()
    }

    /// Whether a line about the session `about` is only there to read: the
    /// person has it muted now.
    pub(super) fn about_muted(&self, about: Option<Uuid>) -> bool {
        about.is_some_and(|s| self.desk.muted(s).is_some())
    }

    /// Whether a line about `item` is only there to read: each session it
    /// is about or linked to is muted now, or was as it opened.
    pub(crate) fn item_quiet(&self, item: &OpenItem) -> bool {
        self.item_quiet_at(item, item.opened_at)
    }

    /// Whether what came of `item` at `at` came of sessions muted alone,
    /// now or then: no update or roundup comes because of it.
    pub(super) fn item_quiet_at(&self, item: &OpenItem, at: DateTime<Utc>) -> bool {
        let about = match item.session {
            Some(s) => vec![s],
            None => item.linked(),
        };
        !about.is_empty() && about.iter().all(|s| self.desk.hushed(*s, at))
    }

    /// Whether the card `s` proposes something of a session muted now.
    pub(crate) fn suggestion_muted(&self, s: &Suggestion) -> bool {
        s.subject
            .as_ref()
            .filter(|p| p.kind == PartyKind::Session)
            .and_then(|p| p.id.parse().ok())
            .is_some_and(|id| self.desk.muted(id).is_some())
    }

    /// The requests that wait in sessions muted now.
    pub(super) fn muted_requests(&self) -> Vec<Uuid> {
        self.desk
            .list()
            .iter()
            .filter(|v| v.muted.is_some())
            .filter_map(|v| v.pending.as_ref().map(|p| p.id))
            .collect()
    }

    /// Says `text`, of a session the person muted, in `boss`'s Desk DM,
    /// however that boss runs: there to read, never notified of, read aloud
    /// or sent to Slack, and never held, where a roundup would bring it.
    pub(super) async fn say_quietly(&self, boss: &str, text: &str) {
        let Some((service, _)) = self.overseer_named(boss) else {
            tracing::warn!(%boss, text, "no DM to say a muted session's line in");
            return;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return;
        };
        let line = Delivery::text(DeliveryKind::Notice, text).stamped(Stamp::MUTED);
        let dm = super::conversing::cards::dm_target();
        if let Err(e) = crate::desk_surface::deliver(&service, &owner, &dm, line).await {
            tracing::warn!(%boss, error = %format!("{e:#}"), "a muted session's line wasn't put in the DM");
        }
    }

    /// Puts the card `s`, of a session the person muted, in `boss`'s Desk
    /// DM with its buttons, once: there to read, and in no update.
    pub(super) async fn suggest_quietly(&self, boss: &str, s: &Suggestion) {
        let request = format!("muted-suggestion:{}", s.id);
        if self.in_dm(boss, &request) {
            return;
        }
        let Some((service, _)) = self.overseer_named(boss) else {
            return;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return;
        };
        let line = Delivery {
            request_id: Some(request),
            ..Delivery::text(DeliveryKind::Question, format!("Suggested: {}", s.text))
        }
        .stamped(Stamp::MUTED);
        let extras = Extras {
            suggestions: vec![MentionedSuggestion {
                id: s.id.clone(),
                text: s.text.clone(),
                state: s.state,
            }],
            ..Default::default()
        };
        if let Err(e) = self
            .deliver_with_extras(&service, &owner, line, &extras)
            .await
        {
            tracing::warn!(%boss, card = %s.id, error = %format!("{e:#}"), "a muted session's card wasn't put in the DM");
        }
    }

    /// `line`, about the session `about`: only there to read while the
    /// person has that muted.
    pub(super) fn quiet_if_muted(&self, line: Delivery, about: Option<Uuid>) -> Delivery {
        match self.about_muted(about) {
            true => line.stamped(Stamp::MUTED),
            false => line,
        }
    }

    /// [`Self::item_muted`] of the item `id`; one that can't be read isn't.
    pub(super) async fn card_muted(&self, id: Option<Uuid>) -> bool {
        self.item_of_card(id)
            .await
            .is_some_and(|i| self.item_muted(&i))
    }

    /// [`Self::item_hushed`] of the item `id`; one that can't be read isn't.
    pub(super) async fn card_hushed(&self, id: Option<Uuid>) -> bool {
        self.item_of_card(id)
            .await
            .is_some_and(|i| self.item_hushed(&i))
    }

    /// Whether what `about` names, an item (`item:<id>`) or a boss's card
    /// (`card:<id>`), is of a session muted now; one that can't be read
    /// isn't.
    pub(crate) async fn of_muted(&self, about: &str) -> bool {
        match about.split_once(':') {
            Some(("item", id)) => self.card_muted(id.parse().ok()).await,
            Some(("card", id)) => match self.desk.store().suggestion(id).await {
                Ok(s) => s.is_some_and(|s| self.suggestion_muted(&s)),
                Err(e) => {
                    tracing::info!(card = %id, error = %format!("{e:#}"), "a held card couldn't be read to see whether it is muted: it goes");
                    false
                }
            },
            _ => false,
        }
    }

    async fn item_of_card(&self, id: Option<Uuid>) -> Option<OpenItem> {
        let id = id?;
        self.desk
            .store()
            .open_item(id)
            .await
            .inspect_err(|e| tracing::info!(item = %id, error = %format!("{e:#}"), "a card's item couldn't be read to see whether it is muted: it goes"))
            .ok()
            .flatten()
    }

    /// Keeps the card of `boss` about muted item `item`, until its session's
    /// mute is over: what became of it. None when it couldn't be kept; it
    /// is in the person's list once the mute is over all the same.
    pub(super) async fn hold_muted(
        &self,
        boss: &str,
        item: Option<Uuid>,
        text: String,
        extras: Extras,
    ) -> Option<Delivered> {
        let card = HeldCard {
            id: Uuid::new_v4(),
            boss: boss.to_string(),
            item_id: item,
            text,
            extras,
            post_by: Utc::now() + LOOK_AGAIN,
        };
        self.keep_muted(&card)
            .await
            .then_some(Delivered::Held(None))
    }

    /// Keeps `card`, whose session is muted, to look at again soon: whether
    /// it is kept.
    pub(super) async fn keep_muted(&self, card: &HeldCard) -> bool {
        let by = Utc::now() + LOOK_AGAIN;
        let store = self.desk.store();
        let kept = match store.card_put_off(card.id, by).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let card = HeldCard {
                    post_by: by,
                    ..card.clone()
                };
                store.card_hold(&card).await
            }
            Err(e) => Err(e),
        };
        kept.inspect_err(|e| tracing::warn!(card = %card.id, error = %format!("{e:#}"), "a muted session's card wasn't kept"))
            .is_ok()
    }

    /// `crew.mute` for the boss `b`, in a turn answering the person's own
    /// message alone when it changes anything.
    pub(super) async fn mute_tool(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let theirs = workforce_agent::runner::CURRENT_SESSION_ID
            .try_with(Clone::clone)
            .ok()
            .is_some_and(|sid| self.persons_turn(b, &sid));
        self.mute_as(b, input, theirs).await
    }

    /// What is muted in the scope of the boss `b`, or a mute changed as
    /// `input` says on the person's own word this turn (`theirs`).
    pub(crate) async fn mute_as(
        &self,
        b: &Bound,
        input: &Value,
        theirs: bool,
    ) -> Result<Value, String> {
        let Some(how) = how_of(input)? else {
            return Ok(json!(self.mutes_said(b, Utc::now())));
        };
        let id: Uuid = input["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Say which session: its session_id.")?
            .parse()
            .map_err(|_| "session_id isn't a session's id.")?;
        self.session_seen(id, &b.seen)?;
        if !theirs {
            return Err("Only the person mutes a session or turns it back on, in a message of their own. If they just asked, ask them to say it again; else suggest it to them.".into());
        }
        let of = match input["project"].as_bool() {
            Some(true) => MuteOf::ProjectOf(id),
            _ => MuteOf::Session(id),
        };
        self.desk.mute(of, how).await.map_err(|e| e.to_string())?;
        Ok(json!(format!(
            "Changed. {} Tell the person in one line what you changed.",
            self.mutes_said(b, Utc::now())
        )))
    }

    /// Everything muted at `now` that the boss `b` sees, in words; a
    /// project only by a session of it in its scope.
    pub(super) fn mutes_said(&self, b: &Bound, now: DateTime<Utc>) -> String {
        let tz = self.desk.timezone();
        let seen: Vec<_> = self
            .desk
            .list()
            .into_iter()
            .filter(|v| self.session_seen(v.id, &b.seen).is_ok())
            .collect();
        let muted: Vec<String> = seen
            .iter()
            .filter_map(|v| {
                let muted = v.muted.as_ref()?;
                let by = match muted.by {
                    workforce_desk::mutes::MutedBy::Session => "",
                    workforce_desk::mutes::MutedBy::Project => ", with its whole project",
                };
                Some(format!(
                    "{} (session_id {}{by}) {}",
                    v.label(),
                    v.id,
                    until_words(muted.until, now, &tz)
                ))
            })
            .collect();
        match muted.is_empty() {
            true => "Nothing of theirs is muted now.".into(),
            false => format!("Muted now: {}.", muted.join("; ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_with_nothing_given_and_takes_one_length_it_knows() {
        assert_eq!(how_of(&json!({})), Ok(None));
        assert_eq!(how_of(&json!({"for": "hour"})), Ok(Some(MuteFor::Hour)));
        assert_eq!(
            how_of(&json!({"minutes": 90})),
            Ok(Some(MuteFor::Minutes(90)))
        );
        assert!(how_of(&json!({"for": "a while"})).is_err());
        assert!(how_of(&json!({"for": "hour", "minutes": 5})).is_err());
        assert!(only_reads(&json!({"session_id": "x"})));
        assert!(!only_reads(&json!({"for": "off"})));
    }
}
