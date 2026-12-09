//! Act fully ships (DW-761), and every merge goes through review (DW-765):
//! a pull request's review is recorded from its review session, as Desk
//! reads it, and once Desk sees every check pass at a head with a clean
//! review it approves the merge there, and the session whose work it is
//! merges it, pinned to that head (DW-812). Desk never merges (DW-819).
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
//! - **Who merges an approved one** ([`merger`]): the session whose work it
//!   is, told; resumed when its boss still runs it but it doesn't run; a
//!   session started for the merge alone, in a worktree at its head, when
//!   it is gone; the person, told, when they took it back or no session's
//!   work is linked to it. Until it is handed, each look tries again.

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::charge::Charge;
use workforce_desk::model::SessionState;
use workforce_desk::plan::{self, PrRef, PrReview};
use workforce_desk::TranscriptAsk;

use super::actions::Action;
use super::github::{self, GithubAccess};
use super::tools::Bound;
use super::workspace::{self, Workspace};
use super::{AgentService, CrewHub};

pub(super) const RECORD: &str = "crew.record_review";

pub(super) const RECORD_DESCRIPTION: &str = "Record the verdict of a review session (session_id), once its turn has ended: Desk reads its final reply's REVIEW line, and checks its folder is at the pull request's head. Desk records the reviews it starts itself; this is for one you started with crew.start_session and review_of. A clean review at the head, with its checks passed, is what Desk approves a merge on; the session whose work it is merges it.";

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

/// Removes the worktree Desk made closed review session `r` read `pr` in
/// at `head`: none other, and kept while it holds work.
pub(crate) async fn drop_worktree(r: &workforce_desk::model::SessionView, pr: &PrRef, head: &str) {
    if !made_for(&r.cwd, pr, head) {
        return;
    }
    if let Err(e) = workforce_desk::worktree::remove(std::path::Path::new(&r.cwd), head).await {
        tracing::info!(session = %r.id, error = %e, "a closed review's worktree stays");
    }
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

/// What the session that merges `pr` is told once Desk approved its merge
/// at `head`: to merge it now, pinned to that head.
pub(crate) fn merge_message(pr: &PrRef, head: &str, draft: bool) -> String {
    format!(
        "Desk approved the merge of {} at its head {}: a clean review and passing checks are recorded there. Desk never merges it; you merge it now, pinned to that head:{}\n\n{}\n\n(--merge in place of --squash where the repository allows no squash.) If GitHub refuses it, say why on your Desk line.",
        named(pr),
        short(head),
        ready_first(pr, draft),
        plan::merge_command(pr, head)
    )
}

/// What a session Desk starts only to merge `pr`, approved at `head`, is
/// asked.
pub(crate) fn merge_goal(pr: &PrRef, head: &str, draft: bool) -> String {
    format!(
        "{}\n\nThat merge is all you do here: change, commit and push nothing.",
        merge_message(pr, head, draft)
    )
}

/// What the person is told when `pr`, approved at `head`, is theirs to
/// merge.
pub(crate) fn approved_line(pr: &PrRef, head: &str) -> String {
    format!(
        "Desk approved {} at its head {} (a clean review and passing checks are recorded there): it's ready for you to merge with {}.",
        named(pr),
        short(head),
        plan::merge_command(pr, head)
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

/// What a plan's turn is told once Desk approved ticket `key`'s `pr` at
/// `head` and handed its merge to `by`, other than its running session.
pub(crate) fn merging_line(key: &str, pr: &PrRef, head: &str, by: &str) -> String {
    format!(
        "{key}: Desk approved the merge of {} at {}; {by} merges it. Once it has merged, move {key} to Done (crew.move_ticket).",
        named(pr),
        short(head)
    )
}

/// What the person is told, once, when `pr`, approved at `head`, couldn't
/// be handed to a session to merge yet (`why`): Desk tries again.
pub(crate) fn unhanded_line(pr: &PrRef, head: &str, why: &str) -> String {
    format!(
        "{} Desk couldn't give its merge to a session yet ({why}) and tries again.",
        approved_line(pr, head)
    )
}

/// Who merges a pull request Desk approved ([`merger`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Merger {
    /// The session whose work it is, running: told.
    Tell(Uuid),
    /// The session whose work it is, still its boss's but not running:
    /// resumed.
    Resume(Uuid),
    /// That session is gone, or its boss let it go: a session started to
    /// merge it.
    Start,
    /// The person took that session back, or no session's work is linked
    /// to it: the person, told.
    Person,
}

/// Who merges a pull request `boss` approved, `work` the session whose
/// work it is, `charge` that session's charge, and `runs` whether it runs
/// now (none when it is gone from Desk).
pub(crate) fn merger(
    boss: &str,
    work: Option<Uuid>,
    charge: Option<&Charge>,
    runs: Option<bool>,
) -> Merger {
    match (work, charge, runs) {
        (None, ..) => Merger::Person,
        (_, Some(c), _) if c.taken_back() => Merger::Person,
        (Some(_), c, None) if c.is_none_or(|c| c.boss == boss) => Merger::Start,
        (Some(w), Some(c), Some(runs)) if c.boss == boss => match (c.live(), runs) {
            (true, true) => Merger::Tell(w),
            (true, false) => Merger::Resume(w),
            (false, _) => Merger::Start,
        },
        _ => Merger::Person,
    }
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
        "Desk's review of {} at {} asked for changes. Its reviewer said:\n\n{}\n\nMake them and push: Desk has the new head reviewed again, and approves its merge once a review of it is clean; then you merge it. Don't merge it before then.",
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

pub(super) fn record_schema() -> Value {
    json!({ "type": "object", "properties": {
        "session_id": { "type": "string", "description": "The review session's id" }
    }, "required": ["session_id"] })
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
    pub(super) async fn pull_now(
        &self,
        service: &AgentService,
        pr: &PrRef,
    ) -> Result<Value, String> {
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
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_desk::charge::{How, ReleasedBy};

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
        let merge_now = merge_message(&pr(), HEAD, false);
        assert!(
            merge_now.contains(&format!(
                "\n\ngh pr merge 7 -R acme/web --squash --match-head-commit {HEAD}\n\n"
            )),
            "{merge_now}"
        );
        assert!(!merge_now.contains("draft"), "{merge_now}");
        assert!(merge_message(&pr(), HEAD, true).contains("gh pr ready 7 -R acme/web"));
        assert!(
            merge_now.contains("Desk never merges it; you merge it now"),
            "{merge_now}"
        );
        let only = merge_goal(&pr(), HEAD, false);
        assert!(only.starts_with(&merge_now), "{only}");
        assert!(only.ends_with("change, commit and push nothing."), "{only}");
        let theirs = approved_line(&pr(), HEAD);
        assert!(!theirs.contains('\n'), "one line: {theirs}");
        assert!(
            theirs.contains(&format!(
                "ready for you to merge with gh pr merge 7 -R acme/web --squash --match-head-commit {HEAD}"
            )),
            "{theirs}"
        );
        let wake = merging_line("DES-1", &pr(), HEAD, "the person");
        assert!(
            wake.contains("; the person merges it. Once it has merged, move DES-1 to Done"),
            "{wake}"
        );
        let later = unhanded_line(&pr(), HEAD, "no checkout");
        assert!(later.starts_with(&theirs), "{later}");
        assert!(later.ends_with("(no checkout) and tries again."), "{later}");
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

    /// The session whose work it is merges what Desk approved: told while
    /// it runs, resumed while its boss still runs it, a session started
    /// for the merge once it is gone or let go of; the person's when they
    /// took it back, when it was never a boss's, or when no work is linked.
    #[test]
    fn an_approved_merge_is_its_sessions_resumed_or_started_else_the_persons() {
        let work = Uuid::new_v4();
        let charge = |boss: &str, released: Option<ReleasedBy>| Charge {
            released_at: released.map(|_| chrono::Utc::now()),
            released_by: released,
            ..Charge::new(work, boss, How::Started, None)
        };
        let ours = charge("desk", None);
        let done = charge("desk", Some(ReleasedBy::Done));
        let taken = charge("desk", Some(ReleasedBy::Person));
        let other = charge("other", None);
        let m = |c: Option<&Charge>, runs: Option<bool>| merger("desk", Some(work), c, runs);
        assert_eq!(m(Some(&ours), Some(true)), Merger::Tell(work));
        assert_eq!(m(Some(&ours), Some(false)), Merger::Resume(work));
        assert_eq!(m(Some(&ours), None), Merger::Start, "gone");
        assert_eq!(m(None, None), Merger::Start, "gone with its charge");
        assert_eq!(m(Some(&done), Some(false)), Merger::Start, "let go of");
        assert_eq!(m(Some(&done), Some(true)), Merger::Start, "let go of");
        for runs in [Some(true), Some(false), None] {
            assert_eq!(m(Some(&taken), runs), Merger::Person, "taken back");
            assert_eq!(merger("desk", None, Some(&ours), runs), Merger::Person);
        }
        assert_eq!(m(Some(&other), Some(true)), Merger::Person);
        assert_eq!(m(Some(&other), None), Merger::Person);
        assert_eq!(m(None, Some(true)), Merger::Person, "never a boss's");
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
}
