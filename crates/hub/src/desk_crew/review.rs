//! Act fully ships (DW-761), and every merge goes through review (DW-765):
//! a pull request's review is recorded from its review session, as Desk
//! reads it, and once Desk sees every check pass at a head with a clean
//! review it keeps that and tells the session whose work it is to merge it,
//! pinned to that head (DW-812); its boss merges it only when it can't.
//!
//! - **Desk starts the review** of a plan ticket's pull request once it is
//!   green at a head with none ([`step`], from the plan watch), in a
//!   worktree detached at that head, and records its verdict once its turn
//!   ends; the boss starts one itself with `crew.start_session` and
//!   `review_of` for any other. Desk asks it for its verdict line
//!   ([`plan::REVIEW_VERDICT`]) and links it to the pull request, its head
//!   and the session whose work it is.
//! - **`crew.record_review(session_id)`** takes nothing else: the session
//!   is one the boss runs, linked to its pull request; its folder's HEAD is
//!   the pull request's head; the verdict is the last `REVIEW:` line of its
//!   final reply, read from its transcript, naming that head
//!   ([`CrewHub::record_of`], which the plan watch records with too).
//! - **`crew.github_merge(repo, number)`**, at Act fully only: its head is
//!   in its own repository, the work of a session the boss runs or ran (on
//!   its branch now, or the one its review was linked to); it is open, not
//!   a draft, mergeable, every check passed, and a clean review is
//!   recorded at its head. Squash where the
//!   repository allows it, else a merge commit, never a rebase; GitHub is
//!   asked to merge that reviewed head alone (`sha`). Every refusal says
//!   why, and none is retried silently.

use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::oversight::Level;
use workforce_desk::crew::{self, Kind, Party};
use workforce_desk::decision::{BossDecision, How, Need};
use workforce_desk::model::SessionState;
use workforce_desk::plan::{self, PrRef, PrReview};
use workforce_desk::TranscriptAsk;

use super::actions::Action;
use super::github::{self, GithubAccess, GithubError};
use super::tools::Bound;
use super::workspace::{self, Workspace};
use super::{AgentService, CrewHub};

pub(super) const RECORD: &str = "crew.record_review";
pub(super) const MERGE: &str = "crew.github_merge";

pub(super) const RECORD_DESCRIPTION: &str = "Record the verdict of a review session (session_id), once its turn has ended: Desk reads its final reply's REVIEW line, and checks its folder is at the pull request's head. Desk records the reviews it starts itself; this is for one you started with crew.start_session and review_of. A clean review at the head is what crew.github_merge needs.";
pub(super) const MERGE_DESCRIPTION: &str = "Merge a pull request (repo as owner/name, number), at Act fully, when its session can't: Desk tells the session whose work it is to merge it once it is green with a clean review at its head. Its head is in its own repository and is the work of a session you run or ran; it is open, not a draft, mergeable, every check passed, and crew.record_review recorded a clean review at its head. Desk squashes where the repository allows it, else merges; you're told why when it won't.";

/// A review session's final reply with no verdict line.
pub(crate) const NO_VERDICT: &str = "Its final reply has no REVIEW line: nudge it to end with `REVIEW: clean|changes <sha>`, then record again.";

/// Why a review wasn't recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unrecorded {
    /// Its final reply has no verdict line ([`NO_VERDICT`]).
    NoVerdict,
    /// Its folder, or the pull request, moved on from what it reviewed.
    Moved(String),
    /// It moved on while it was read (a turn begun): read once it rests.
    Moving,
    No(String),
}

impl std::fmt::Display for Unrecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoVerdict => NO_VERDICT,
            Self::Moving => "It moved on while it was read: record it once its turn has ended.",
            Self::Moved(why) | Self::No(why) => why,
        })
    }
}

impl From<String> for Unrecorded {
    fn from(why: String) -> Self {
        Self::No(why)
    }
}

impl From<&str> for Unrecorded {
    fn from(why: &str) -> Self {
        Self::No(why.into())
    }
}

/// What Desk does of a pull request green at a head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// A clean review is recorded at its head: Desk clears its session to
    /// merge it (`CrewHub::clear_reviewed`).
    Merge,
    /// Its review at its head asked for changes.
    Settled,
    /// Its review at its head is open.
    Underway,
    /// Each review started at its head ended with no verdict.
    Lost,
    /// No review was started at its head.
    Start,
}

/// The review sessions started at a pull request's head, as Desk has
/// them now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reviewing {
    Never,
    Open,
    Ended,
}

impl Reviewing {
    /// From each one's state in Desk, none when it is gone.
    pub(crate) fn of(states: impl IntoIterator<Item = Option<SessionState>>) -> Self {
        states
            .into_iter()
            .fold(Self::Never, |was, s| match (was, s) {
                (Self::Open, _) => Self::Open,
                (_, Some(s)) if s != SessionState::Closed => Self::Open,
                _ => Self::Ended,
            })
    }
}

/// What Desk does of a pull request green at `head`, with `newest` the
/// newest review its boss recorded of it and `at_head` its review
/// sessions started at that head.
pub(crate) fn step(head: &str, newest: Option<&PrReview>, at_head: Reviewing) -> Step {
    match (newest.filter(|r| r.head_sha == head), at_head) {
        (Some(r), _) if r.clean => Step::Merge,
        (Some(_), _) => Step::Settled,
        (None, Reviewing::Open) => Step::Underway,
        (None, Reviewing::Ended) => Step::Lost,
        (None, Reviewing::Never) => Step::Start,
    }
}

/// The short form of commit `sha`.
pub(crate) fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// Whether ticket `t` names `pr`: among its links, or in its words.
fn names_pull(t: &workforce_desk::board::Ticket, pr: &PrRef) -> bool {
    let url = format!("github.com/{}/{}/pull/{}", pr.owner, pr.repo, pr.number);
    // Its number whole: #7 is never #70.
    let ends = |text: &str, said: &str| {
        text.match_indices(said)
            .any(|(at, _)| !text[at + said.len()..].starts_with(|c: char| c.is_ascii_digit()))
    };
    let mentions = |text: &str| {
        let text = text.to_ascii_lowercase();
        ends(&text, &url) || ends(&text, &named(pr))
    };
    t.links
        .iter()
        .any(|l| matches!(l, workforce_desk::board::Link::Pr { url, .. } if mentions(url)))
        || mentions(&t.title)
        || mentions(&t.body)
}

/// `owner/repo#number`.
pub(crate) fn named(pr: &PrRef) -> String {
    pr.to_string()
}

/// Whether `cwd` is the worktree Desk makes a review of `pr` at `head`
/// read in ([`worktree`]).
pub(crate) fn made_for(cwd: &str, pr: &PrRef, head: &str) -> bool {
    std::path::Path::new(cwd).ends_with(std::path::Path::new(".worktrees").join(
        workforce_desk::worktree::slug(&plan::review_worktree(pr, head)),
    ))
}

/// What a review session Desk starts for ticket `key` is asked.
pub(crate) fn goal(pr: &PrRef, head: &str, key: &str) -> String {
    format!(
        "Review {} for {key} at its head {}: this folder is checked out there. Read its changes against its base branch (gh pr diff {}), run its tests, and check it does what {key} asks. Change, commit, push and merge nothing: say what needs changing.",
        named(pr),
        short(head),
        pr.number
    )
}

/// What a draft pull request `pr` needs before it merges.
fn ready_first(pr: &PrRef, draft: bool) -> String {
    match draft {
        true => format!(
            " It's a draft: mark it ready (gh pr ready {} -R {}) first.",
            pr.number,
            full_name(pr)
        ),
        false => String::new(),
    }
}

/// What the session whose work `pr` is is told once it is green with a
/// clean review at `head`: to merge it now, pinned to that head.
pub(crate) fn merge_message(pr: &PrRef, head: &str, draft: bool) -> String {
    format!(
        "Desk recorded a clean review of {} at its head {}, and its checks passed: merge it now, pinned to that head:{}\n\n{}\n\n(--merge in place of --squash where the repository allows no squash.) If GitHub refuses it, say why on your Desk line.",
        named(pr),
        short(head),
        ready_first(pr, draft),
        workforce_desk::plan::merge_command(pr, head)
    )
}

/// What the boss's decision call is asked before a session is told to
/// merge `pr` at `head`, given `brief` (the session and the person's
/// directives, as a decision on it reads them).
pub(crate) fn merge_decision_prompt(pr: &PrRef, head: &str, brief: &str) -> String {
    format!(
        "{} Desk is about to tell a session to merge {} at its head {}: a clean review is recorded there and every check passed. Decide by the person's directives alone whether it may merge now: ALLOW when none bears on it; DENY naming the directive that holds it.\n\n{brief}",
        super::decide::MARK,
        named(pr),
        short(head)
    )
}

/// What the session whose work `pr` is is told when the person's
/// directives hold its merge at `head` (`why`).
pub(crate) fn held_message(pr: &PrRef, head: &str, why: &str) -> String {
    format!(
        "Desk holds the merge of {} at {}: {why} Don't merge it until the person says so; Desk tells you then.",
        named(pr),
        short(head)
    )
}

/// What a plan's turn is told once `pr` is green with a clean review at
/// `head`, for ticket `key`, when its session couldn't be told to merge
/// it (`why`).
pub(crate) fn ready_line(key: &str, pr: &PrRef, head: &str, draft: bool, why: &str) -> String {
    format!(
        "{key}: Desk recorded a clean review of {} at {}, and its checks passed, but couldn't tell its session to merge it ({why}). Merge it yourself with {MERGE} (repo {}, number {}) unless one of the person's directives says otherwise, then move {key} to Done (crew.move_ticket).{}",
        named(pr),
        short(head),
        full_name(pr),
        pr.number,
        ready_first(pr, draft)
    )
}

/// What a plan's turn is told once `pr`'s review at `head` asked for
/// changes, which Desk gave ticket `key`'s session.
pub(crate) fn changes_line(key: &str, pr: &PrRef, head: &str) -> String {
    format!(
        "{key}: the review of {} at {} asked for changes; Desk gave them to {key}'s session. Its next head is reviewed again.",
        named(pr),
        short(head)
    )
}

/// What ticket `key`'s session is told of the changes its review at
/// `head` asked for, `said` its reviewer's final reply.
pub(crate) fn changes_message(pr: &PrRef, head: &str, said: &str) -> String {
    let quoted: Vec<String> = said.trim().lines().map(|l| format!("> {l}")).collect();
    format!(
        "Desk's review of {} at {} asked for changes. Its reviewer said:\n\n{}\n\nMake them and push: Desk has the new head reviewed again, and tells you to merge it once a review of it is clean. Don't merge it before then.",
        named(pr),
        short(head),
        quoted.join("\n")
    )
}

/// What a plan's turn is told when ticket `key`'s `pr` is green at `head`
/// with no review Desk could start (`why`), or none that said a verdict.
pub(crate) fn unreviewed_line(key: &str, pr: &PrRef, head: &str, why: &str) -> String {
    format!(
        "{key}: {} is green at {} with no review ({why}). Start one with crew.start_session and review_of if it still needs one.",
        named(pr),
        short(head)
    )
}

/// What GitHub not having worked out mergeability yet is, after its tries.
pub(crate) const UNDECIDED: &str = "GitHub hasn't decided mergeability yet; try again";

/// How often mergeability is read again while GitHub works it out, and
/// how many more times.
#[cfg(not(test))]
const UNDECIDED_EVERY: Duration = Duration::from_secs(5);
#[cfg(test)]
const UNDECIDED_EVERY: Duration = Duration::from_millis(10);
const UNDECIDED_TRIES: usize = 3;

pub(super) fn record_schema() -> Value {
    json!({ "type": "object", "properties": {
        "session_id": { "type": "string", "description": "The review session's id" }
    }, "required": ["session_id"] })
}

pub(super) fn merge_schema() -> Value {
    json!({ "type": "object", "properties": {
        "repo": { "type": "string", "description": "The repository as owner/name" },
        "number": { "type": "integer", "description": "The pull request's number" },
        "reason": { "type": "string", "description": "Why, in a sentence the person reads in Activity" }
    }, "required": ["repo", "number"] })
}

/// `repo` (`owner/name`) and `number` as a pull request.
fn pr_ref(repo: &str, number: Option<i64>) -> Result<PrRef, String> {
    let (owner, name) = workforce_desk::goal::github_repo(repo)
        .ok_or("Say the repository as owner/name (driftwerk/workforce).")?;
    let number = number
        .filter(|n| *n > 0)
        .ok_or("Say which pull request: its number.")?;
    Ok(PrRef::new(owner, name, number))
}

fn number_of(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_str()
            .and_then(|s| s.trim().trim_start_matches('#').parse().ok())
    })
}

pub(crate) fn full_name(pr: &PrRef) -> String {
    format!("{}/{}", pr.owner, pr.repo)
}

/// A review's verdict, read from its final reply (`reply`), checked
/// against its folder's HEAD (`folder`) and the pull request's (`head`):
/// clean or not.
pub(crate) fn verdict_at(reply: &str, folder: &str, head: &str) -> Result<bool, Unrecorded> {
    if folder != head {
        return Err(Unrecorded::Moved(format!(
            "Its folder is at {folder}, the PR is at {head}: it didn't review the PR's head."
        )));
    }
    let (clean, sha) = plan::review_verdict(reply).ok_or(Unrecorded::NoVerdict)?;
    match sha == head {
        true => Ok(clean),
        false => Err(Unrecorded::Moved(format!(
            "the review was of {sha}, the PR is at {head}"
        ))),
    }
}

/// How a pull request merges, once it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ready {
    pub sha: String,
    pub method: &'static str,
}

/// Why a pull request doesn't merge now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unready {
    /// GitHub is still working out whether it can.
    Undecided,
    No(String),
}

/// Whether `pull` (GitHub's `get_pull`, of `pr`) merges now in `repo`
/// (its `get_repo`), with `review` the newest recorded of it, `linked`
/// whether that review was linked to the work of a session the boss runs
/// or ran, and `branches` the `(origin, branch)` of each session the boss
/// runs.
pub(crate) fn ready(
    pr: &PrRef,
    pull: &Value,
    repo: &Value,
    review: Option<&PrReview>,
    linked: bool,
    branches: &[(String, String)],
) -> Result<Ready, Unready> {
    let no = |why: String| Err(Unready::No(why));
    let named = full_name(pr);
    if pull["merged"].as_bool() == Some(true) {
        return no("It has merged already.".into());
    }
    if pull["state"].as_str() != Some("open") {
        return no(format!(
            "It isn't open (it is {}).",
            pull["state"].as_str().unwrap_or("unknown")
        ));
    }
    if pull["draft"].as_bool() != Some(false) {
        return no("It's a draft: it merges once it is marked ready.".into());
    }
    let head_repo = pull["head_repo"].as_str().unwrap_or_default();
    if !head_repo.eq_ignore_ascii_case(&named) {
        return no(format!(
            "Its head is in {}, not {named}: a pull request from a fork is the person's to merge.",
            if head_repo.is_empty() {
                "a repository GitHub doesn't name"
            } else {
                head_repo
            }
        ));
    }
    let branch = pull["head"].as_str().unwrap_or_default();
    if !linked
        && !branches
            .iter()
            .any(|(origin, b)| origin.eq_ignore_ascii_case(&named) && b == branch)
    {
        return no(format!(
            "Its head branch {branch} isn't the work of a session you run or ran in {named}: only your sessions' work is merged."
        ));
    }
    let head = pull["head_sha"].as_str().unwrap_or_default();
    if !plan::is_sha(head) {
        return no("GitHub didn't say its head commit.".into());
    }
    let checks = &pull["checks"];
    let count = |k: &str| checks[k].as_u64().unwrap_or(0);
    if checks.is_null() {
        return no("Its checks couldn't be read, so it isn't known to be green.".into());
    }
    if count("total") == 0 {
        return no("No checks have reported on its head yet.".into());
    }
    if count("failure") > 0 {
        return no(format!(
            "Its checks failed ({}): have its session fix them and push.",
            checks["failed"]
                .as_array()
                .map(|f| f
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ));
    }
    if count("pending") > 0 || checks["overall"].as_str() != Some("success") {
        return no(
            "Its checks haven't all passed yet: watch them and merge once they have.".into(),
        );
    }
    match review {
        None => {
            return no(format!(
                "No review is recorded at its head {head}: Desk reviews a plan ticket's pull request once its checks pass; for another, start one with crew.start_session and review_of, then crew.record_review."
            ))
        }
        Some(r) if r.head_sha != head => {
            return no(format!(
                "The review was of {}, the PR is at {head}: review its head again.",
                r.head_sha
            ))
        }
        Some(r) if !r.clean => {
            return no(format!(
                "Its review at {head} asked for changes: have the session make them and push."
            ))
        }
        Some(_) => {}
    }
    match pull["mergeable"].as_bool() {
        None => return Err(Unready::Undecided),
        Some(false) => {
            return no(format!(
                "GitHub says it can't merge ({}): have its session bring it up to date.",
                pull["mergeable_state"].as_str().unwrap_or("conflicting")
            ))
        }
        Some(true) => {}
    }
    let method = match (
        repo["allow_squash_merge"].as_bool(),
        repo["allow_merge_commit"].as_bool(),
    ) {
        (Some(true), _) => "squash",
        (_, Some(true)) => "merge",
        _ => {
            return no(format!(
                "{named} allows neither squash nor merge commits, and Desk never rebases: it's the person's to merge."
            ))
        }
    };
    Ok(Ready {
        sha: head.to_string(),
        method,
    })
}

/// Merges `pr` as the person in `access` once it is [`ready`], reading it
/// again while GitHub works out whether it can: what GitHub said of the
/// merge, or why it didn't.
pub(crate) async fn merge(
    access: &GithubAccess<'_>,
    pr: &PrRef,
    review: Option<&PrReview>,
    linked: bool,
    branches: &[(String, String)],
) -> Result<(Ready, Value), String> {
    let args = json!({ "owner": pr.owner, "repo": pr.repo, "number": pr.number });
    let mut tries = 0;
    let ready = loop {
        let (_, got) = github::calls_as_person(
            access,
            vec![
                ("github.get_pull", args.clone()),
                ("github.get_repo", args.clone()),
            ],
        )
        .await
        .map_err(|e| e.to_string())?;
        match ready(pr, &got[0], &got[1], review, linked, branches) {
            Ok(r) => break r,
            Err(Unready::No(why)) => return Err(why),
            Err(Unready::Undecided) if tries == UNDECIDED_TRIES => return Err(UNDECIDED.into()),
            Err(Unready::Undecided) => {
                tries += 1;
                tokio::time::sleep(UNDECIDED_EVERY).await;
            }
        }
    };
    let merged = github::merge_as_person(
        access,
        json!({
            "owner": pr.owner,
            "repo": pr.repo,
            "number": pr.number,
            "merge_method": ready.method,
            "sha": ready.sha,
        }),
    )
    .await
    .map_err(|e| match e {
        GithubError::Other(said) => format!("GitHub didn't merge it: {said}"),
        e => e.to_string(),
    })?;
    match merged["merged"].as_bool() {
        Some(true) => Ok((ready, merged)),
        _ => Err(format!(
            "GitHub didn't merge it: {}",
            merged["message"].as_str().unwrap_or("it gave no reason")
        )),
    }
}

impl CrewHub {
    fn access(service: &AgentService) -> GithubAccess<'_> {
        GithubAccess {
            vault: service.vault.clone(),
            global: service.global_vault.clone(),
            config: &service.config,
            registry: &service.tools,
        }
    }

    /// A pull request as GitHub says it now (`get_pull`), read as the
    /// person.
    async fn pull_now(&self, service: &AgentService, pr: &PrRef) -> Result<Value, String> {
        let access = Self::access(service);
        let read = github::calls_as_person(
            &access,
            vec![(
                "github.get_pull",
                json!({ "owner": pr.owner, "repo": pr.repo, "number": pr.number }),
            )],
        );
        let (_, mut got) = self
            .as_person(service, read)
            .await
            .map_err(|e| e.to_string())?;
        Ok(got.swap_remove(0))
    }

    /// A pull request's head, as `pull` (its `get_pull`) says it.
    fn head_of(pull: &Value) -> Result<String, String> {
        pull["head_sha"]
            .as_str()
            .filter(|h| plan::is_sha(h))
            .map(str::to_string)
            .ok_or_else(|| "GitHub didn't say the pull request's head commit.".into())
    }

    /// A start of a review session, `review_of` as the boss said it
    /// (`{repo, number}`), at the pull request's head now, for the session
    /// whose branch it is: both GitHub's, never the boss's, in the action
    /// and in `kept`, the input a suggestion of it keeps.
    pub(super) async fn review_head(
        &self,
        b: &Bound,
        action: &mut Action,
        kept: &mut Value,
    ) -> Result<(), String> {
        let Action::StartSession {
            review_of: Some(r), ..
        } = action
        else {
            return Ok(());
        };
        let pull = self.pull_now(&b.service, &r.pr).await?;
        r.head_sha = Self::head_of(&pull)?;
        r.for_session = self
            .reviewed_work(b.service.agent_id.as_str(), &r.pr, &pull)
            .await;
        kept["review_of"]["head_sha"] = json!(r.head_sha);
        kept["review_of"]["for_session"] = json!(r.for_session);
        Ok(())
    }

    /// Each session `boss` runs now with its folder's `(origin, branch)`:
    /// Desk's charges are only the live ones, so never one released or
    /// taken back, which is no longer its work.
    /// The session of `boss`'s whose work `pr` (`pull`, as GitHub has it)
    /// is: the one on its head branch in its head repository, the one
    /// whose ticket names it first when more are; none when that still
    /// leaves more than one.
    async fn reviewed_work(&self, boss: &str, pr: &PrRef, pull: &Value) -> Option<Uuid> {
        let on: Vec<Uuid> = self
            .sessions_of(boss)
            .await
            .into_iter()
            .filter(|(_, origin, branch)| {
                pull["head_repo"]
                    .as_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case(origin))
                    && pull["head"].as_str() == Some(branch.as_str())
            })
            .map(|(id, ..)| id)
            .collect();
        if let [one] = on[..] {
            return Some(one);
        }
        let mut naming = Vec::new();
        for id in on {
            let tickets = self
                .desk
                .store()
                .session_tickets(id)
                .await
                .unwrap_or_default();
            if tickets.iter().any(|t| names_pull(t, pr)) {
                naming.push(id);
            }
        }
        match naming[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    async fn sessions_of(&self, boss: &str) -> Vec<(Uuid, String, String)> {
        let mut out = Vec::new();
        for c in self.desk.charges().into_iter().filter(|c| c.boss == boss) {
            let Ok(v) = self.desk.view(c.session) else {
                continue;
            };
            if let Workspace::Repo(r) = workspace::workspace_of(&v.cwd).await {
                if let (Some(origin), Some(branch)) = (r.origin, r.branch) {
                    out.push((c.session, origin, branch));
                }
            }
        }
        out
    }

    /// Why the person's directives for `service`'s boss (`words`) hold the
    /// merge of `review`'s pull request at its head by `work`, as one
    /// decision call reads them: none when they don't; an error when it
    /// can't be told, never taken as no.
    pub(super) async fn directives_hold(
        &self,
        service: &AgentService,
        o: &workforce_common::oversight::Oversight,
        review: &PrReview,
        work: Option<Uuid>,
        words: &str,
    ) -> Result<Option<String>, String> {
        let boss = service.agent_id.as_str();
        let brief = match work.and_then(|w| self.desk.view(w).ok()) {
            Some(view) => {
                let (session, words) = self.session_brief(boss, &view, o).await;
                format!(
                    "{}{words}",
                    super::watcher::reported(&session.to_string(), "the session")
                )
            }
            None => words.to_string(),
        };
        let prompt = merge_decision_prompt(&review.pr, &review.head_sha, &brief);
        let said = self
            .decision_call(service, super::decide::SYSTEM, &prompt)
            .await?;
        match super::decide::verdict(&said) {
            Some(super::decide::Verdict::Allow(_)) => Ok(None),
            Some(super::decide::Verdict::Deny { why, .. } | super::decide::Verdict::Ask(why)) => {
                Ok(Some(why))
            }
            None => Err(format!("its decision call answered no verdict: {said}")),
        }
    }

    /// Whether the person has any standing directive for `boss`: one they
    /// answered or wrote, or an order still open.
    pub(super) async fn has_directives(
        &self,
        boss: &str,
        o: &workforce_common::oversight::Oversight,
    ) -> Result<bool, String> {
        let store = self.desk.store();
        let scope = workforce_desk::preference::boss_scope_of(o.scope.group());
        let (view, named) = store
            .directive_view(workforce_desk::rooms::YOU, &scope)
            .await
            .map_err(|e| format!("the person's directives couldn't be read: {e}"))?;
        let items = store
            .items_not_closed(Some(boss))
            .await
            .map_err(|e| format!("the person's orders couldn't be read: {e}"))?;
        Ok(
            workforce_desk::directive::context(&view, &named, false).is_some()
                || items.iter().any(|i| {
                    i.kind == workforce_desk::open_item::OpenKind::Order
                        && i.state == workforce_desk::open_item::OpenState::Open
                }),
        )
    }

    /// Whether `boss`'s review session `by` was linked to the work of a
    /// session `boss` runs or ran, one the person hasn't taken back:
    /// whatever its folder is on now, or whether it is still open.
    async fn linked_work(&self, boss: &str, by: Uuid) -> bool {
        let Ok(Some(link)) = self.desk.store().pr_review_of(by).await else {
            return false;
        };
        link.for_session
            .and_then(|s| self.desk.charge_of(s))
            .is_some_and(|c| c.boss == boss && !c.taken_back())
    }

    /// The sessions whose work a review session `boss` runs reviews while
    /// it works: each holds its ticket's slot through it.
    pub(super) async fn reviewing(&self, boss: &str) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for c in self.desk.charges().into_iter().filter(|c| c.boss == boss) {
            if !self.desk.view(c.session).is_ok_and(|v| v.state.busy()) {
                continue;
            }
            if let Ok(Some(l)) = self.desk.store().pr_review_of(c.session).await {
                out.extend(l.for_session.map(|s| s.to_string()));
            }
        }
        out
    }

    /// Records the verdict of review session `id` that `boss`, as
    /// `service`, runs, once its turn has ended: the review kept, and its
    /// final reply.
    /// The review `boss`'s review session `id` gave, as Desk recorded it
    /// once the session was done ([`Self::record_of`]): none until then.
    pub(super) async fn recorded_by(&self, boss: &str, id: Uuid) -> Option<PrReview> {
        let store = self.desk.store();
        let link = store
            .pr_review_of(id)
            .await
            .ok()
            .flatten()
            .filter(|l| l.boss == boss && l.settled)?;
        store
            .pr_review_newest(boss, &link.pr)
            .await
            .ok()
            .flatten()
            .filter(|r| r.by_session == id)
    }

    pub(super) async fn record_of(
        &self,
        service: &AgentService,
        boss: &str,
        id: Uuid,
    ) -> Result<(PrReview, String), Unrecorded> {
        let v = self
            .desk
            .view(id)
            .map_err(|_| "That review session isn't in Desk now.")?;
        let link = self
            .desk
            .store()
            .pr_review_of(id)
            .await
            .map_err(|e| format!("Desk couldn't read what it reviews: {e}"))?
            .filter(|l| l.boss == boss)
            .ok_or("It wasn't started to review a pull request: start a review with crew.start_session and review_of.")?;
        // Closed before Desk recorded it, its reply is still read.
        if !self
            .desk
            .charge_of(id)
            .is_some_and(|c| c.boss == boss && (c.live() || !link.settled))
        {
            return Err(
                "It isn't a session you run: only your own review sessions are recorded.".into(),
            );
        }
        let pr = link.pr;
        if v.state.busy() {
            return Err("It's still reviewing: record its verdict once its turn has ended.".into());
        }
        let head = Self::head_of(&self.pull_now(service, &pr).await?)?;
        let folder = match workspace::workspace_of(&v.cwd).await {
            Workspace::Repo(r) => r.head,
            _ => None,
        }
        .ok_or("Its folder's HEAD couldn't be read.")?;
        let page = self
            .desk
            .transcript_page(id, TranscriptAsk::default())
            .await?;
        let reply = page
            .exchanges
            .first()
            .and_then(|x| x["answer"].as_str())
            .unwrap_or_default()
            .to_string();
        let clean = verdict_at(&reply, &folder, &head)?;
        if self
            .desk
            .view(id)
            .is_ok_and(|now| now.updated_at != v.updated_at)
        {
            return Err(Unrecorded::Moving);
        }
        let review = PrReview {
            boss: boss.to_string(),
            pr,
            head_sha: head,
            clean,
            by_session: id,
            at: chrono::Utc::now(),
            cleared: false,
        };
        let cleared = self
            .desk
            .store()
            .pr_review_put(&review)
            .await
            .map_err(|e| format!("Desk couldn't keep the review: {e}"))?;
        Ok((PrReview { cleared, ..review }, reply))
    }

    /// `crew.record_review`, for the boss `b`.
    pub(super) async fn record_review_tool(
        &self,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let id: Uuid = input["session_id"]
            .as_str()
            .and_then(|s| s.trim().parse().ok())
            .ok_or("Say which review session (session_id).")?;
        self.session_seen(id, &b.seen)?;
        self.desk
            .view(id)
            .map_err(|_| self.not_ours(&b.seen.scope))?;
        let boss = b.service.agent_id.as_str();
        let review = match self.recorded_by(boss, id).await {
            Some(review) => review,
            None => {
                self.record_of(&b.service, boss, id)
                    .await
                    .map_err(|e| e.to_string())?
                    .0
            }
        };
        Ok(json!({
            "recorded": match review.clean {
                true => "clean",
                false => "changes",
            },
            "pull_request": named(&review.pr),
            "head_sha": review.head_sha,
        }))
    }

    /// `crew.github_merge`, for the boss `b`: merged and recorded as its
    /// decision, or refused with why, which Activity notes too.
    pub(super) async fn github_merge_tool(
        &self,
        b: &Bound,
        input: &Value,
    ) -> Result<Value, String> {
        let boss = b.service.agent_id.as_str();
        if workforce_desk::grant::is_served(boss)
            || self.level_now(boss, &b.oversight).0 != Level::Full
        {
            return Err("Merging a pull request yourself is for Act fully only: tell the person it's ready to merge.".into());
        }
        let pr = pr_ref(
            input["repo"].as_str().unwrap_or_default(),
            number_of(&input["number"]),
        )?;
        let why = input["reason"]
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("It is green, with a clean review at its head.");
        let review = self
            .desk
            .store()
            .pr_review_newest(boss, &pr)
            .await
            .map_err(|e| format!("Desk couldn't read its review: {e}"))?;
        let linked = match &review {
            Some(r) => self.linked_work(boss, r.by_session).await,
            None => false,
        };
        let branches: Vec<(String, String)> = self
            .sessions_of(boss)
            .await
            .into_iter()
            .map(|(_, origin, branch)| (origin, branch))
            .collect();
        let named = named(&pr);
        let actor = Party::manager(boss, &super::name_of(&b.service));
        let merged = self
            .as_person(
                &b.service,
                merge(
                    &Self::access(&b.service),
                    &pr,
                    review.as_ref(),
                    linked,
                    &branches,
                ),
            )
            .await;
        match merged {
            Ok((ready, merged)) => {
                let what = format!("merged {named}");
                let mut d = BossDecision::new(boss, Need::Choice, &what, why, How::Own)
                    .briefly(&format!("Merged {named}."), None);
                d.session = review.as_ref().map(|r| r.by_session);
                d.action = json!({ "tool": MERGE, "input": { "repo": full_name(&pr), "number": pr.number, "sha": ready.sha, "merge_method": ready.method } });
                self.record(&mut d).await;
                let mut e = crew::Event::new(Kind::Approved, actor, None, what);
                e.reason = Some(why.to_string());
                self.desk.note(e);
                Ok(json!({
                    "merged": named,
                    "sha": merged["sha"],
                    "merge_method": ready.method,
                    "next": "Move its ticket to done and start the next ticket.",
                }))
            }
            Err(refused) => {
                let mut e = crew::Event::new(
                    Kind::Told,
                    actor,
                    None,
                    format!("didn't merge {named}: {refused}"),
                );
                e.reason = Some(why.to_string());
                self.desk.note(e);
                Err(refused)
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_agent::runner::CURRENT_USER_ID;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";

    fn pr() -> PrRef {
        PrRef {
            owner: "acme".into(),
            repo: "web".into(),
            number: 7,
        }
    }

    fn review(at: &str, clean: bool) -> PrReview {
        PrReview {
            boss: "desk".into(),
            pr: pr(),
            head_sha: at.into(),
            clean,
            by_session: Uuid::new_v4(),
            at: chrono::Utc::now(),
            cleared: clean,
        }
    }

    /// `get_pull` of a green, mergeable PR from the session's branch.
    fn pull() -> Value {
        json!({
            "number": 7, "state": "open", "merged": false, "draft": false,
            "mergeable": true, "mergeable_state": "clean",
            "head": "dw-761", "head_repo": "acme/web", "head_sha": HEAD,
            "checks": {"overall": "success", "total": 3, "success": 3, "failure": 0, "pending": 0},
        })
    }

    fn squash() -> Value {
        json!({ "allow_squash_merge": true, "allow_merge_commit": true })
    }

    fn mine() -> Vec<(String, String)> {
        vec![("acme/web".into(), "dw-761".into())]
    }

    fn refused(pull: &Value, repo: &Value, r: Option<&PrReview>) -> String {
        match ready(&pr(), pull, repo, r, false, &mine()) {
            Err(Unready::No(why)) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn a_green_pull_request_with_a_clean_review_at_its_head_squashes_that_head() {
        let clean = review(HEAD, true);
        assert_eq!(
            ready(&pr(), &pull(), &squash(), Some(&clean), false, &mine()),
            Ok(Ready {
                sha: HEAD.into(),
                method: "squash"
            })
        );
        let merge_only = json!({ "allow_squash_merge": false, "allow_merge_commit": true });
        assert_eq!(
            ready(&pr(), &pull(), &merge_only, Some(&clean), false, &mine()).map(|r| r.method),
            Ok("merge")
        );
        let rebase_only = json!({ "allow_squash_merge": false, "allow_merge_commit": false });
        assert!(refused(&pull(), &rebase_only, Some(&clean)).contains("never rebases"));
    }

    #[test]
    fn a_merge_is_refused_with_why_for_each_unmet_condition() {
        let clean = review(HEAD, true);
        let with = |k: &str, v: Value| {
            let mut p = pull();
            p[k] = v;
            p
        };
        let stale = refused(&pull(), &squash(), Some(&review(OLD, true)));
        assert!(
            stale.contains(&format!("The review was of {OLD}, the PR is at {HEAD}")),
            "{stale}"
        );
        assert!(refused(&pull(), &squash(), None).contains("No review is recorded"));
        assert!(
            refused(&pull(), &squash(), Some(&review(HEAD, false))).contains("asked for changes")
        );
        let theirs = refused(&with("head", json!("feature")), &squash(), Some(&clean));
        assert!(
            theirs.contains("isn't the work of a session you run or ran"),
            "{theirs}"
        );
        assert_eq!(
            ready(
                &pr(),
                &with("head", json!("feature")),
                &squash(),
                Some(&clean),
                true,
                &[]
            )
            .map(|r| r.sha),
            Ok(HEAD.to_string()),
            "a branch no session of its is on now, its review linked to its work"
        );
        let fork_linked = ready(
            &pr(),
            &with("head_repo", json!("evil/web")),
            &squash(),
            Some(&clean),
            true,
            &[],
        );
        assert!(
            matches!(&fork_linked, Err(Unready::No(why)) if why.contains("from a fork")),
            "{fork_linked:?}"
        );
        let fork = refused(
            &with("head_repo", json!("evil/web")),
            &squash(),
            Some(&clean),
        );
        assert!(fork.contains("from a fork"), "{fork}");
        assert!(refused(&with("draft", json!(true)), &squash(), Some(&clean)).contains("draft"));
        assert!(
            refused(&with("state", json!("closed")), &squash(), Some(&clean))
                .contains("isn't open")
        );
        let pending = with(
            "checks",
            json!({"overall": "pending", "total": 3, "success": 2, "failure": 0, "pending": 1}),
        );
        assert!(refused(&pending, &squash(), Some(&clean)).contains("haven't all passed"));
        let red = with(
            "checks",
            json!({"overall": "failure", "total": 3, "success": 2, "failure": 1, "pending": 0, "failed": ["Test"]}),
        );
        assert!(refused(&red, &squash(), Some(&clean)).contains("failed (Test)"));
        assert_eq!(
            ready(
                &pr(),
                &with("mergeable", Value::Null),
                &squash(),
                Some(&clean),
                false,
                &mine()
            ),
            Err(Unready::Undecided)
        );
        assert!(
            refused(&with("mergeable", json!(false)), &squash(), Some(&clean))
                .contains("can't merge")
        );
    }

    #[test]
    fn a_verdict_is_recorded_only_at_the_folders_and_the_prs_head() {
        let said = |v: &str| format!("Looked at everything.\n\nREVIEW: {v}");
        assert_eq!(
            verdict_at(&said(&format!("clean {HEAD}")), HEAD, HEAD),
            Ok(true)
        );
        assert_eq!(
            verdict_at(&said(&format!("changes {HEAD}")), HEAD, HEAD),
            Ok(false)
        );
        assert_eq!(
            verdict_at(&said(&format!("clean {OLD}")), HEAD, HEAD),
            Err(Unrecorded::Moved(format!(
                "the review was of {OLD}, the PR is at {HEAD}"
            )))
        );
        assert_eq!(
            verdict_at("All good, ship it.", HEAD, HEAD),
            Err(Unrecorded::NoVerdict)
        );
        assert_eq!(Unrecorded::NoVerdict.to_string(), NO_VERDICT);
        let moved = verdict_at(&said(&format!("clean {HEAD}")), OLD, HEAD).unwrap_err();
        assert!(
            matches!(&moved, Unrecorded::Moved(why) if why.starts_with(&format!("Its folder is at {OLD}, the PR is at {HEAD}"))),
            "{moved:?}"
        );
    }

    #[test]
    fn a_green_head_is_merged_once_reviewed_clean_and_reviewed_once_else() {
        use SessionState::*;
        let clean = review(HEAD, true);
        let changes = review(HEAD, false);
        let older = review(OLD, true);
        for at in [Reviewing::Never, Reviewing::Open, Reviewing::Ended] {
            assert_eq!(step(HEAD, Some(&clean), at), Step::Merge, "{at:?}");
            assert_eq!(step(HEAD, Some(&changes), at), Step::Settled, "{at:?}");
        }
        assert_eq!(step(HEAD, Some(&older), Reviewing::Open), Step::Underway);
        assert_eq!(step(HEAD, None, Reviewing::Open), Step::Underway);
        assert_eq!(step(HEAD, Some(&older), Reviewing::Ended), Step::Lost);
        assert_eq!(step(HEAD, Some(&older), Reviewing::Never), Step::Start);
        assert_eq!(step(HEAD, None, Reviewing::Never), Step::Start);

        assert_eq!(Reviewing::of([]), Reviewing::Never);
        assert_eq!(Reviewing::of([None, Some(Closed)]), Reviewing::Ended);
        assert_eq!(Reviewing::of([Some(Idle), None]), Reviewing::Open);
        assert_eq!(Reviewing::of([None, Some(Working)]), Reviewing::Open);
        assert_eq!(Reviewing::of([Some(Stopped)]), Reviewing::Open);
    }

    #[test]
    fn a_review_desk_starts_reads_its_head_in_its_own_worktree_and_says_what_to_change() {
        assert_eq!(plan::review_worktree(&pr(), HEAD), "review-7-1111111");
        assert!(made_for(
            "/dev/web/.worktrees/review-7-1111111",
            &pr(),
            HEAD
        ));
        assert!(!made_for("/dev/web-review", &pr(), HEAD));
        assert!(!made_for(
            "/dev/web/.worktrees/review-7-2222222",
            &pr(),
            HEAD
        ));
        let asked = goal(&pr(), HEAD, "DES-1");
        assert!(
            asked.starts_with("Review acme/web#7 for DES-1 at its head 1111111"),
            "{asked}"
        );
        assert!(asked.contains("merge nothing"), "{asked}");
        let ready = ready_line("DES-1", &pr(), HEAD, false, "it's gone");
        assert!(
            ready.contains("couldn't tell its session to merge it (it's gone)"),
            "{ready}"
        );
        assert!(
            ready.contains("crew.github_merge (repo acme/web, number 7)"),
            "{ready}"
        );
        assert!(!ready.contains("draft"), "{ready}");
        assert!(ready_line("DES-1", &pr(), HEAD, true, "it's gone").contains("gh pr ready 7"));
        let merge_now = merge_message(&pr(), HEAD, false);
        assert!(
            merge_now.contains(&format!(
                "\n\ngh pr merge 7 -R acme/web --squash --match-head-commit {HEAD}\n\n"
            )),
            "{merge_now}"
        );
        assert!(!merge_now.contains("draft"), "{merge_now}");
        assert!(merge_message(&pr(), HEAD, true).contains("gh pr ready 7 -R acme/web"));
        let told = changes_message(
            &pr(),
            HEAD,
            "The empty state is missing.\nREVIEW: changes x",
        );
        assert!(
            told.contains(
                "Its reviewer said:\n\n> The empty state is missing.\n> REVIEW: changes x\n\n"
            ),
            "{told}"
        );
        assert!(told.ends_with("Don't merge it before then."), "{told}");
    }

    /// GitHub as `get_pull`, `get_repo` and its checks read `acme/web#7`
    /// from `dw-761`, at `head`, mergeable as `mergeable` says.
    pub(in super::super) async fn github(server: &MockServer, head: &str, mergeable: Value) {
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "number": 7, "state": "open", "merged": false, "draft": false,
                "mergeable": mergeable, "mergeable_state": "clean",
                "head": {"ref": "dw-761", "sha": head, "repo": {"full_name": "acme/web"}},
                "base": {"ref": "main", "repo": {"full_name": "acme/web"}},
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/web/commits/{head}/check-runs")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
                    {"name": "Test", "status": "completed", "conclusion": "success"},
                ]})),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "full_name": "acme/web", "allow_squash_merge": true, "allow_merge_commit": true,
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_merge_squashes_the_reviewed_head_and_never_while_github_is_undecided() {
        let server = MockServer::start().await;
        github(&server, HEAD, json!(true)).await;
        Mock::given(method("PUT"))
            .and(path("/repos/acme/web/pulls/7/merge"))
            .and(body_partial_json(json!({"sha": HEAD, "merge_method": "squash"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "merged": true, "sha": "3333333333333333333333333333333333333333", "message": "Merged",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let h = super::super::github::tests::hub(&server);
        let clean = review(HEAD, true);
        let (ready, merged) = CURRENT_USER_ID
            .scope(
                "ann".into(),
                merge(&h.access(), &pr(), Some(&clean), false, &mine()),
            )
            .await
            .unwrap();
        assert_eq!(ready.method, "squash");
        assert_eq!(merged["merged"], true);

        let undecided = MockServer::start().await;
        super::super::github::tests::no_writes(&undecided).await;
        github(&undecided, HEAD, Value::Null).await;
        let h = super::super::github::tests::hub(&undecided);
        let said = CURRENT_USER_ID
            .scope(
                "ann".into(),
                merge(&h.access(), &pr(), Some(&clean), false, &mine()),
            )
            .await
            .unwrap_err();
        assert_eq!(said, UNDECIDED);
        let reads = undecided
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/repos/acme/web/pulls/7")
            .count();
        assert_eq!(reads, 1 + UNDECIDED_TRIES, "read again three times");
    }
}
