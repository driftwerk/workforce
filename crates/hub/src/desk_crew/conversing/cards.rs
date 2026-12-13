//! A conversation boss's cards for the person: each in a row of its own in
//! their DM, its buttons with it, kept under an id of the card's own
//! ([`card_row`]), and its answer told back in the conversation. The cards
//! Desk's own looks make in its name go the same way ([`CrewHub::suggest`]);
//! one a failed post or a restart left out is posted by the next look
//! ([`CrewHub::post_unshown_cards`]). A boss on another hub's card is kept
//! here by the link it came on, and shown in its group's boss conversation
//! there ([`crate::boss::remote::card`]).

use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::desk::DeskCard;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Oversight, Runtime};
use workforce_common::session::SessionStore;
use workforce_desk::crew::{Extras, MentionedSuggestion, Suggestion, SuggestionState};

use super::super::CrewHub;
use crate::boss::store::Conversation;
use crate::serve::AgentService;

/// How far back a look finds cards left out of the DM: past the longest
/// the person's cadence holds one.
const UNSHOWN_KEPT: Duration = Duration::days(2);

/// How long a card is left to its own post before a look posts it.
const UNSHOWN_AFTER: Duration = Duration::minutes(1);

/// The DM row of the card `card` a boss made in conversation
/// `conversation`: one per card.
pub(crate) fn card_row(conversation: Uuid, card: &str) -> Uuid {
    Uuid::new_v5(&conversation, format!("card:{card}").as_bytes())
}

/// The keys a card made by a boss on another hub keeps its link and the
/// words its boss was shown under.
const LINK: &str = "link";
const SHOWN: &str = "shown";

/// Where a card's answer goes back to its boss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MadeIn {
    /// The boss's conversation here.
    Conversation(Uuid),
    /// The link a boss on another hub made it on, whose outbox tells it,
    /// and the card as its grant let that boss read it: its answer quotes
    /// only that.
    Link { link: Uuid, shown: String },
}

impl MadeIn {
    /// Keeps it on `action`, a card's.
    pub(crate) fn keep(self, action: &mut Value) {
        match self {
            Self::Conversation(c) => action[crate::boss::tools::CONVERSATION] = json!(c),
            Self::Link { link, shown } => {
                action[LINK] = json!(link);
                action[SHOWN] = json!(shown);
            }
        }
    }
}

/// Where a card was made, when a boss made it in its conversation or on a
/// link.
pub(crate) fn made_in(s: &Suggestion) -> Option<MadeIn> {
    let kept = |key: &str| s.action[key].as_str().and_then(|v| v.parse().ok());
    kept(crate::boss::tools::CONVERSATION)
        .map(MadeIn::Conversation)
        .or_else(|| {
            Some(MadeIn::Link {
                link: kept(LINK)?,
                shown: s.action[SHOWN].as_str()?.to_string(),
            })
        })
}

/// What the boss is told of its card `id`, saying `text`, put before the
/// person as `why` leaves it to them.
pub(crate) fn said(id: &str, text: &str, why: &str) -> Value {
    json!({
        "suggested": text,
        "card": id,
        "said": format!(
            "Suggested to the person (card {id}); nothing done yet: {why}. Their accepting or dismissing it comes back to you here."
        ),
    })
}

/// Whether `person`'s conversation on `channel` in `sessions` has the row
/// `row`.
pub(crate) fn has_row(sessions: &dyn SessionStore, channel: &str, person: &str, row: Uuid) -> bool {
    let row = row.to_string();
    sessions
        .find(channel, person)
        .ok()
        .flatten()
        .and_then(|head| sessions.get(&head.id).ok().flatten())
        .is_some_and(|c| c.messages.iter().any(|m| m.id == row))
}

impl CrewHub {
    /// The boss `agent` and its conversation with the person, when it runs
    /// as one and has one.
    pub(crate) async fn conversing_boss(
        &self,
        agent: &str,
    ) -> eyre::Result<Option<(Arc<AgentService>, Conversation)>> {
        let Some((service, o)) = self
            .overseer_named(agent)
            .filter(|(_, o)| o.runtime == Runtime::Conversation)
        else {
            return Ok(None);
        };
        Ok(self
            .conversation_with(&service, &o)
            .await?
            .map(|c| (service, c)))
    }

    /// The conversation of the boss `service`, overseeing as `o`, with the
    /// person, once it has one.
    async fn conversation_with(
        &self,
        service: &AgentService,
        o: &Oversight,
    ) -> eyre::Result<Option<Conversation>> {
        let Some(bosses) = self.bosses() else {
            return Ok(None);
        };
        crate::boss::notices::conversation_of(bosses.store.as_ref(), self, service, o).await
    }

    /// Posts `s`, the card the boss `service` made in its conversation `c`
    /// as `why` leaves it to the person, and says so to the boss.
    pub(crate) async fn carded(
        &self,
        service: &AgentService,
        c: &Conversation,
        s: &Suggestion,
        why: &str,
    ) -> Value {
        self.post_card(service, c, s).await;
        said(&s.id, &s.text, why)
    }

    /// Puts `s` in the DM of `c`'s person with `service`, unless its row is
    /// there already: what needs them, never a notice. One the person's
    /// cadence holds, or not posted, is left to the next look.
    pub(crate) async fn post_card(&self, service: &AgentService, c: &Conversation, s: &Suggestion) {
        let row = card_row(c.id, &s.id);
        if self.card_held(service)
            || has_row(service.sessions.as_ref(), DESK_CHANNEL, &c.key.person, row)
        {
            return;
        }
        let extras = Extras {
            suggestions: vec![MentionedSuggestion {
                id: s.id.clone(),
                text: s.text.clone(),
                state: s.state,
            }],
            ..Default::default()
        };
        let delivery = crate::desk_surface::Delivery::card(DeskCard {
            id: s.id.clone(),
            text: s.text.clone(),
        });
        if let Err(e) = self
            .deliver_with_extras_as(service, &c.key.person, delivery, &extras, row)
            .await
        {
            tracing::warn!(card = %s.id, error = %format!("{e:#}"), "a boss's card wasn't put before the person: the next look posts it");
        }
    }

    /// Whether the person's cadence holds what needs them from `service`
    /// now: their quiet hours, or what waits for the roundup.
    fn card_held(&self, service: &AgentService) -> bool {
        self.overseer_named(service.agent_id.as_str())
            .is_some_and(|(_, o)| {
                workforce_desk::update_cadence::held_until(
                    &o.updates.cadence,
                    Utc::now(),
                    &self.desk.timezone(),
                )
                .is_some()
            })
    }

    /// Posts each open card a conversation boss made in its conversation
    /// that isn't in the DM a minute on: its post failed, the person's
    /// cadence held it, or a restart cut it short.
    pub(in crate::desk_crew) async fn post_unshown_cards(&self) {
        let now = Utc::now();
        for (service, o) in self.conversing() {
            let agent = service.agent_id.as_str();
            let c = match self.conversation_with(&service, &o).await {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(e) => {
                    tracing::info!(agent, error = %format!("{e:#}"), "a boss's conversation couldn't be read to post its cards left out");
                    continue;
                }
            };
            let made = match self
                .desk
                .store()
                .suggestions_since(agent, now - UNSHOWN_KEPT)
                .await
            {
                Ok(made) => made,
                Err(e) => {
                    tracing::info!(agent, error = %e, "a boss's cards couldn't be read to post those left out");
                    continue;
                }
            };
            for s in made.iter().filter(|s| {
                s.state == SuggestionState::Open
                    && s.at <= now - UNSHOWN_AFTER
                    && made_in(s) == Some(MadeIn::Conversation(c.id))
            }) {
                self.post_card(&service, &c, s).await;
            }
        }
    }
}
