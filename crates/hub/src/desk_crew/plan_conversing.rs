//! Desk plans of a boss that runs as one conversation: it makes and keeps
//! them with `crew.plan`, the runner starts their ready tickets as it does
//! a classic boss's, and what a classic boss is told in a `[Desk plan]`
//! turn reaches its conversation as a `plan` notice instead. A plan made
//! before its conversation began is the classic boss's, brought onto the
//! work list ([`crate::boss::work::import`]): the runner leaves it, and
//! tells the boss so, until the person approves it, or a change to it,
//! since.

use std::collections::HashSet;

use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::crew::{self, By};
use workforce_desk::plan::{Closing, Plan};
use workforce_desk::PlanDetail;

use super::conversing::in_its_words;
use super::plan::{ended, moved_on, review_next, settled_unmet, stands, Went, UNMET_SUMMARY};
use super::plan_watch::as_left;
use super::tools::Bound;
use super::CrewHub;
use crate::boss::notices::conversation_of;
use crate::boss::store::{Conversation, NewNotice, NoticeKind};

/// The conversing boss's tool for its Desk plans.
pub const TOOL: &str = "crew.plan";

/// A plan of the boss's own whose tickets are all settled while its goal
/// isn't read met, or one Desk leaves to it with nothing left to do,
/// finished with its closing summary: what Desk does itself after a
/// classic boss's turn on it.
pub const FINISH: &str = "crew.plan_finish";

/// What the boss's summary of a plan it finishes says.
pub const FINISH_SUMMARY: &str = "closing summary for the person: what was done, what was dropped and why, and anything left for them, led by “Not read met:” and what the work shows of the goal when it isn't read met.";

pub fn finish_schema() -> Value {
    json!({ "type": "object", "properties": {
        "plan_id": { "type": "string" },
        "summary": { "type": "string", "description": format!("Your {FINISH_SUMMARY}") }
    }, "required": ["plan_id", "summary"] })
}

impl CrewHub {
    /// Whether the runner runs plan `p`: its boss's, classic, or a
    /// conversation's own.
    pub(super) async fn runs_plan(&self, p: &Plan) -> bool {
        self.runs_classic(&p.boss) || self.plan_conversation(p).await.is_some()
    }

    /// The conversation whose own plan `p` is: its boss runs as one, with
    /// the person whose Desk this is, and `p` was made, or approved by the
    /// person (or on their words), since it began.
    async fn plan_conversation(&self, p: &Plan) -> Option<Conversation> {
        self.conversation_of_plan(p).await.filter(|c| {
            p.created_at >= c.created_at || p.approved_at.is_some_and(|at| at >= c.created_at)
        })
    }

    /// Tells running plan `p`'s conversing boss, once, that the runner
    /// leaves `p` to it, and how to have Desk start its tickets: nothing
    /// while its boss has no conversation to tell.
    pub(super) async fn plan_left(&self, p: &Plan) {
        let id = p.id;
        if self.plans_left.lock().contains(&id) {
            return;
        }
        let (Some(bosses), Some(c)) = (self.bosses(), self.conversation_of_plan(p).await) else {
            return;
        };
        self.plans_left.lock().insert(id);
        tracing::info!(plan = %id, "a plan from before its boss's conversation is left to the boss");
        let text = format!(
            "Desk doesn't start the tickets of your plan “{}” (plan_id {id}): it was made before you ran as one conversation, so it is on your work list for you to run, and its tickets start only as you hand them out. To have Desk start them as it does your own plans', it needs the person's go-ahead: propose a change of it with {} (plan_id {id}, why) that waits on them, or end it and propose a plan that takes on its open tickets. Once the person approves, Desk starts its ready tickets for you; a change that applies without them doesn't.",
            crew::one_line(&p.goal, 200),
            super::plan::UPDATE
        );
        let notice = NewNotice {
            conversation: c.id,
            kind: NoticeKind::Plan,
            source: "desk".into(),
            about: Some(format!("plan:{id}")),
            dedupe: left_dedupe(id),
            text: in_its_words(&text).into_owned(),
            at: Utc::now(),
            digest: None,
        };
        let notice = crate::boss::channels::routed(bosses.store.as_ref(), notice).await;
        match bosses.store.record(&notice).await {
            Ok(Some(_)) => bosses.bus.kick(notice.conversation).await,
            Ok(None) => {}
            Err(e) => {
                self.plans_left.lock().remove(&id);
                tracing::warn!(plan = %id, error = %format!("{e:#}"), "a left plan's notice wasn't kept for its boss");
            }
        }
    }

    /// Forgets which plans were said to be left, but those still running.
    pub(super) fn plans_left_keep(&self, running: &HashSet<Uuid>) {
        self.plans_left.lock().retain(|id| running.contains(id));
    }

    /// The conversation plan `p`'s boss runs as, with the person whose Desk
    /// this is.
    async fn conversation_of_plan(&self, p: &Plan) -> Option<Conversation> {
        let bosses = self.bosses()?;
        let (service, o) = self.boss_of_plan(p)?;
        conversation_of(bosses.store.as_ref(), self, &service, &o)
            .await
            .inspect_err(|e| tracing::warn!(plan = %p.id, error = %format!("{e:#}"), "a plan's conversation couldn't be read"))
            .ok()?
    }

    /// Whether plan `p`'s conversing boss was told, at its revision now,
    /// that every ticket is settled with its goal not read met: it is the
    /// boss's to move on. Unread, it is taken as told.
    pub(super) async fn settled_told(&self, p: &Plan) -> bool {
        if self.runs_classic(&p.boss) {
            return false;
        }
        let (Some(bosses), Some(c)) = (self.bosses(), self.conversation_of_plan(p).await) else {
            return false;
        };
        crate::boss::channels::noticed(bosses.store.as_ref(), c.id, &settled_dedupe(p))
            .await
            .inspect_err(|e| tracing::warn!(plan = %p.id, error = %format!("{e:#}"), "whether a settled plan's boss was told wasn't read"))
            .map_or(true, |told| told.is_some())
    }

    /// What plan `detail`'s boss, overseeing as `o` in one conversation, is
    /// told of `lines` and of its `closing`, as a notice.
    /// A plan with nothing left to do is finished by Desk, which tells the
    /// person; one settled with its goal not read met waits for the boss
    /// to add work, ask the person, or finish it. Of one the runner leaves
    /// to its boss ([`Self::plan_left`]), it is told only what became of its
    /// sessions' pull requests: nobody else would be.
    pub(super) async fn plan_noticed(
        &self,
        o: &Oversight,
        detail: &PlanDetail,
        closing: Option<Closing>,
        lines: &[String],
    ) -> Went {
        let p = &detail.summary.plan;
        let id = p.id;
        let own = self.plan_conversation(p).await;
        let landed: Vec<String> = match (&own, closing) {
            (None, None) => {
                let landed = self.lines_landed(id, lines);
                landed.iter().map(|l| as_left(l)).collect()
            }
            _ => Vec::new(),
        };
        let left = !landed.is_empty();
        let (c, lines) = match left {
            false => (own, lines),
            true => (self.conversation_of_plan(p).await, &landed[..]),
        };
        let (Some(bosses), Some(c)) = (self.bosses(), c) else {
            self.closing_over(id);
            return Went::Dropped;
        };
        let moved = || {
            format!(
                "{}\n\nWhere it stands: {}.",
                moved_on(p, lines),
                stands(detail, o)
            )
        };
        let (dedupe, text) = match (closing, settled_unmet(detail)) {
            (Some(Closing::Now), _) => {
                let ended = ended(p);
                if !self.close_plan(p, None, &By::desk(&ended)).await {
                    return Went::Dropped;
                }
                (
                    done_dedupe(id),
                    format!(
                        "Your plan “{}” (plan_id {id}) is finished. {ended} Desk told the person so in your DM: don't tell them again. Keep your work list current, and tell them only what they still need to know of it.",
                        crew::one_line(&p.goal, 200)
                    ),
                )
            }
            (Some(Closing::AfterTurn), Some(unmet)) => (
                settled_dedupe(p),
                format!(
                    "{}\n\n{unmet} If nothing more is to be done for it, finish it with {FINISH} (plan_id {id}), its summary your {UNMET_SUMMARY} Desk posts it in your DM as the plan finishes.",
                    moved()
                ),
            ),
            (Some(Closing::AfterTurn), None) | (None, _) => {
                let goals = self
                    .goals_block(&p.boss)
                    .await
                    .map(|g| format!("\n\n{g}"))
                    .unwrap_or_default();
                (
                    format!("plan:{id}:{}", Uuid::new_v4()),
                    format!("{}\n\n{}{goals}", moved(), review_next(id, o, !left)),
                )
            }
        };
        let notice = NewNotice {
            conversation: c.id,
            kind: NoticeKind::Plan,
            source: "desk".into(),
            about: Some(format!("plan:{id}")),
            dedupe,
            text: in_its_words(&text).into_owned(),
            at: chrono::Utc::now(),
            digest: None,
        };
        let notice = crate::boss::channels::routed(bosses.store.as_ref(), notice).await;
        let kept = bosses.store.record(&notice).await;
        // Nothing waits on a closing turn: the boss's own call, the goal
        // read met, or the person's answer moves a settled plan on.
        self.closing_over(id);
        match kept {
            Ok(Some(_)) => {
                bosses.bus.kick(notice.conversation).await;
                Went::Told
            }
            // It had that notice before, without these lines.
            Ok(None) => Went::Dropped,
            Err(e) => {
                tracing::warn!(plan = %id, error = %format!("{e:#}"), "a plan's notice wasn't kept for its boss");
                Went::Dropped
            }
        }
    }

    /// [`FINISH`], for the boss `b`.
    pub(super) async fn finish_settled(&self, b: &Bound, input: &Value) -> Result<Value, String> {
        let id: Uuid = input["plan_id"]
            .as_str()
            .and_then(|s| s.trim().parse().ok())
            .ok_or("Say which plan, by its plan_id.")?;
        let summary = input["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Give your closing summary for the person, in summary.")?;
        let p = self.own_plan(b, id).await?.summary.plan;
        let closing = self.desk.plan_closing(&p).await.map_err(|e| {
            tracing::warn!(plan = %id, error = %e, "whether a plan is settled wasn't read");
            "Its plan couldn't be read just now; try again in a moment.".to_string()
        })?;
        match closing {
            Some(Closing::AfterTurn) if !self.asked_about(id).await => {}
            Some(Closing::AfterTurn) => {
                return Err("Not finished: your question about it waits on the person. Their answer comes back to you.".into())
            }
            Some(Closing::Now) if !self.runs_plan(&p).await => {}
            Some(Closing::Now) => {
                return Err("Not finished by you: nothing is left of it to do, so Desk finishes it itself and tells the person.".into())
            }
            None => {
                return Err("Not finished: it still has tickets to settle. End it early only on the person's word, with crew.plan_update end.".into())
            }
        }
        let by = self.by_bound(
            b,
            "Every ticket is settled, and nothing more is to be done for it.",
        );
        match self.close_plan(&p, Some(summary), &by).await {
            true => Ok(json!({
                "finished": id.to_string(),
                "note": "Finished: your summary is posted in your DM as its last word, so don't tell the person again."
            })),
            false => Err("Not finished: it changed meanwhile (a ticket reopened, or it finished). Read it again with crew.board (plan_id).".into()),
        }
    }
}

/// What the notice telling plan `p`'s boss it is settled with its goal not
/// read met is known by: once a revision.
pub(super) fn settled_dedupe(p: &Plan) -> String {
    format!("plan_settled:{}:{}", p.id, p.revision)
}

/// What the notice telling plan `id`'s boss that the runner leaves it is
/// known by: once in its conversation.
pub(super) fn left_dedupe(id: Uuid) -> String {
    format!("plan_left:{id}")
}

/// What the notice telling plan `id`'s boss that Desk finished it is known
/// by.
pub(super) fn done_dedupe(id: Uuid) -> String {
    format!("plan_done:{id}")
}
