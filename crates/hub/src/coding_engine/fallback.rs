//! A chain of engines tried in order: the primary, then each fallback entry
//! when the round cannot run, or fails before it did anything, for a reason
//! that entry takes a round over on.

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use workforce_agent::runner::ProgressEvent;
use workforce_common::settings::FallbackTrigger;
use workforce_orchestrator::workflow::instance::EngineAttempt;

use super::failure::refusal_in;
use super::{
    CliRoundResult, CodingEngine, CodingRound, Continuity, ModelChoices, Refusal, RoundContext,
};
use crate::claude_code::{acted_before, headline, is_cancelled, CliHealth, Completion};
use crate::coding_sandbox::CodingSandbox;

/// A chain's final error, carrying the attempts it handed over from before
/// it. It stands in for the error it wraps: the same message in every
/// format and the same causes, so a caller reading the text (cancellation,
/// rate limits, the message a user sees) cannot tell it apart.
#[derive(Debug)]
struct HandedOver {
    attempts: Vec<EngineAttempt>,
    source: eyre::Report,
}

impl std::fmt::Display for HandedOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.source, f)
    }
}

impl std::error::Error for HandedOver {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&*self.source)
    }
}

/// The attempts a chain handed over from before it failed with `error`;
/// empty for an error that came from no chain.
pub fn handed_over(error: &eyre::Report) -> Vec<EngineAttempt> {
    error
        .downcast_ref::<HandedOver>()
        .map(|h| h.attempts.clone())
        .unwrap_or_default()
}

/// What a round that ran spent, under the engine it names or, when it names
/// none, `label`.
pub fn attempt_of(label: &str, r: &CliRoundResult) -> EngineAttempt {
    EngineAttempt {
        engine: if r.engine.is_empty() {
            label.to_string()
        } else {
            r.engine.clone()
        },
        model: r.model.clone(),
        input_tokens: r.input_tokens,
        output_tokens: r.output_tokens,
        cost_usd: r.cost_usd,
        error: None,
    }
}

/// `result` with the attempts handed over before it attached.
pub fn with_handed_over(
    result: Result<CliRoundResult>,
    attempts: Vec<EngineAttempt>,
) -> Result<CliRoundResult> {
    if attempts.is_empty() {
        return result;
    }
    match result {
        Ok(r) => Ok(CliRoundResult {
            handed_over: attempts,
            ..r
        }),
        Err(source) => Err(eyre::Report::new(HandedOver { attempts, source })),
    }
}

/// One entry of a chain: its engine, the model it runs a round on when it
/// names one, what it takes a round over from the entries before it on, and
/// whether it does so only for an agent whose owner lets it go to another
/// provider ([`crate::subscription::may_use_another_provider`]).
pub struct Link {
    pub engine: Arc<dyn CodingEngine>,
    pub model: Option<String>,
    pub on: Vec<FallbackTrigger>,
    pub other_provider: bool,
}

impl Link {
    /// The entry a chain starts with: it takes nothing over.
    pub fn lead(engine: Arc<dyn CodingEngine>) -> Self {
        Self {
            engine,
            model: None,
            on: Vec::new(),
            other_provider: false,
        }
    }
}

pub struct FallbackEngine {
    chain: Vec<Link>,
    allow_metered: bool,
}

/// A chain entry as this round runs it: the engine, the round placed on it,
/// and the model that round resolves to.
struct Entry<'a> {
    engine: &'a dyn CodingEngine,
    round: CodingRound,
    model: Option<String>,
}

/// What a chain knows about an entry before running it.
struct Candidate {
    metered: bool,
    preflight: Result<(), Refusal>,
}

/// The entries a round may try, in order, or why none can run. A primary the
/// caller cannot use now hands over only to an entry that `takes` a round
/// over on why (no login of theirs at all, or one at its limit); the entries
/// that don't are passed over until one can run. When none can, the refusal
/// carries the first entry's trigger.
fn plan(
    candidates: &[Candidate],
    allow_metered: bool,
    takes: impl Fn(usize, FallbackTrigger) -> bool,
) -> Result<Vec<usize>, Refusal> {
    let mut eligible = Vec::new();
    let mut refusals = Vec::new();
    let mut metered_skipped = false;
    let mut lead_refused = None;
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate.metered && !allow_metered {
            metered_skipped = true;
            continue;
        }
        let passed_over = lead_refused
            .filter(|_| eligible.is_empty())
            .is_some_and(|trigger| !takes(index, trigger));
        if passed_over {
            continue;
        }
        match &candidate.preflight {
            Ok(()) => eligible.push(index),
            Err(refusal) => {
                lead_refused = lead_refused.or((index == 0).then_some(refusal.trigger));
                refusals.push(refusal.clone());
            }
        }
    }
    if !eligible.is_empty() {
        return Ok(eligible);
    }
    let mut message = match refusals.as_slice() {
        [] => "No coding engine is available.".to_string(),
        [one] => one.reason.clone(),
        many => format!(
            "No coding engine can run this round: {}",
            many.iter()
                .map(|refusal| refusal.reason.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        ),
    };
    if metered_skipped {
        message.push_str(" Metered fallbacks are off ([coding_session.engine] allow_metered).");
    }
    Err(Refusal {
        reason: message,
        trigger: refusals
            .first()
            .map_or(FallbackTrigger::NoToken, |refusal| refusal.trigger),
    })
}

/// Why a finished attempt should hand over to the next entry, if it should:
/// a spent limit (as the engine that ran it, or any CLI, words one) or a
/// missing or refused sign-in, else a plain failure. A cancelled round hands
/// over to nothing, since the caller asked it to stop, and nor does one that
/// did anything, which must never be run twice.
fn trigger_of(
    engine: &dyn CodingEngine,
    result: &Result<CliRoundResult>,
) -> Option<FallbackTrigger> {
    match result {
        Ok(r) if r.completion == Completion::Failed && !r.acted => Some(
            match engine.limit_reached(&r.text) || engine.limit_reached(&r.notice) {
                true => FallbackTrigger::RateLimited,
                false => refusal_in(
                    &[&r.notice, &r.text, &r.stderr_tail]
                        .map(String::as_str)
                        .join("\n"),
                )
                .unwrap_or(FallbackTrigger::Failure),
            },
        ),
        Ok(_) => None,
        Err(e) if is_cancelled(e) || acted_before(e) => None,
        Err(e) => Some(refusal_in(&format!("{e:#}")).unwrap_or(FallbackTrigger::Failure)),
    }
}

/// Try `attempts` in order, each attempt that fails handing over to the next
/// that `takes` a round over on the trigger it raised, past those that don't;
/// the result of one nothing takes over from stands whatever it is, carrying
/// every attempt it handed over from, what each spent and why it was left.
async fn run_chain<F, Fut>(
    entries: &[Entry<'_>],
    attempts: &[usize],
    takes: impl Fn(usize, FallbackTrigger) -> bool,
    mut attempt: F,
) -> Result<CliRoundResult>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<CliRoundResult>>,
{
    let mut later = attempts.iter().copied();
    let mut index = later.next().expect("a chain has at least one entry");
    let mut handed_over = Vec::new();
    loop {
        let entry = &entries[index];
        let result = attempt(index).await;
        let next = trigger_of(entry.engine, &result)
            .and_then(|trigger| later.find(|&at| takes(at, trigger)).map(|at| (at, trigger)));
        let Some((next, trigger)) = next else {
            return with_handed_over(result, handed_over);
        };
        let handed = handed_over_from(entry, &result);
        warn!(
            entry = index,
            to = next,
            engine = %handed.engine,
            model = handed.model.as_deref().unwrap_or(""),
            ?trigger,
            error = handed.error.as_deref().unwrap_or(""),
            "coding engine handing over to the next in the chain"
        );
        handed_over.push(handed);
        index = next;
    }
}

/// The one entry of a chain of `entries` a round pinned to a recorded job
/// runs on, whatever the chain would choose now; `None` for a round the chain
/// chooses for.
fn pinned_entry(round: &CodingRound, entries: usize) -> Option<Result<usize>> {
    let jobs = round.jobs.as_ref().filter(|jobs| jobs.pinned())?;
    Some(match jobs.engine() < entries {
        true => Ok(jobs.engine()),
        false => Err(eyre::eyre!(
            "the engine this round ran on is no longer configured"
        )),
    })
}

/// The round as the chain's entry at `index` runs it: on that entry's model
/// when it names one, else on the round's when it is the primary or its
/// engine takes that model; under job ids of its own, so one entry never
/// attaches to another's job; and, on an engine other than the `lead`'s, as
/// a thread of its own in the same workspace, since it cannot resume the
/// lead's.
fn placed(round: &CodingRound, index: usize, link: &Link, lead: &str) -> CodingRound {
    CodingRound {
        model: placed_model(round.model.as_deref(), index, link),
        continuity: match round.continuity {
            Continuity::Session { id, .. } if link.engine.label() != lead => {
                Continuity::Session { id, resume: false }
            }
            continuity => continuity,
        },
        jobs: round.jobs.as_ref().map(|jobs| jobs.for_engine(index)),
        ..round.clone()
    }
}

/// The model the chain's entry at `index` runs a round asking for `model` on.
fn placed_model(model: Option<&str>, index: usize, link: &Link) -> Option<String> {
    let accepted = |model: &String| index == 0 || link.engine.model_choices().accepts_model(model);
    link.model
        .clone()
        .or_else(|| model.map(str::to_string).filter(accepted))
}

/// What an attempt the chain moved on from spent, and why it was left. An
/// attempt that errored spent what nobody reported, so it carries no usage.
fn handed_over_from(entry: &Entry<'_>, result: &Result<CliRoundResult>) -> EngineAttempt {
    match result {
        Ok(r) => EngineAttempt {
            error: Some(r.failure_line()),
            ..attempt_of(entry.engine.label(), r)
        },
        Err(e) => EngineAttempt {
            engine: entry.engine.label().to_string(),
            model: entry.model.clone(),
            error: headline(&format!("{e:#}")),
            ..Default::default()
        },
    }
}

impl FallbackEngine {
    /// A chain of `chain`'s entries, the first leading.
    pub fn new(chain: Vec<Link>, allow_metered: bool) -> Self {
        Self {
            chain,
            allow_metered,
        }
    }

    /// Whether the entry at `index` takes a round over on `trigger`, where
    /// the agent `may_cross` to another provider or not.
    fn takes(&self, index: usize, trigger: FallbackTrigger, may_cross: bool) -> bool {
        let link = &self.chain[index];
        link.on.contains(&trigger) && (may_cross || !link.other_provider)
    }

    /// The entries that can take a round now, each asked by `check`.
    fn eligible(
        &self,
        check: impl Fn(usize, &Link) -> Result<(), Refusal>,
    ) -> Result<Vec<usize>, Refusal> {
        let candidates: Vec<Candidate> = self
            .chain
            .iter()
            .enumerate()
            .map(|(index, link)| Candidate {
                metered: link.engine.metered(),
                preflight: check(index, link),
            })
            .collect();
        plan(&candidates, self.allow_metered, |index, trigger| {
            self.takes(index, trigger, false)
        })
    }

    /// The entries that can take a round asking for `model` now, each on the
    /// model it would run it on.
    fn eligible_for(
        &self,
        ctx: &RoundContext<'_>,
        model: Option<&str>,
    ) -> Result<Vec<usize>, Refusal> {
        self.eligible(|index, link| {
            let model = placed_model(model, index, link);
            link.engine.preflight_for(ctx, model.as_deref())
        })
    }
}

#[async_trait]
impl CodingEngine for FallbackEngine {
    fn label(&self) -> &'static str {
        self.chain[0].engine.label()
    }

    fn metered(&self) -> bool {
        self.chain[0].engine.metered()
    }

    fn preflight(&self, ctx: &RoundContext<'_>) -> Result<(), Refusal> {
        self.eligible(|_, link| link.engine.preflight(ctx))
            .map(drop)
    }

    fn preflight_for(&self, ctx: &RoundContext<'_>, model: Option<&str>) -> Result<(), Refusal> {
        self.eligible_for(ctx, model).map(drop)
    }

    fn limit_reached(&self, text: &str) -> bool {
        self.chain
            .iter()
            .any(|link| link.engine.limit_reached(text))
    }

    fn model_choices(&self) -> ModelChoices {
        self.chain[0].engine.model_choices()
    }

    async fn cli_health(&self) -> Option<CliHealth> {
        self.chain[0].engine.cli_health().await
    }

    async fn run(
        &self,
        sandbox: Arc<dyn CodingSandbox>,
        round: &CodingRound,
        ctx: &RoundContext<'_>,
        cancel: Option<CancellationToken>,
        progress: Option<tokio::sync::mpsc::Sender<ProgressEvent>>,
    ) -> Result<CliRoundResult> {
        let attempts = match pinned_entry(round, self.chain.len()) {
            Some(entry) => vec![entry?],
            None => self
                .eligible_for(ctx, round.model.as_deref())
                .map_err(|refusal| eyre::eyre!(refusal.reason))?,
        };
        let may_cross = self.chain.iter().any(|link| link.other_provider)
            && crate::subscription::may_use_another_provider(ctx.service).await;
        let lead = self.label();
        let entries: Vec<Entry<'_>> = self
            .chain
            .iter()
            .enumerate()
            .map(|(index, link)| {
                let placed = placed(round, index, link, lead);
                Entry {
                    engine: link.engine.as_ref(),
                    model: link.engine.model_for(placed.model.as_deref(), ctx),
                    round: placed,
                }
            })
            .collect();
        let entries = &entries;
        run_chain(
            entries,
            &attempts,
            |index, trigger| self.takes(index, trigger, may_cross),
            |index| {
                let sandbox = Arc::clone(&sandbox);
                let cancel = cancel.clone();
                let progress = progress.clone();
                async move {
                    let entry = &entries[index];
                    entry
                        .engine
                        .run(sandbox, &entry.round, ctx, cancel, progress)
                        .await
                }
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::coding_engine::claude_code::claude_limit_reached;
    use crate::subscription::limits::is_rate_limited;

    #[test]
    fn a_pinned_round_runs_on_the_entry_its_job_ran_on_alone() {
        let pinned = |mark: &str| CodingRound {
            jobs: crate::claude_code::RoundJobs::resuming("r1", chrono::Utc::now(), mark),
            ..CodingRound::one_shot(String::new(), Duration::ZERO)
        };
        assert_eq!(pinned_entry(&pinned("r1.1.0"), 2).unwrap().unwrap(), 1);
        assert!(pinned_entry(&pinned("r1.2.0"), 2).unwrap().is_err());
        assert!(pinned_entry(&CodingRound::one_shot(String::new(), Duration::ZERO), 2).is_none());
    }

    fn link(engine: impl CodingEngine + 'static, model: Option<&str>) -> Link {
        Link {
            model: model.map(str::to_string),
            ..Link::lead(Arc::new(engine))
        }
    }

    #[test]
    fn each_entry_runs_the_round_under_job_ids_of_its_own() {
        let round = CodingRound {
            model: Some("opus".into()),
            jobs: Some(crate::claude_code::RoundJobs::new(
                "r1".into(),
                chrono::Utc::now(),
            )),
            ..CodingRound::one_shot(String::new(), Duration::ZERO)
        };
        let first = placed(&round, 0, &link(Claude, None), "claude-code");
        let second = placed(&round, 1, &link(Claude, Some("gpt-5")), "claude-code");
        assert_eq!(first.jobs.unwrap().job().as_str(), "r1.0.0");
        assert_eq!(second.jobs.unwrap().job().as_str(), "r1.1.0");
        assert_eq!(first.model.as_deref(), Some("opus"));
        assert_eq!(second.model.as_deref(), Some("gpt-5"));
        assert!(placed(
            &CodingRound::one_shot(String::new(), Duration::ZERO),
            1,
            &link(Claude, None),
            "claude-code"
        )
        .jobs
        .is_none());
    }

    #[test]
    fn another_engine_starts_a_thread_of_its_own_on_a_model_it_takes() {
        let id = uuid::Uuid::new_v4();
        let resuming = |model: &str| CodingRound {
            model: Some(model.into()),
            continuity: Continuity::Session { id, resume: true },
            ..CodingRound::one_shot(String::new(), Duration::ZERO)
        };
        let lead = placed(&resuming("sol"), 0, &link(Codex, None), "codex");
        assert_eq!(lead.continuity, Continuity::Session { id, resume: true });
        assert_eq!(lead.model.as_deref(), Some("sol"));
        let other = placed(&resuming("sol"), 1, &link(Claude, None), "codex");
        assert_eq!(other.continuity, Continuity::Session { id, resume: false });
        assert_eq!(
            other.model, None,
            "Claude Code is never asked for a Codex model"
        );
        let taken = placed(&resuming("opus"), 1, &link(Claude, None), "codex");
        assert_eq!(taken.model.as_deref(), Some("opus"));
        let same = placed(&resuming("opus"), 1, &link(Claude, None), "claude-code");
        assert_eq!(same.continuity, Continuity::Session { id, resume: true });
    }

    /// An engine labelled as Codex that takes only its own model names.
    struct Codex;

    #[async_trait]
    impl CodingEngine for Codex {
        fn label(&self) -> &'static str {
            "codex"
        }
        fn preflight(&self, _: &RoundContext<'_>) -> Result<(), Refusal> {
            Ok(())
        }
        fn model_choices(&self) -> ModelChoices {
            ModelChoices {
                models: vec!["sol".into()],
                efforts: &[],
                raw_id_prefixes: &["gpt-"],
            }
        }
        async fn run(
            &self,
            _: Arc<dyn CodingSandbox>,
            _: &CodingRound,
            _: &RoundContext<'_>,
            _: Option<CancellationToken>,
            _: Option<tokio::sync::mpsc::Sender<ProgressEvent>>,
        ) -> Result<CliRoundResult> {
            unreachable!()
        }
    }

    /// An engine that knows only Claude's limit messages.
    struct Claude;

    #[async_trait]
    impl CodingEngine for Claude {
        fn label(&self) -> &'static str {
            "claude-code"
        }
        fn preflight(&self, _: &RoundContext<'_>) -> Result<(), Refusal> {
            Ok(())
        }
        fn limit_reached(&self, text: &str) -> bool {
            claude_limit_reached(text)
        }
        fn model_choices(&self) -> ModelChoices {
            crate::coding_engine::claude_code::claude_model_choices()
        }
        async fn run(
            &self,
            _: Arc<dyn CodingSandbox>,
            _: &CodingRound,
            _: &RoundContext<'_>,
            _: Option<CancellationToken>,
            _: Option<tokio::sync::mpsc::Sender<ProgressEvent>>,
        ) -> Result<CliRoundResult> {
            unreachable!()
        }
    }

    fn trigger_of(result: &Result<CliRoundResult>) -> Option<FallbackTrigger> {
        super::trigger_of(&Claude, result)
    }

    async fn run_chain<F, Fut>(
        attempts: &[usize],
        takes: impl Fn(usize, FallbackTrigger) -> bool,
        attempt: F,
    ) -> Result<CliRoundResult>
    where
        F: FnMut(usize) -> Fut,
        Fut: Future<Output = Result<CliRoundResult>>,
    {
        let round = CodingRound {
            model: Some("claude-opus-4-8".into()),
            ..CodingRound::one_shot(String::new(), Duration::ZERO)
        };
        let entries: Vec<Entry<'_>> = (0..3)
            .map(|_| Entry {
                engine: &Claude,
                model: round.model.clone(),
                round: round.clone(),
            })
            .collect();
        super::run_chain(&entries, attempts, takes, attempt).await
    }

    fn ok() -> Candidate {
        Candidate {
            metered: false,
            preflight: Ok(()),
        }
    }

    fn no_token() -> Candidate {
        Candidate {
            metered: false,
            preflight: Err(Refusal::no_token("no token")),
        }
    }

    fn cooling() -> Candidate {
        Candidate {
            metered: false,
            preflight: Err(Refusal {
                reason: "at its usage limit".into(),
                trigger: FallbackTrigger::RateLimited,
            }),
        }
    }

    /// Whether every entry of a chain taking a round over on `triggers` takes
    /// it over on `trigger`.
    fn on(triggers: &[FallbackTrigger]) -> impl Fn(usize, FallbackTrigger) -> bool + '_ {
        move |_, trigger| triggers.contains(&trigger)
    }

    fn metered() -> Candidate {
        Candidate {
            metered: true,
            preflight: Ok(()),
        }
    }

    fn failed(text: &str) -> Result<CliRoundResult> {
        Ok(CliRoundResult {
            text: text.into(),
            completion: Completion::Failed,
            exit_code: 1,
            ..Default::default()
        })
    }

    fn done(engine: &str) -> Result<CliRoundResult> {
        Ok(CliRoundResult {
            engine: engine.into(),
            ..Default::default()
        })
    }

    #[test]
    fn a_plan_keeps_order_skips_metered_when_disallowed_and_names_the_key() {
        let no_token = on(&[FallbackTrigger::NoToken]);
        assert_eq!(
            plan(&[ok(), metered(), ok()], false, &no_token).unwrap(),
            vec![0, 2]
        );
        assert_eq!(
            plan(&[ok(), metered(), ok()], true, &no_token).unwrap(),
            vec![0, 1, 2]
        );
        let err = plan(&[self::no_token(), metered()], false, &no_token).unwrap_err();
        assert!(
            err.reason.contains("no token") && err.reason.contains("allow_metered"),
            "{err}"
        );
        assert_eq!(
            plan(&[self::no_token(), ok()], false, &no_token).unwrap(),
            vec![1]
        );
    }

    #[test]
    fn a_primary_without_a_token_is_final_unless_the_chain_advances_on_it() {
        let err = plan(&[no_token(), ok()], false, on(&[])).unwrap_err();
        assert_eq!(err.reason, "no token");
    }

    #[test]
    fn a_primary_whose_login_cools_falls_back_as_a_limit_does() {
        assert_eq!(
            plan(
                &[cooling(), ok()],
                false,
                on(&[FallbackTrigger::RateLimited])
            )
            .unwrap(),
            vec![1]
        );
        let err = plan(&[cooling(), ok()], false, on(&[FallbackTrigger::NoToken])).unwrap_err();
        assert_eq!(err.trigger, FallbackTrigger::RateLimited);
    }

    #[test]
    fn triggers_follow_the_completion_and_the_limit_messages() {
        assert_eq!(
            trigger_of(&failed(
                "You've reached your Fable limit. Switch to another model to continue."
            )),
            Some(FallbackTrigger::RateLimited)
        );
        assert_eq!(
            trigger_of(&failed("You've hit your weekly limit · resets Sep 18, 9am")),
            Some(FallbackTrigger::RateLimited)
        );
        assert_eq!(
            trigger_of(&failed("API Error: Request rejected (429)")),
            Some(FallbackTrigger::RateLimited)
        );
        assert_eq!(
            trigger_of(&failed("segfault")),
            Some(FallbackTrigger::Failure)
        );
        assert_eq!(
            trigger_of(&Err(eyre::eyre!("spawn failed"))),
            Some(FallbackTrigger::Failure)
        );
        assert_eq!(
            trigger_of(&Err(eyre::eyre!("round cancelled by the caller"))),
            None,
            "a cancelled round hands over to nothing"
        );
        assert_eq!(
            trigger_of(&Err(eyre::eyre!("API Error (429) rate limit"))),
            Some(FallbackTrigger::RateLimited)
        );
        assert_eq!(trigger_of(&done("x")), None);
        for completion in [
            Completion::TurnCap,
            Completion::Timeout,
            Completion::SessionNotFound,
        ] {
            let result = Ok(CliRoundResult {
                completion,
                exit_code: 1,
                ..Default::default()
            });
            assert_eq!(trigger_of(&result), None, "{completion:?} never hands over");
        }
    }

    #[test]
    fn a_limit_or_a_refused_sign_in_anywhere_in_a_failure_is_never_a_plain_failure() {
        let said = |notice: &str, stderr: &str| {
            Ok(CliRoundResult {
                notice: notice.into(),
                stderr_tail: stderr.into(),
                ..failed("exit 1").unwrap()
            })
        };
        assert_eq!(
            trigger_of(&said("You've hit your usage limit. Try again later.", "")),
            Some(FallbackTrigger::RateLimited)
        );
        assert_eq!(
            trigger_of(&said("", "ERROR codex_exec: 401 Unauthorized")),
            Some(FallbackTrigger::NoToken)
        );
        assert_eq!(
            trigger_of(&said("", "ERROR codex_exec: unexpected status 400")),
            Some(FallbackTrigger::Failure)
        );
        assert_eq!(
            trigger_of(&Err(
                eyre::eyre!("API Error (429) rate limit").wrap_err("the round failed")
            )),
            Some(FallbackTrigger::RateLimited),
            "a limit deep in the error's causes is still a limit"
        );
        assert_eq!(
            trigger_of(&Err(eyre::eyre!("Not logged in · Please run /login"))),
            Some(FallbackTrigger::NoToken)
        );
    }

    #[tokio::test]
    async fn the_chain_hands_over_on_allowed_triggers_only() {
        let advances = |_, t: FallbackTrigger| t == FallbackTrigger::RateLimited;
        let scripted = |index: usize| async move {
            match index {
                0 => failed("You've reached your Fable limit."),
                1 => done("opus"),
                _ => unreachable!(),
            }
        };
        let result = run_chain(&[0, 1, 2], advances, scripted).await.unwrap();
        assert_eq!(result.engine, "opus");

        let stays = run_chain(&[0, 1], advances, |index| async move {
            match index {
                0 => failed("segfault"),
                _ => unreachable!("a plain failure does not advance here"),
            }
        })
        .await
        .unwrap();
        assert_eq!(stays.completion, Completion::Failed);

        let last = run_chain(
            &[0, 1],
            |_, _| true,
            |_| async { failed("limit reached your") },
        )
        .await
        .unwrap();
        assert_eq!(
            last.completion,
            Completion::Failed,
            "the last entry's result stands"
        );
    }

    /// A failed attempt that ran on `engine` (empty: the engine did not name
    /// itself) and spent `cost_usd`.
    fn spent(engine: &str, text: &str, cost_usd: f64) -> Result<CliRoundResult> {
        Ok(CliRoundResult {
            engine: engine.into(),
            model: Some("claude-opus-4-8".into()),
            input_tokens: 1_000,
            output_tokens: 50,
            cost_usd,
            ..failed(text).unwrap()
        })
    }

    const FABLE_LIMIT: &str = "You've reached your Fable limit.";

    /// What the chain itemises for an attempt `spent` built and left with `error`.
    fn attempt(engine: &str, cost_usd: f64, error: &str) -> EngineAttempt {
        EngineAttempt {
            engine: engine.into(),
            model: Some("claude-opus-4-8".into()),
            input_tokens: 1_000,
            output_tokens: 50,
            cost_usd,
            error: Some(error.into()),
        }
    }

    #[tokio::test]
    async fn the_chain_itemises_the_attempts_it_handed_over_from() {
        let result = run_chain(
            &[0, 1, 2],
            |_, _| true,
            |index| async move {
                match index {
                    0 => spent("", FABLE_LIMIT, 0.75),
                    1 => spent("codex", "segfault", 0.25),
                    _ => done("claude-code:bedrock"),
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(result.engine, "claude-code:bedrock");
        assert_eq!(
            result.handed_over,
            vec![
                attempt("claude-code", 0.75, FABLE_LIMIT),
                attempt("codex", 0.25, "segfault")
            ]
        );
    }

    #[tokio::test]
    async fn an_attempt_that_errored_is_itemised_with_its_error() {
        let result = run_chain(
            &[0, 1],
            |_, _| true,
            |index| async move {
                match index {
                    0 => Err(eyre::eyre!("output consumer dropped")
                        .wrap_err("secure command runner unavailable")),
                    _ => done("codex"),
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(result.engine, "codex");
        assert_eq!(
            result.handed_over,
            vec![EngineAttempt {
                engine: "claude-code".into(),
                model: Some("claude-opus-4-8".into()),
                error: Some("secure command runner unavailable: output consumer dropped".into()),
                ..Default::default()
            }]
        );
    }

    #[tokio::test]
    async fn an_errored_attempt_keeps_only_the_first_line_and_no_secret() {
        let secret = concat!("ghp_EX", "AMPLE00000000000000000000000000000");
        let handed = run_chain(
            &[0, 1, 2],
            |_, _| true,
            |index| async move {
                match index {
                    0 => Err(eyre::eyre!("boom\nsecond line {secret}")),
                    1 => Err(eyre::eyre!(
                        "{} {secret} {}",
                        "x".repeat(290),
                        "y".repeat(700)
                    )),
                    _ => done("codex"),
                }
            },
        )
        .await
        .unwrap()
        .handed_over;
        assert_eq!(handed[0].error.as_deref(), Some("boom"));
        let clipped = handed[1].error.as_deref().unwrap();
        assert_eq!(clipped.chars().count(), 301);
        assert!(clipped.ends_with('…'));
        assert!(clipped.contains("[REDACTED"), "{clipped}");
        assert!(
            !clipped.contains("ghp_"),
            "a secret the cut falls across is redacted before it: {clipped}"
        );
    }

    #[tokio::test]
    async fn a_final_error_keeps_the_handed_over_attempts_and_its_message() {
        let last_error = || eyre::eyre!("socket closed").wrap_err("API Error (429) rate limit");
        let e = run_chain(
            &[0, 1],
            |_, _| true,
            |index| async move {
                match index {
                    0 => spent("claude-code", "You've reached your Fable limit.", 0.5),
                    _ => Err(last_error()),
                }
            },
        )
        .await
        .err()
        .expect("the chain fails");
        assert_eq!(
            handed_over(&e),
            vec![attempt("claude-code", 0.5, FABLE_LIMIT)]
        );
        let original = last_error();
        assert_eq!(e.to_string(), original.to_string());
        assert_eq!(format!("{e:#}"), format!("{original:#}"));
        assert_eq!(
            e.chain().map(ToString::to_string).collect::<Vec<_>>(),
            original
                .chain()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert!(is_rate_limited(&e.to_string()));
        assert_eq!(
            trigger_of(&Err(e)),
            Some(FallbackTrigger::RateLimited),
            "a wrapped error reads exactly as the one it wraps"
        );

        let cancelled = run_chain(
            &[0, 1],
            |_, _| true,
            |index| async move {
                match index {
                    0 => spent("claude-code", "You've reached your Fable limit.", 0.5),
                    _ => Err(eyre::eyre!("round cancelled by the caller")),
                }
            },
        )
        .await
        .err()
        .expect("the chain fails");
        assert_eq!(cancelled.to_string(), "round cancelled by the caller");
        assert_eq!(handed_over(&cancelled).len(), 1);
        assert_eq!(trigger_of(&Err(cancelled)), None);
    }

    #[tokio::test]
    async fn a_chain_that_stops_early_keeps_what_it_handed_over() {
        let advances = |_, t: FallbackTrigger| t == FallbackTrigger::RateLimited;
        let stopped = run_chain(&[0, 1, 2], advances, |index| async move {
            match index {
                0 => spent("claude-code", "You've reached your Fable limit.", 0.5),
                1 => spent("codex", "segfault", 0.25),
                _ => unreachable!("a plain failure does not advance here"),
            }
        })
        .await
        .unwrap();
        assert_eq!(stopped.engine, "codex");
        assert_eq!(stopped.completion, Completion::Failed);
        assert_eq!(
            stopped.handed_over,
            vec![attempt("claude-code", 0.5, FABLE_LIMIT)]
        );

        let cancelled = run_chain(&[0, 1, 2], advances, |index| async move {
            match index {
                0 => spent("claude-code", "You've reached your Fable limit.", 0.5),
                1 => Err(eyre::eyre!("round cancelled by the caller")),
                _ => unreachable!("a cancelled round hands over to nothing"),
            }
        })
        .await
        .err()
        .expect("the chain fails");
        assert_eq!(cancelled.to_string(), "round cancelled by the caller");
        assert_eq!(handed_over(&cancelled).len(), 1);
    }

    #[tokio::test]
    async fn a_single_attempt_is_untouched() {
        let served = run_chain(&[0], |_, _| true, |_| async { done("claude-code") })
            .await
            .unwrap();
        assert!(served.handed_over.is_empty());

        let e = run_chain(
            &[0],
            |_, _| true,
            |_| async { Err(eyre::eyre!("spawn failed")) },
        )
        .await
        .err()
        .expect("the chain fails");
        assert!(e.downcast_ref::<HandedOver>().is_none());
        assert!(handed_over(&e).is_empty());
        assert_eq!(e.to_string(), "spawn failed");
    }

    #[test]
    fn a_refused_lead_hands_over_only_to_an_entry_that_takes_its_refusal() {
        let third_takes_no_token = |at: usize, t| at == 2 && t == FallbackTrigger::NoToken;
        assert_eq!(
            plan(&[no_token(), ok(), ok()], false, third_takes_no_token).unwrap(),
            vec![2]
        );
        let err = plan(&[no_token(), ok()], false, third_takes_no_token).unwrap_err();
        assert_eq!(err.reason, "no token");
    }

    #[test]
    fn an_error_after_the_cli_acted_never_hands_over() {
        let dropped =
            || eyre::eyre!("output consumer dropped").wrap_err("secure command runner unavailable");
        let acted = crate::claude_code::AfterActing::marked(dropped());
        assert_eq!(format!("{acted:#}"), format!("{:#}", dropped()));
        assert_eq!(trigger_of(&Err(acted)), None);
        assert_eq!(trigger_of(&Err(dropped())), Some(FallbackTrigger::Failure));
    }

    #[test]
    fn a_failed_round_that_acted_never_hands_over() {
        let acted = |text: &str| {
            Ok(CliRoundResult {
                acted: true,
                ..failed(text).unwrap()
            })
        };
        assert_eq!(trigger_of(&acted("segfault")), None);
        assert_eq!(trigger_of(&acted(FABLE_LIMIT)), None);
    }

    #[tokio::test]
    async fn a_round_that_failed_at_start_runs_on_the_next_engine() {
        let failure = on(&[FallbackTrigger::Failure]);
        let served = run_chain(&[0, 1], &failure, |index| async move {
            match index {
                0 => spent("codex", "exit 1", 0.0),
                _ => done("claude-code"),
            }
        })
        .await
        .unwrap();
        assert_eq!(served.engine, "claude-code");
        assert_eq!(served.handed_over.len(), 1);
        assert_eq!(served.handed_over[0].engine, "codex");
    }

    #[tokio::test]
    async fn a_round_that_did_work_before_failing_is_not_run_again() {
        let failure = on(&[FallbackTrigger::Failure]);
        let stayed = run_chain(&[0, 1], &failure, |index| async move {
            match index {
                0 => Ok(CliRoundResult {
                    acted: true,
                    ..spent("codex", "stream disconnected", 0.0).unwrap()
                }),
                _ => unreachable!("a round that changed files is never run twice"),
            }
        })
        .await
        .unwrap();
        assert_eq!(stayed.engine, "codex");
        assert_eq!(stayed.completion, Completion::Failed);
        assert!(stayed.handed_over.is_empty());
    }

    #[tokio::test]
    async fn each_entry_takes_a_round_over_only_on_its_own_triggers() {
        let takes = |at: usize, t| match at {
            1 => t == FallbackTrigger::Failure,
            _ => t == FallbackTrigger::RateLimited,
        };
        let limited = run_chain(&[0, 1, 2], takes, |index| async move {
            match index {
                0 => failed(FABLE_LIMIT),
                1 => unreachable!("the entry for failures never takes a limit over"),
                _ => done("codex"),
            }
        })
        .await
        .unwrap();
        assert_eq!(limited.engine, "codex");
        let broke = run_chain(&[0, 1, 2], takes, |index| async move {
            match index {
                0 => failed("segfault"),
                1 => done("claude-code"),
                _ => unreachable!("the first entry that takes it over runs it"),
            }
        })
        .await
        .unwrap();
        assert_eq!(broke.engine, "claude-code");
    }
}
