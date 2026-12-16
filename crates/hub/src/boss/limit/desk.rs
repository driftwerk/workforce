//! The limits of the bosses on this hub's crew that run as one conversation:
//! each read on the person's own plan and budget, said in their DM, and the
//! go-on card on their Floor.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono_tz::Tz;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::oversight::Oversight;
use workforce_common::work_use::Work;
use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
use workforce_desk::open_item_store::Opened;
use workforce_desk::update_cadence::Saying;

use super::{cards_of, reading_of, Hub, Limits, Reading, GO_ON};
use crate::boss::deliver::{deliver, Delivered, Word};
use crate::boss::slack::{self, Post};
use crate::boss::store::{BossStore, Conversation};
use crate::boss::BossKey;
use crate::desk_crew::CrewHub;
use crate::desk_surface::Delivery;
use crate::serve::AgentService;

/// Why the boss leaves its card to the person, at any level.
const CANT_DECIDE: &str = "Only you can let me go on past a limit.";

/// The crew's side of its conversation bosses' limits.
pub struct DeskHub {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
}

/// Installs the limits of `crew`'s conversation bosses, kept in `store`.
pub fn install(crew: &Arc<CrewHub>, store: Arc<dyn BossStore>) {
    let hub = Arc::new(DeskHub {
        crew: Arc::downgrade(crew),
        store: Arc::clone(&store),
    });
    crew.limit_with(Limits::new(store, hub));
}

impl CrewHub {
    /// What the person is told of their `answer` to `closed`, a go-on card
    /// they settled: none when it is no such card, or not "go on".
    pub(crate) async fn go_on_answer(
        &self,
        closed: &workforce_desk::open_item::OpenItem,
        answer: &str,
    ) -> Option<Result<String, String>> {
        let id = super::go_on_of(&closed.dedupe_key, &closed.options, answer)?;
        let limits = self.conversation_limits()?;
        Some(match limits.go_on(id).await {
            Ok(said) => Ok(said),
            Err(e) => {
                tracing::warn!(conversation = %id, error = %format!("{e:#}"), "the person's go on wasn't kept");
                if let Err(e) = self.desk().store().item_reopen(closed.id).await {
                    tracing::warn!(error = %format!("{e:#}"), "a go-on card whose answer wasn't kept wasn't opened again");
                }
                Err("Desk couldn't let it go on just now. Try again.".into())
            }
        })
    }
}

impl DeskHub {
    /// `c`'s boss, its service and how it oversees, while it runs as one
    /// conversation here.
    fn boss(&self, c: &Conversation) -> Option<(Arc<CrewHub>, Arc<AgentService>, Oversight)> {
        let crew = self.crew.upgrade()?;
        let (service, o) = crew
            .conversing()
            .into_iter()
            .find(|(s, _)| s.agent_id.as_str() == c.key.agent)?;
        Some((crew, service, o))
    }
}

#[async_trait]
impl Hub for DeskHub {
    async fn conversations(&self) -> Vec<Conversation> {
        let Some(crew) = self.crew.upgrade() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (service, o) in crew.conversing() {
            let Some(person) = crew.person(Some(&service)) else {
                continue;
            };
            let key = BossKey::of(service.agent_id.as_str(), person, &o.scope);
            match self.store.find(&key).await {
                Ok(c) => found.extend(c),
                Err(e) => {
                    tracing::warn!(agent = %service.agent_id, error = %format!("{e:#}"), "a boss's conversation wasn't read for its limits")
                }
            }
        }
        found
    }

    async fn reading(&self, c: &Conversation) -> Option<Reading> {
        let (crew, service, _) = self.boss(c)?;
        let payer = c.key.person.parse::<uuid::Uuid>().ok();
        let (login, spent_until) =
            crate::user_config::billed_to(payer, crate::turn_loop::route_plan(&service, None))
                .await;
        Some(reading_of(
            &service.cost_governor,
            c,
            &crate::desk_crew::name_of(&service),
            login.as_ref(),
            spent_until,
            crew.desk().charges_busy(service.agent_id.as_str()),
        ))
    }

    async fn say(&self, c: &Conversation, text: String, event: String) {
        let Some((crew, service, o)) = self.boss(c) else {
            return;
        };
        let word = Word {
            text,
            thread: None,
            saying: Saying::Stopped,
            event,
        };
        let delivered = deliver(
            self.store.as_ref(),
            c,
            &o.updates.cadence,
            crew.desk().timezone(),
            &word,
            |stamp| async {
                crate::desk_surface::deliver(
                    &service,
                    &c.key.person,
                    &crate::boss::person::told_target(None),
                    Delivery::text(DeliveryKind::Notice, &word.text).stamped(stamp),
                )
                .await
                .map(drop)
            },
        )
        .await;
        match delivered {
            Ok(Delivered::Now) => {
                if let Some(Err(why)) = slack::post(&crew, c, Post::Text(&word.text)).await {
                    tracing::warn!(conversation = %c.id, why, "a boss's limit couldn't be said in its Slack thread");
                }
            }
            Ok(Delivered::Held(_) | Delivered::Kept) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's limit couldn't be said in its DM");
            }
        }
    }

    async fn ask_go_on(&self, c: &Conversation, key: String, text: String) {
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        let mut new = NewItem::ask(&c.key.agent, OpenKind::Ask, None, &text);
        new.dedupe_key = key;
        new.options = vec![GO_ON.to_string()];
        new.cant_decide = Some(CANT_DECIDE.into());
        match crew.desk().store().item_open(&new).await {
            Ok(Opened::New(i)) => {
                let delivered = crew
                    .post_item(
                        &c.key.agent,
                        &i,
                        crate::desk_crew::needs_you(&i),
                        Vec::new(),
                    )
                    .await;
                if delivered != Some(Delivered::Now) {
                    return;
                }
                if let Some(Err(why)) = slack::post(&crew, c, Post::Card(&i)).await {
                    tracing::warn!(conversation = %c.id, why, "a boss's go-on card couldn't be put in its Slack thread");
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's go-on card couldn't be put to the person")
            }
        }
    }

    async fn close_go_on(&self, c: &Conversation, why: &str) {
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        if let Err(e) = crew
            .desk()
            .store()
            .item_close_of_boss_key_prefix(&c.key.agent, &cards_of(c.id), ClosedBy::Lapsed, why)
            .await
        {
            tracing::info!(conversation = %c.id, error = %format!("{e:#}"), "a boss's go-on cards weren't closed");
        }
    }

    fn release(&self, c: &Conversation, work: &Work) {
        if let Some((_, service, _)) = self.boss(c) {
            service.cost_governor.plan_guard().release(&work.key);
        }
    }

    fn timezone(&self) -> Tz {
        self.crew
            .upgrade()
            .map_or(chrono_tz::UTC, |crew| crew.desk().timezone())
    }
}
