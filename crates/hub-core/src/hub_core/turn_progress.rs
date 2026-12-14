//! What a live Desk turn has done and is doing, folded from its progress
//! events in order: the card Desk shows for it ([`TurnProgress`]).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use workforce_agent::runner::{ProgressEvent, SessionEvent};
use workforce_common::cost::{CostTracker, TokenCounts};
use workforce_core::desk::{
    PlanItem, PlanState, SessionAction, SessionFeed, TurnProgress, TurnStep, TurnUsage,
};

/// The most steps a card names; the ones before are counted.
pub const STEPS_SHOWN: usize = 8;
/// The most of a session's actions a card carries.
pub const ACTIONS_SHOWN: usize = 12;
/// The most items of a plan a card carries.
pub const PLAN_SHOWN: usize = 30;
/// The most characters a step's detail, an action or a plan item keeps.
pub const TEXT_CHARS: usize = 160;

#[derive(Debug, Clone)]
struct Step {
    tool: String,
    detail: String,
    round: u32,
    started: Instant,
    ended: Option<(u64, bool)>,
}

#[derive(Debug, Clone)]
struct Action {
    id: String,
    text: String,
    at: Instant,
    ended: Option<(Instant, bool)>,
}

#[derive(Debug, Clone)]
struct Session {
    actions: VecDeque<Action>,
    total: u32,
    heard: Instant,
}

#[derive(Debug, Clone)]
struct Planned {
    label: String,
    state: PlanState,
    since: Option<Instant>,
    until: Option<Instant>,
}

/// The card's fold. Pure over the times it is handed, so it is tested
/// without a clock.
#[derive(Clone)]
pub struct ProgressFold {
    steps: VecDeque<Step>,
    earlier: u32,
    earlier_ms: u64,
    session: Option<Session>,
    plan: Vec<Planned>,
    resumes_at: Option<Instant>,
    tokens: Option<TokenTally>,
    budget_left: Option<f64>,
    heard: Instant,
    pricing: Option<Arc<CostTracker>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TokenTally {
    input: u64,
    output: u64,
    cost: f64,
    metered: f64,
    plan_paid: bool,
}

impl ProgressFold {
    pub fn new(now: Instant) -> Self {
        Self {
            steps: VecDeque::new(),
            earlier: 0,
            earlier_ms: 0,
            session: None,
            plan: Vec::new(),
            resumes_at: None,
            tokens: None,
            budget_left: None,
            heard: now,
            pricing: None,
        }
    }

    /// Prices what the turn's model calls spend at `pricing`'s rates.
    pub fn priced(self, pricing: Option<Arc<CostTracker>>) -> Self {
        Self { pricing, ..self }
    }

    /// Folds `event` in at `now`; whether the card changed. A check-in is
    /// the turn's own heartbeat, not something it did, and a streamed delta
    /// shows as it is written, so neither changes it.
    pub fn observe(&mut self, event: &ProgressEvent, now: Instant) -> bool {
        match event {
            ProgressEvent::LlmCall { .. } => {
                self.resumes_at = None;
                self.heard(now)
            }
            ProgressEvent::ToolStart {
                name,
                round,
                detail,
            } => {
                self.start(name, *round, detail, now);
                self.heard(now)
            }
            ProgressEvent::ToolEnd {
                name,
                success,
                duration_ms,
                round,
            } => {
                if let Some(step) = self
                    .steps
                    .iter_mut()
                    .find(|s| s.ended.is_none() && s.tool == *name && s.round == *round)
                {
                    step.ended = Some((*duration_ms, *success));
                }
                self.heard(now)
            }
            ProgressEvent::SubActivity { .. } => {
                if let Some(session) = self.session.as_mut() {
                    session.heard = now;
                }
                self.heard(now)
            }
            ProgressEvent::Session(event) => {
                self.session_event(event, now);
                self.heard(now)
            }
            ProgressEvent::RateLimited { wait_secs, .. } => {
                self.resumes_at = Some(now + Duration::from_secs(*wait_secs));
                self.heard(now)
            }
            ProgressEvent::Usage {
                model,
                tokens,
                plan,
            } => {
                let cost = self
                    .pricing
                    .as_ref()
                    .map_or(0.0, |pricing| price(pricing, model, tokens));
                let tally = self.tokens.unwrap_or_default();
                self.tokens = Some(TokenTally {
                    input: tally.input + tokens.input + tokens.cache_creation + tokens.cache_read,
                    output: tally.output + tokens.output,
                    cost: tally.cost + cost,
                    metered: tally.metered + if *plan { 0.0 } else { cost },
                    plan_paid: tally.plan_paid || *plan,
                });
                true
            }
            ProgressEvent::Budget { left_usd } => {
                self.budget_left = Some(*left_usd);
                true
            }
            ProgressEvent::StreamStart
            | ProgressEvent::StreamEnd
            | ProgressEvent::CompactStart
            | ProgressEvent::CompactEnd
            | ProgressEvent::SlowModelFailover { .. }
            | ProgressEvent::SlowModelRetry { .. }
            | ProgressEvent::ApprovalRequired { .. } => self.heard(now),
            ProgressEvent::Thinking
            | ProgressEvent::StreamDelta { .. }
            | ProgressEvent::StreamDiscard { .. }
            | ProgressEvent::Speech { .. }
            | ProgressEvent::Response { .. }
            | ProgressEvent::InjectedMessage { .. }
            | ProgressEvent::ApprovalResolved { .. }
            | ProgressEvent::File(_) => {
                self.heard = now;
                false
            }
            ProgressEvent::CheckIn { .. }
            | ProgressEvent::AnswerSettled
            | ProgressEvent::Done { .. }
            | ProgressEvent::OutsideContent { .. }
            | ProgressEvent::ContextUpdate { .. }
            | ProgressEvent::SecretConsumed { .. }
            | ProgressEvent::ConnectRequired { .. }
            | ProgressEvent::Snapshot(_)
            | ProgressEvent::Progress(_) => false,
        }
    }

    fn heard(&mut self, now: Instant) -> bool {
        self.heard = now;
        true
    }

    /// A new step: the session a finished step drove is over, and the
    /// oldest finished steps past what a card names are counted instead.
    fn start(&mut self, tool: &str, round: u32, detail: &str, now: Instant) {
        if self.steps.iter().all(|s| s.ended.is_some()) {
            self.session = None;
        }
        self.steps.push_back(Step {
            tool: tool.to_string(),
            detail: shown(detail),
            round,
            started: now,
            ended: None,
        });
        while self.steps.len() > STEPS_SHOWN {
            let Some(at) = self.steps.iter().position(|s| s.ended.is_some()) else {
                break;
            };
            if let Some(Step {
                ended: Some((took, _)),
                ..
            }) = self.steps.remove(at)
            {
                self.earlier += 1;
                self.earlier_ms += took;
            }
        }
    }

    fn session_event(&mut self, event: &SessionEvent, now: Instant) {
        let session = self.session.get_or_insert_with(|| Session {
            actions: VecDeque::new(),
            total: 0,
            heard: now,
        });
        session.heard = now;
        match event {
            SessionEvent::Began { id, action } => {
                session.actions.push_back(Action {
                    id: id.clone(),
                    text: shown(action),
                    at: now,
                    ended: None,
                });
                session.total += 1;
                if session.actions.len() > ACTIONS_SHOWN {
                    session.actions.pop_front();
                }
            }
            SessionEvent::Ended { id, ok } => {
                if let Some(action) = session
                    .actions
                    .iter_mut()
                    .rev()
                    .find(|a| a.id == *id && a.ended.is_none())
                {
                    action.ended = Some((now, *ok));
                }
            }
            SessionEvent::Planned(items) => {
                self.plan = items
                    .iter()
                    .take(PLAN_SHOWN)
                    .map(|(label, state)| {
                        let label = shown(label);
                        let was = self.plan.iter().find(|p| p.label == label);
                        let since = was
                            .and_then(|p| p.since)
                            .or((*state == PlanState::Active).then_some(now));
                        let until = (*state == PlanState::Done)
                            .then(|| was.and_then(|p| p.until).unwrap_or(now));
                        Planned {
                            label,
                            state: *state,
                            since,
                            until,
                        }
                    })
                    .collect();
            }
        }
    }

    /// The card as it stands at `now`.
    pub fn progress(&self, now: Instant) -> TurnProgress {
        TurnProgress {
            steps: self
                .steps
                .iter()
                .map(|s| TurnStep {
                    tool: s.tool.clone(),
                    detail: s.detail.clone(),
                    age_ms: ms(now, s.started),
                    took_ms: s.ended.map(|(took, _)| took),
                    ok: s.ended.map(|(_, ok)| ok),
                })
                .collect(),
            earlier: self.earlier,
            earlier_ms: self.earlier_ms,
            session: self.session.as_ref().map(|session| SessionFeed {
                actions: session
                    .actions
                    .iter()
                    .map(|a| SessionAction {
                        text: a.text.clone(),
                        age_ms: ms(now, a.at),
                        took_ms: a.ended.map(|(at, _)| ms(at, a.at)),
                        ok: a.ended.map(|(_, ok)| ok),
                    })
                    .collect(),
                total: session.total,
                quiet_ms: ms(now, session.heard),
            }),
            plan: self
                .plan
                .iter()
                .map(|p| PlanItem {
                    label: p.label.clone(),
                    state: p.state,
                    took_ms: p.since.map(|since| ms(p.until.unwrap_or(now), since)),
                })
                .collect(),
            resumes_in_ms: self.resumes_at.filter(|at| *at > now).map(|at| ms(at, now)),
            usage: self.tokens.map(|t| TurnUsage {
                input_tokens: t.input,
                output_tokens: t.output,
                cost_usd: (self.pricing.is_some() && !t.plan_paid).then_some(t.cost),
            }),
            budget_left_usd: self
                .budget_left
                .map(|left| (left - self.tokens.map_or(0.0, |t| t.metered)).max(0.0)),
            quiet_ms: ms(now, self.heard),
        }
    }
}

fn price(pricing: &CostTracker, model: &str, tokens: &TokenCounts) -> f64 {
    pricing.calculate_cost(
        model,
        tokens.input,
        tokens.output,
        tokens.cache_creation,
        tokens.cache_read,
    )
}

/// Milliseconds from `then` to `now`, none when `then` is later.
fn ms(now: Instant, then: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(then).as_millis()).unwrap_or(u64::MAX)
}

/// `text` as a card may show it: secret markers as their previews, any
/// credential redacted, on one line and clipped.
fn shown(text: &str) -> String {
    let rendered = workforce_common::secret_marker::render_markers_as_preview(text);
    let safe = if workforce_common::security_scanner::contains_credentials(&rendered) {
        workforce_common::security_scanner::redact_credentials(&rendered)
    } else {
        rendered
    };
    let line = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(TEXT_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, round: u32, detail: &str) -> ProgressEvent {
        ProgressEvent::ToolStart {
            name: name.into(),
            round,
            detail: detail.into(),
        }
    }

    fn ended(name: &str, round: u32, duration_ms: u64, success: bool) -> ProgressEvent {
        ProgressEvent::ToolEnd {
            name: name.into(),
            success,
            duration_ms,
            round,
        }
    }

    fn began(id: &str, action: &str) -> ProgressEvent {
        ProgressEvent::Session(SessionEvent::Began {
            id: id.into(),
            action: action.into(),
        })
    }

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    #[test]
    fn steps_carry_their_age_and_what_they_took_and_concurrent_ends_find_their_own() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        assert!(fold.observe(&tool("web.search", 1, "tower bridge"), t0));
        assert!(fold.observe(&tool("web.fetch", 1, ""), at(t0, 1)));
        assert!(fold.observe(&ended("web.fetch", 1, 2_000, false), at(t0, 3)));
        let card = fold.progress(at(t0, 10));
        assert_eq!(
            card.steps,
            vec![
                TurnStep {
                    tool: "web.search".into(),
                    detail: "tower bridge".into(),
                    age_ms: 10_000,
                    took_ms: None,
                    ok: None,
                },
                TurnStep {
                    tool: "web.fetch".into(),
                    detail: String::new(),
                    age_ms: 9_000,
                    took_ms: Some(2_000),
                    ok: Some(false),
                },
            ]
        );
        assert_eq!(card.quiet_ms, 7_000);
    }

    #[test]
    fn finished_steps_past_what_a_card_names_are_counted_and_a_running_one_is_kept() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        fold.observe(&tool("coding.claude", 1, ""), t0);
        for round in 2..=(STEPS_SHOWN as u32 + 2) {
            fold.observe(&tool("files.read", round, ""), t0);
            fold.observe(&ended("files.read", round, 1_000, true), t0);
        }
        let card = fold.progress(t0);
        assert_eq!(card.steps.len(), STEPS_SHOWN);
        assert_eq!(card.steps[0].tool, "coding.claude");
        assert_eq!(card.earlier, 2);
        assert_eq!(card.earlier_ms, 2_000);
    }

    #[test]
    fn a_session_feeds_its_actions_with_their_times_until_a_new_step_starts() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        fold.observe(&tool("coding.claude", 1, "build it"), t0);
        fold.observe(&began("a", "Edited src/app.ts (+84 −3)"), at(t0, 2));
        fold.observe(&began("b", "Ran npm test"), at(t0, 3));
        fold.observe(
            &ProgressEvent::Session(SessionEvent::Ended {
                id: "b".into(),
                ok: true,
            }),
            at(t0, 12),
        );
        let feed = fold.progress(at(t0, 20)).session.unwrap();
        assert_eq!(feed.total, 2);
        assert_eq!(feed.quiet_ms, 8_000);
        assert_eq!(
            feed.actions[1],
            SessionAction {
                text: "Ran npm test".into(),
                age_ms: 17_000,
                took_ms: Some(9_000),
                ok: Some(true),
            }
        );
        assert_eq!(feed.actions[0].took_ms, None);
        fold.observe(&ended("coding.claude", 1, 20_000, true), at(t0, 20));
        assert!(fold.progress(at(t0, 20)).session.is_some());
        fold.observe(&tool("files.write", 2, ""), at(t0, 21));
        assert!(fold.progress(at(t0, 21)).session.is_none());
    }

    #[test]
    fn a_session_keeps_its_latest_actions_and_counts_them_all() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        for i in 0..(ACTIONS_SHOWN + 3) {
            fold.observe(&began(&i.to_string(), &format!("Ran step {i}")), t0);
        }
        let feed = fold.progress(t0).session.unwrap();
        assert_eq!(feed.actions.len(), ACTIONS_SHOWN);
        assert_eq!(feed.actions[0].text, "Ran step 3");
        assert_eq!(feed.total as usize, ACTIONS_SHOWN + 3);
    }

    #[test]
    fn a_plan_keeps_the_time_on_each_item_across_updates() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        let plan = |states: [PlanState; 2]| {
            ProgressEvent::Session(SessionEvent::Planned(vec![
                ("Gather images".into(), states[0]),
                ("Write the story".into(), states[1]),
            ]))
        };
        fold.observe(&plan([PlanState::Active, PlanState::Todo]), t0);
        fold.observe(&plan([PlanState::Done, PlanState::Active]), at(t0, 130));
        let card = fold.progress(at(t0, 160));
        assert_eq!(
            card.plan,
            vec![
                PlanItem {
                    label: "Gather images".into(),
                    state: PlanState::Done,
                    took_ms: Some(130_000),
                },
                PlanItem {
                    label: "Write the story".into(),
                    state: PlanState::Active,
                    took_ms: Some(30_000),
                },
            ]
        );
        fold.observe(&plan([PlanState::Done, PlanState::Done]), at(t0, 200));
        assert_eq!(
            fold.progress(at(t0, 900)).plan[0].took_ms,
            Some(130_000),
            "a done item's time stops"
        );
    }

    #[test]
    fn a_rate_limit_says_when_it_resumes_until_the_model_is_called_again() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        fold.observe(
            &ProgressEvent::RateLimited {
                wait_secs: 180,
                attempt: 1,
            },
            t0,
        );
        assert_eq!(fold.progress(at(t0, 30)).resumes_in_ms, Some(150_000));
        assert_eq!(fold.progress(at(t0, 200)).resumes_in_ms, None);
        fold.observe(&ProgressEvent::LlmCall { round: 2 }, at(t0, 40));
        assert_eq!(fold.progress(at(t0, 41)).resumes_in_ms, None);
    }

    #[test]
    fn usage_adds_up_and_is_priced_unless_a_plan_paid() {
        let t0 = Instant::now();
        let usage = |plan| ProgressEvent::Usage {
            model: "unpriced-model".into(),
            tokens: TokenCounts {
                input: 1_000_000,
                output: 0,
                cache_creation: 0,
                cache_read: 0,
            },
            plan,
        };
        let mut unpriced = ProgressFold::new(t0);
        assert!(unpriced.observe(&usage(false), t0));
        assert_eq!(
            unpriced.progress(t0).usage,
            Some(TurnUsage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cost_usd: None,
            })
        );
        let mut priced = ProgressFold::new(t0).priced(Some(Arc::new(CostTracker::new())));
        priced.observe(&usage(false), t0);
        priced.observe(&usage(false), t0);
        let spent = priced.progress(t0).usage.unwrap();
        assert_eq!(spent.input_tokens, 2_000_000);
        assert!(spent.cost_usd.is_some_and(|c| c > 0.0));
        priced.observe(&usage(true), t0);
        assert_eq!(priced.progress(t0).usage.unwrap().cost_usd, None);
    }

    #[test]
    fn the_budget_left_falls_by_what_the_turn_spends_on_money_alone_and_stops_at_nothing() {
        let t0 = Instant::now();
        let usage = |plan| ProgressEvent::Usage {
            model: "unpriced-model".into(),
            tokens: TokenCounts {
                input: 1_000_000,
                output: 0,
                cache_creation: 0,
                cache_read: 0,
            },
            plan,
        };
        let mut fold = ProgressFold::new(t0).priced(Some(Arc::new(CostTracker::new())));
        assert_eq!(fold.progress(t0).budget_left_usd, None);
        assert!(fold.observe(&ProgressEvent::Budget { left_usd: 1_000.0 }, t0));
        assert_eq!(fold.progress(t0).budget_left_usd, Some(1_000.0));
        fold.observe(&usage(false), t0);
        let spent = fold.progress(t0).usage.unwrap().cost_usd.unwrap();
        assert!(spent > 0.0);
        assert_eq!(fold.progress(t0).budget_left_usd, Some(1_000.0 - spent));
        fold.observe(&usage(true), t0);
        assert_eq!(
            fold.progress(t0).budget_left_usd,
            Some(1_000.0 - spent),
            "a plan's calls are no money"
        );
        let mut short = ProgressFold::new(t0).priced(Some(Arc::new(CostTracker::new())));
        short.observe(
            &ProgressEvent::Budget {
                left_usd: spent / 2.0,
            },
            t0,
        );
        short.observe(&usage(false), t0);
        assert_eq!(short.progress(t0).budget_left_usd, Some(0.0));
    }

    #[test]
    fn a_check_in_and_a_delta_change_nothing_shown_and_a_check_in_is_not_activity() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        assert!(!fold.observe(
            &ProgressEvent::CheckIn {
                note: "⏳ Still working".into()
            },
            at(t0, 180)
        ));
        assert_eq!(fold.progress(at(t0, 181)).quiet_ms, 181_000);
        assert!(!fold.observe(
            &ProgressEvent::StreamDelta { text: "a".into() },
            at(t0, 182)
        ));
        assert_eq!(fold.progress(at(t0, 182)).quiet_ms, 0);
    }

    #[test]
    fn an_answered_approval_or_a_follow_up_is_activity_that_changes_nothing_shown() {
        let t0 = Instant::now();
        let mut fold = ProgressFold::new(t0);
        assert!(!fold.observe(
            &ProgressEvent::ApprovalResolved {
                request_id: "r1".into()
            },
            at(t0, 200)
        ));
        assert!(!fold.observe(&ProgressEvent::InjectedMessage { count: 1 }, at(t0, 300)));
        assert_eq!(fold.progress(at(t0, 301)).quiet_ms, 1_000);
    }

    #[test]
    fn shown_text_is_one_clipped_line_with_no_credential() {
        assert_eq!(shown("cargo   test\n  --all"), "cargo test --all");
        let long = "x".repeat(TEXT_CHARS + 5);
        assert_eq!(shown(&long).chars().count(), TEXT_CHARS + 1);
        let token = concat!("ghp_01", "23456789abcdefghijABCDEFGHIJ012345");
        let leaked = shown(&format!("curl -H 'Authorization: Bearer {token}'"));
        assert!(!leaked.contains(token), "{leaked}");
    }
}
