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
use workforce_common::channels::desk::{DeskCard, DeskPlace, DeskTarget};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Oversight, Runtime};
use workforce_common::session::{Session, SessionStore};
use workforce_desk::boss_outbox::Owed;
use workforce_desk::crew::{Suggestion, SuggestionState};
use workforce_desk::open_item::OpenState;
use workforce_desk::update_store::HeldCard;

use super::super::CrewHub;
use crate::boss::deliver::{card_said, Carded, Delivered, CARD_SHOWN};
use crate::boss::store::Conversation;
use crate::desk_surface::Stamp;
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

/// How the person answers a boss's card in their chat: by its buttons.
const ANSWERED_WITH: &str = "with its Do it and Dismiss buttons";

/// What the boss is told of its card `id`, saying `text`, put before the
/// person as `why` leaves it to them, and what `told` says of where it is.
pub(crate) fn said(id: &str, text: &str, why: &str, told: Option<&str>) -> Value {
    let told = told.map(|t| format!(" {t}")).unwrap_or_default();
    json!({
        "suggested": text,
        "card": id,
        "said": format!(
            "Suggested to the person (card {id}); nothing done yet: {why}.{told} Their accepting or dismissing it comes back to you here."
        ),
    })
}

/// Puts `card` before `c`'s person in `target`, in a row of its own, once
/// however often it is put; weighed as `stamp` when that says how.
pub(crate) async fn put_card(
    service: &AgentService,
    c: &Conversation,
    target: &DeskTarget,
    card: DeskCard,
    stamp: Option<Stamp>,
) -> eyre::Result<()> {
    let row = card_row(c.id, &card.id);
    if has_row(
        service.sessions.as_ref(),
        &target.channel,
        &c.key.person,
        row,
    )? {
        return Ok(());
    }
    let delivery = crate::desk_surface::Delivery {
        stamp,
        ..crate::desk_surface::Delivery::card(card)
    };
    crate::desk_surface::deliver_as(service, &c.key.person, target, delivery, row.to_string())
        .await?;
    Ok(())
}

/// Where a boss's own cards go in its conversation here: the person's DM.
pub(crate) fn dm_target() -> DeskTarget {
    DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false)
}

/// `person`'s conversation on `channel` in `sessions`, with its messages,
/// when it can be read ([`read_conversation`]).
pub(crate) fn conversation_of(
    sessions: &dyn SessionStore,
    channel: &str,
    person: &str,
) -> Option<Session> {
    read_conversation(sessions, channel, person).ok().flatten()
}

/// `person`'s conversation on `channel` in `sessions`, with its messages:
/// a store's head of it may carry none.
fn read_conversation(
    sessions: &dyn SessionStore,
    channel: &str,
    person: &str,
) -> eyre::Result<Option<Session>> {
    match sessions.find(channel, person)? {
        Some(head) => sessions.get(&head.id),
        None => Ok(None),
    }
}

/// Whether `person`'s conversation on `channel` in `sessions` has the row
/// `row`: an error, never a no, when it can't be read.
pub(crate) fn has_row(
    sessions: &dyn SessionStore,
    channel: &str,
    person: &str,
    row: Uuid,
) -> eyre::Result<bool> {
    let row = row.to_string();
    Ok(read_conversation(sessions, channel, person)?
        .is_some_and(|c| c.messages.iter().any(|m| m.id == row)))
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
    /// as `why` leaves it to the person, and says to the boss what it is
    /// and whether it is in their chat.
    pub(crate) async fn carded(
        &self,
        service: &AgentService,
        c: &Conversation,
        s: &Suggestion,
        why: &str,
    ) -> Value {
        let (shown, on_card) = self.card_told(self.post_card(service, c, s).await);
        let mut said = said(&s.id, &s.text, why, Some(shown.as_str()));
        said[CARD_SHOWN] = json!(on_card);
        said
    }

    /// What a boss is told of its card that `posted` says became of, and
    /// whether it is in its chat with the person.
    pub(crate) fn card_told(&self, posted: Option<Delivered>) -> (String, bool) {
        card_said(posted, ANSWERED_WITH, self.desk.timezone())
    }

    /// Puts `s` in the DM of `c`'s person with `service` as their update
    /// settings let it: what needs them, never a notice. One held is
    /// posted by its roundup; one not posted is left to the next look. One
    /// proposing something of a session they muted is there now, to read
    /// and answer, and no more: no roundup brings it. What became of it,
    /// unless it went nowhere.
    pub(crate) async fn post_card(
        &self,
        service: &AgentService,
        c: &Conversation,
        s: &Suggestion,
    ) -> Option<Delivered> {
        let card = DeskCard {
            id: s.id.clone(),
            text: s.text.clone(),
        };
        let row = card_row(c.id, &card.id);
        match has_row(service.sessions.as_ref(), DESK_CHANNEL, &c.key.person, row) {
            Ok(true) => return Some(Delivered::Now),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(card = %s.id, error = %format!("{e:#}"), "whether a boss's card is before the person couldn't be read: the next look posts it");
                return None;
            }
        }
        let (_, o) = self.overseer_named(service.agent_id.as_str())?;
        let store = self.bosses()?.store.clone();
        let carded = Carded::Card { card: card.clone() };
        let target = dm_target();
        if self.suggestion_muted(s) {
            return put_card(service, c, &target, card, Some(Stamp::MUTED))
                .await
                .inspect_err(|e| {
                    tracing::warn!(card = %s.id, error = %format!("{e:#}"), "a card about a muted session wasn't put in the DM: the next look posts it");
                })
                .ok()
                .map(|()| Delivered::Now);
        }
        let posted = crate::boss::deliver::deliver_card(
            store.as_ref(),
            c,
            &o.updates.cadence,
            self.desk.timezone(),
            &carded,
            || put_card(service, c, &target, card, None),
        )
        .await;
        posted
            .inspect_err(|e| {
                tracing::warn!(card = %s.id, error = %format!("{e:#}"), "a boss's card wasn't put before the person: the next look posts it");
            })
            .ok()
    }

    /// Puts `card`, held as `id` for the roundup of the boss `service`'s
    /// conversation `c`, before its person now, once however often asked:
    /// one about an item only while it is open.
    pub(crate) async fn post_held_card(
        &self,
        service: &AgentService,
        c: &Conversation,
        card: &Carded,
        id: Uuid,
    ) -> eyre::Result<()> {
        match card {
            Carded::Posted {
                kind,
                item,
                text,
                extras,
            } => {
                let held = HeldCard {
                    id,
                    boss: c.key.agent.clone(),
                    item_id: *item,
                    text: text.clone(),
                    extras: extras.as_ref().clone(),
                    post_by: Utc::now(),
                };
                self.post_held_as(held, false, *kind)
                    .await
                    .map(drop)
                    .ok_or_else(|| eyre::eyre!("a held card couldn't be put in the DM"))
            }
            Carded::Card { card } => put_card(service, c, &dm_target(), card.clone(), None).await,
        }
    }

    /// Settles what conversation `c` holds of the card `about`: the person
    /// answered it, so no roundup says it.
    pub(crate) async fn settle_held(&self, c: Uuid, about: &str) {
        let Some(bosses) = self.bosses() else {
            return;
        };
        if let Err(e) = bosses.store.settle_held(c, about).await {
            tracing::info!(conversation = %c, about, error = %format!("{e:#}"), "what was held of an answered card wasn't settled: its roundup leaves it out when it looks");
        }
    }

    /// Whether what `about` names still needs the person: an item not yet
    /// closed, a card not yet answered, directives still asked, a plan
    /// still at the revision it showed, and whatever can't be told.
    pub(crate) async fn still_needs(&self, about: &str) -> bool {
        let store = self.desk.store();
        let needed = match about.split_once(':') {
            Some(("item", id)) => match id.parse() {
                Ok(id) => store
                    .open_item(id)
                    .await
                    .map(|i| i.is_some_and(|i| i.state != OpenState::Closed)),
                Err(_) => Ok(true),
            },
            Some(("card", id)) => store
                .suggestion(id)
                .await
                .map(|s| s.is_none_or(|s| s.state == SuggestionState::Open)),
            Some(("directives", scope)) => self.directives_asked(scope).await,
            Some(("plan", plan)) => match plan.split(':').collect::<Vec<_>>()[..] {
                [id, revision, _] => match (id.parse(), revision.parse::<i32>()) {
                    (Ok(id), Ok(revision)) => store
                        .plan(id)
                        .await
                        .map(|p| p.is_some_and(|p| p.revision == revision)),
                    _ => Ok(true),
                },
                _ => Ok(true),
            },
            _ => Ok(true),
        };
        needed.unwrap_or_else(|e| {
            tracing::info!(about, error = %format!("{e:#}"), "what a held card is about couldn't be read: it is kept");
            true
        })
    }

    /// Withdraws `s`, a card that never reached the person: never left
    /// open.
    pub(crate) async fn withdraw_card(&self, s: Suggestion) {
        let withdrawn = Suggestion {
            state: SuggestionState::Dismissed,
            ..s
        };
        if let Err(e) = self.desk.store().put_suggestion(&withdrawn).await {
            tracing::warn!(card = %withdrawn.id, error = %e, "a card that never reached the person wasn't withdrawn");
        }
    }

    /// Withdraws each card among `dropped`, let go unsent or refused, that
    /// is still open: its boss's hub never put it before the person.
    pub(crate) async fn withdraw_dropped(&self, dropped: &[Owed]) {
        for id in dropped.iter().filter_map(Owed::card) {
            match self.desk.store().suggestion(id).await {
                Ok(Some(s)) if s.state == SuggestionState::Open => self.withdraw_card(s).await,
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(card = id, error = %e, "a card its boss's hub never showed wasn't read to withdraw it")
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::session_postgres::PostgresSessionStore;

    /// Postgres's head of a conversation carries none of its messages, so
    /// whether a card's row is in it is read from the whole conversation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_card_row_is_read_from_the_conversations_messages_on_postgres() {
        workforce_postgres::test_support::with_test_pool(
            PostgresSessionStore::build_pool,
            |pool| async move {
                let rows = pool.clone();
                let store = PostgresSessionStore::with_pool(pool, "desk")
                    .await
                    .expect("store");
                let sessions: &dyn SessionStore = store.as_ref();
                let mut dm = sessions
                    .get_or_create(DESK_CHANNEL, "the-person", "desk")
                    .unwrap();
                let row = card_row(Uuid::new_v4(), "card-1");
                dm.add_assistant_message_with_id(row.to_string(), "Suggested: start the fixes", 4);
                sessions.save(&dm).unwrap();
                assert!(
                    sessions
                        .find(DESK_CHANNEL, "the-person")
                        .unwrap()
                        .unwrap()
                        .messages
                        .is_empty(),
                    "its head carries none"
                );
                assert!(has_row(sessions, DESK_CHANNEL, "the-person", row).unwrap());
                let other = card_row(Uuid::new_v4(), "card-2");
                assert!(!has_row(sessions, DESK_CHANNEL, "the-person", other).unwrap());

                let client = rows.get().await.unwrap();
                client
                    .execute("ALTER TABLE sessions RENAME TO sessions_away", &[])
                    .await
                    .unwrap();
                assert!(
                    has_row(sessions, DESK_CHANNEL, "the-person", row).is_err(),
                    "unread, it is never said not to be there"
                );
            },
        )
        .await;
    }
}
