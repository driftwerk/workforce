//! What each agent knows of the work ([`crate::knows`]): the work as a rule
//! reads it now, and the person's changes to a rule, which say what the
//! agent holds that the new rule no longer covers.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::{Desk, DeskError};
use crate::crew;
use crate::floor::{Answer, DecideRef, Need, NeedKind, Place, Who};
use crate::knows::{self, BoardFacts, HeldCount, Rule, World};
use crate::knows_store::KeptRule;

fn internal(e: eyre::Report) -> DeskError {
    DeskError::Internal(e)
}

/// A rule as the person's page reads it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleView {
    pub agent: String,
    pub places: Vec<String>,
    pub transcripts: bool,
    pub digest: &'static str,
    pub revision: i64,
    pub changed_at: Option<DateTime<Utc>>,
    /// Whether it may hand the person's boss requests: none until they
    /// say, when it is off and Desk asks them on the Floor the first time
    /// it does.
    pub may_hand: Option<bool>,
}

impl RuleView {
    fn of(agent: &str, kept: Option<KeptRule>) -> Self {
        match kept {
            Some(k) => Self {
                agent: k.agent,
                places: k.rule.texts(),
                transcripts: k.rule.transcripts,
                digest: k.rule.digest.as_str(),
                revision: k.revision,
                changed_at: Some(k.changed_at),
                may_hand: k.may_hand,
            },
            // Nothing set: its own work alone.
            None => Self {
                agent: agent.to_string(),
                places: Vec::new(),
                transcripts: false,
                digest: knows::Digest::Off.as_str(),
                revision: 0,
                changed_at: None,
                may_hand: None,
            },
        }
    }
}

/// A request held for the person's word, as they read it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldRequest {
    pub place: String,
    pub words: String,
    pub asked_at: DateTime<Utc>,
}

/// What the Floor's need, and its Needs you event, whether an agent
/// elsewhere may hand the person's boss requests is kept by, before the
/// agent.
pub const HAND_NEED: &str = "hand:";

/// The Floor's ask whether the agent of `first`, the oldest of the `n`
/// requests it holds, may hand the person's boss requests.
fn hand_need(first: &crate::handed::Handed, n: usize) -> Need {
    let (hub, _) = first.agent.split_once('/').unwrap_or((&first.agent, ""));
    let on = if hub == crate::rooms::LOCAL_HUB {
        "this computer's hub".to_string()
    } else {
        crew::one_line(hub, 64)
    };
    let name = crew::one_line(&first.agent_name, 64);
    let what = match n {
        1 => format!("a request from {}", crew::one_line(&first.place, 32)),
        n => format!("{n} requests"),
    };
    Need {
        why: Some("Yes lets it, and passes on what it held now; No keeps it off, and drops that. You can change this in its settings, under What they see.".into()),
        ..Need::new(
            format!("{HAND_NEED}{}", first.agent),
            NeedKind::Approval,
            Who {
                kind: crew::PartyKind::Desk,
                id: format!("{HAND_NEED}{}", first.agent),
                name: name.clone(),
                engine: None,
            },
            format!("{name} on {on} asked to pass on {what}. May it hand your boss requests?"),
            first.asked_at,
            Place::Elsewhere,
            Answer::Decide {
                at: DecideRef::Hand {
                    agent: first.agent.clone(),
                },
            },
        )
    }
}

/// What a change of rule did: the rule now, and what the agent holds that
/// it no longer covers, for the person to delete or keep. Nothing more of
/// that is shared meanwhile: the rule now leaves it out.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleChanged {
    pub rule: RuleView,
    pub held_outside: HeldCount,
}

impl Desk {
    /// The work as a rule reads it now: the sidebar, each board and the
    /// sessions its tickets are assigned to, each grid's panes, and who
    /// runs which session.
    pub async fn knows_world(&self) -> Result<World, DeskError> {
        let store = self.store();
        let assigned = store.knows_assigned().await.map_err(internal)?;
        let mut by_board: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for (board, session) in assigned {
            by_board.entry(board).or_default().push(session);
        }
        let boards = store
            .boards()
            .await
            .map_err(internal)?
            .into_iter()
            .map(|b| BoardFacts {
                sessions: by_board.remove(&b.id).unwrap_or_default(),
                id: b.id,
                group: b.group,
            })
            .collect();
        let grids = store
            .list_state("grid.", true)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|l| l.key != "grid.index")
            .filter_map(|l| {
                // By its key, never by what its value says it is.
                let id = l.key.strip_prefix("grid.")?;
                knows::grid_facts(id, l.value.as_ref()?)
            })
            .collect();
        let runs = store
            .charges()
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|c| c.released_at.is_none())
            .map(|c| (c.boss, c.session))
            .collect();
        Ok(World {
            layout: self.layout(),
            boards,
            grids,
            runs,
        })
    }

    /// Every agent's rule that has been set.
    pub async fn knows_rules(&self) -> Result<Vec<RuleView>, DeskError> {
        Ok(self
            .store()
            .knows_rules()
            .await
            .map_err(internal)?
            .into_iter()
            .map(|k| RuleView::of(&k.agent.clone(), Some(k)))
            .collect())
    }

    /// The agent `agent`'s rule: its own work alone until one is set.
    pub async fn knows_rule(&self, agent: &str) -> Result<RuleView, DeskError> {
        let kept = self.store().knows_rule(agent).await.map_err(internal)?;
        Ok(RuleView::of(agent, kept))
    }

    /// Keeps `rule` for `agent`, and whether it may hand the person's boss
    /// requests when `may_hand` says, and says what the agent holds that it
    /// no longer covers.
    pub async fn knows_rule_set(&self, agent: &str, rule: &Rule) -> Result<RuleChanged, DeskError> {
        if !knows::agent_key_ok(agent) {
            return Err(DeskError::Invalid(format!(
                "{agent:?} isn't an agent: say <hub>/<agent>."
            )));
        }
        let kept = self
            .store()
            .knows_rule_put(agent, rule, Utc::now())
            .await
            .map_err(internal)?;
        let held_outside = self.knows_outside(agent, rule).await?.1;
        Ok(RuleChanged {
            rule: RuleView::of(agent, Some(kept)),
            held_outside,
        })
    }

    /// Whether linked `agent` may hand the person's boss requests now, as
    /// they say (`on`): the rule as it is then.
    pub async fn knows_hand_set(&self, agent: &str, on: bool) -> Result<RuleView, DeskError> {
        if !self.hand_say(agent, on).await.map_err(internal)? {
            return Err(DeskError::NotFound);
        }
        let kept = self.store().knows_rule(agent).await.map_err(internal)?;
        Ok(RuleView::of(agent, kept))
    }

    /// Keeps whether linked `agent` may hand the person's boss requests, as
    /// they say (`on`), and tells every window: false when it isn't linked.
    pub async fn hand_say(&self, agent: &str, on: bool) -> eyre::Result<bool> {
        let kept = self.store().knows_hand_put(agent, on, Utc::now()).await?;
        if kept {
            self.hand_moved(agent);
        }
        Ok(kept)
    }

    /// Tells every window that what the person is asked of `agent` handing
    /// requests changed.
    pub fn hand_moved(&self, agent: &str) {
        self.announce(crate::model::DeskEvent::Setting {
            key: format!("{HAND_NEED}{agent}"),
        });
    }

    /// The requests of `agent` held for the person's word, in their own
    /// words: for them alone, never for a boss.
    pub async fn knows_requests(&self, agent: &str) -> Result<Vec<HeldRequest>, DeskError> {
        let since = Utc::now() - crate::handed::HANDED_LIFE;
        Ok(self
            .store()
            .handed_held(agent)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|h| h.asked_at > since)
            .map(|h| HeldRequest {
                place: h.place,
                words: h.words,
                asked_at: h.asked_at,
            })
            .collect())
    }

    /// Notes in Needs you that agent `h.agent` asked, with `h`, to hand the
    /// person's boss requests before they said whether it may: Desk's
    /// words alone, by the Floor need's id, so it lists while that is open.
    pub fn hand_asked(&self, h: &crate::handed::Handed) {
        let it = crew::Party {
            kind: crew::PartyKind::Desk,
            id: format!("{HAND_NEED}{}", h.agent),
            name: crew::one_line(&h.agent_name, 64),
            engine: None,
            origin: None,
            turn: None,
        };
        let text = format!(
            "{} asked to pass on a request from {}: may it hand your boss requests?",
            it.name,
            crew::one_line(&h.place, 32)
        );
        let id = it.id.clone();
        self.note(crew::Event::new(crew::Kind::NeedsYou, it.clone(), Some(it), text).approval(id));
    }

    /// The Floor's need for each agent elsewhere that asked to hand the
    /// person's boss requests before they said whether it may: Yes lets
    /// it, and passes on what it held; No keeps it off, and drops that.
    /// Desk's own words alone: what it holds is the person's to read in
    /// it ([`Self::knows_requests`]).
    pub async fn hand_needs(&self) -> Vec<Need> {
        let asking = match self
            .store()
            .handed_asking(Utc::now() - crate::handed::HANDED_LIFE)
            .await
        {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reading the requests held for the person failed");
                return Vec::new();
            }
        };
        let mut by_agent: Vec<(crate::handed::Handed, usize)> = Vec::new();
        for h in asking {
            match by_agent
                .iter_mut()
                .find(|(first, _)| first.agent == h.agent)
            {
                Some((_, n)) => *n += 1,
                None => by_agent.push((h, 1)),
            }
        }
        by_agent
            .into_iter()
            .map(|(first, n)| hand_need(&first, n))
            .collect()
    }

    /// What `agent` holds that `rule` doesn't cover now, and its count.
    pub async fn knows_outside(
        &self,
        agent: &str,
        rule: &Rule,
    ) -> Result<(Vec<knows::Held>, HeldCount), DeskError> {
        let held = self.store().knows_held(agent).await.map_err(internal)?;
        let world = self.knows_world().await?;
        let covered = knows::resolve(agent, rule, &world);
        let outside: Vec<knows::Held> = knows::held_outside(&held, rule, &covered)
            .into_iter()
            .cloned()
            .collect();
        let count = knows::count(&outside.iter().collect::<Vec<_>>());
        Ok((outside, count))
    }

    /// The person's choice for what `agent` holds outside its rule now:
    /// delete it (done once the agent's hub has), or keep it. Answers what
    /// the choice covered.
    pub async fn knows_choose(&self, agent: &str, delete: bool) -> Result<HeldCount, DeskError> {
        let rule = self
            .store()
            .knows_rule(agent)
            .await
            .map_err(internal)?
            .map(|k| k.rule)
            .unwrap_or_default();
        let (outside, count) = self.knows_outside(agent, &rule).await?;
        let items: Vec<(String, String)> = outside
            .iter()
            .map(|h| (h.kind.clone(), h.reference.clone()))
            .collect();
        let detail = serde_json::json!({
            "items": count.items,
            "transcripts": count.transcripts,
            "sessions": count.sessions,
        });
        if count.items > 0 {
            self.store()
                .knows_choice(agent, delete, &items, &detail, Utc::now())
                .await
                .map_err(internal)?;
        }
        Ok(count)
    }
}
