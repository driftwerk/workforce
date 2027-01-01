//! Act fully ships (DW-761) with reviews as advice (DW-841): a pull
//! request's review is recorded from its review session, as Desk reads it,
//! and never holds a merge unless the person's rules ask for one
//! ([`workforce_desk::merging`]). The session whose work it is merges its own
//! pull request once its checks pass; changes a review asks for are given
//! to it to make, and at Act fully it is told of a clean one, which it may
//! wait on.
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

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_desk::merging::{Merging, HOLD_STANDS};
use workforce_desk::model::SessionState;
use workforce_desk::plan::{self, PrRef, PrReview};
use workforce_desk::TranscriptAsk;

use super::actions::Action;
use super::github::{self, GithubAccess};
use super::tools::Bound;
use super::workspace::{self, Workspace};
use super::{AgentService, CrewHub};

pub(super) const RECORD: &str = "crew.record_review";

pub(super) const RECORD_DESCRIPTION: &str = "Record the verdict of a review session (session_id), once its turn has ended: Desk reads its final reply's REVIEW line, and checks its folder is at the pull request's head. Desk records the reviews it starts itself; this is for one you started with crew.start_session and review_of. A review is advice: it never holds a merge unless the person's rules ask for one; the session whose work it is merges.";

/// Said with a review's changes that Desk gives to no session.
pub(crate) const UNPASSED: &str =
    "Its changes were passed to no session: tell the one whose work it is (crew.nudge).";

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
    /// A turn of it is under way: read once it ends.
    Busy,
    No(String),
}

impl std::fmt::Display for Unrecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoVerdict => NO_VERDICT,
            Self::Moving => "It moved on while it was read: record it once its turn has ended.",
            Self::Busy => "It's still reviewing: record its verdict once its turn has ended.",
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

/// Where a test holds a read of a review, for a turn to begin under it.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ReadAt {
    /// A look has found it at rest, and hasn't begun to read it.
    Start,
    /// It is being read, its reply not yet.
    Reply,
}

/// What a held read says it was reached by, and waits on to go on.
#[cfg(test)]
pub(super) type ReadGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// What Desk does of a pull request green at a head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// A review is recorded at its head.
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
/// at `head`: none other, and kept while it holds work. What its reviewer
/// wrote there and never committed (its report) is filed in the
/// repository's git folder first ([`workspace::file_untracked`]), kept.
pub(crate) async fn drop_worktree(r: &workforce_desk::model::SessionView, pr: &PrRef, head: &str) {
    if !made_for(&r.cwd, pr, head) {
        return;
    }
    match workspace::file_untracked(&r.cwd).await {
        Ok(None) => {}
        Ok(Some(to)) => {
            tracing::info!(session = %r.id, to = %to.display(), "a closed review's report was filed")
        }
        Err(why) => {
            tracing::info!(session = %r.id, %why, "a closed review's report couldn't be filed; its worktree stays");
            return;
        }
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

/// What a plan's turn is told once `pr`'s review at `head` asked for
/// changes, which Desk gave ticket `key`'s session, and what `merging`
/// leaves it to do then.
pub(crate) fn changes_line(key: &str, pr: &PrRef, head: &str, merging: Option<Merging>) -> String {
    format!(
        "{key}: the review of {} at {} asked for changes; Desk gave them to {key}'s session, {}.",
        named(pr),
        short(head),
        merging.map_or("to make", Merging::told_boss)
    )
}

/// What ticket `key`'s session is told of the changes its review at
/// `head` asked for, `said` its reviewer's final reply: to make them, and
/// what `merging` lets it do then; none when its boss doesn't act fully,
/// and merging isn't spoken of.
pub(crate) fn changes_message(
    pr: &PrRef,
    head: &str,
    said: &str,
    merging: Option<Merging>,
) -> String {
    let quoted: Vec<String> = said.trim().lines().map(|l| format!("> {l}")).collect();
    format!(
        "Desk's review of {} at {} asked for changes. Its reviewer said:\n\n{}\n\n{}",
        named(pr),
        short(head),
        quoted.join("\n"),
        merging.map_or_else(
            || format!("Make them and push. {HOLD_STANDS}"),
            Merging::once_changed
        )
    )
}

/// How a session is told that Desk's review of `pr` at `head` is clean:
/// said once, as its line keeps it.
pub(crate) fn clean_said(pr: &PrRef, head: &str) -> String {
    format!("Desk's review of {} at {} is clean", named(pr), short(head))
}

/// What the session whose work `pr` is is told of its clean review at
/// `head`, with what `merging` lets it do.
pub(crate) fn clean_message(pr: &PrRef, head: &str, merging: Merging) -> String {
    format!(
        "{}: it asks for no changes. {}",
        clean_said(pr, head),
        merging.said()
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
    /// and in `kept`, the input a suggestion of it keeps. The person waits
    /// on it, so GitHub is given only so long ([`github::in_time`]).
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
        let pull = github::in_time(self.pull_now(&b.service, &r.pr)).await?;
        r.head_sha = Self::head_of(&pull)?;
        r.for_session = self
            .reviewed_work(b.service.agent_id.as_str(), &r.pr, &pull)
            .await;
        kept["review_of"]["head_sha"] = json!(r.head_sha);
        kept["review_of"]["for_session"] = json!(r.for_session);
        Ok(())
    }

    /// The session of `boss`'s whose work `pr` (`pull`, as GitHub has it)
    /// is ([`Self::worker_of`]).
    async fn reviewed_work(&self, boss: &str, pr: &PrRef, pull: &Value) -> Option<Uuid> {
        let (repo, branch) = (pull["head_repo"].as_str()?, pull["head"].as_str()?);
        self.worker_of(boss, pr, repo, branch).await
    }

    /// The session of `boss`'s whose work `pr`, from `branch` of `repo`,
    /// is, for a review of it to be kept as: the only open session on that
    /// branch, whoever runs the others; else the one still open that was
    /// started to fix or merge it. A ticket that names it shows nothing:
    /// what is kept here is taken as proof from then on.
    pub(super) async fn worker_of(
        &self,
        boss: &str,
        pr: &PrRef,
        repo: &str,
        branch: &str,
    ) -> Option<Uuid> {
        if let [one] = self.sessions_on(repo, branch).await[..] {
            if self.runs(one, boss) {
                return Some(one);
            }
        }
        let store = self.desk.store();
        let mut started = Vec::new();
        for id in store.sessions_of_pull(pr).await.unwrap_or_default() {
            let of = store.session_pull_of(id).await.ok().flatten();
            if of.is_some_and(|of| of.to_string().eq_ignore_ascii_case(&pr.to_string()))
                && self.is_open(id)
                && self.runs(id, boss)
            {
                started.push(id);
            }
        }
        match started[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Every open session on this computer whose folder has `branch` of
    /// `repo` checked out now, whoever runs it.
    pub(super) async fn sessions_on(&self, repo: &str, branch: &str) -> Vec<Uuid> {
        let mut folders = std::collections::HashMap::new();
        let mut on = Vec::new();
        for v in self.desk.list() {
            let there = match folders.get(&v.cwd) {
                Some(there) => *there,
                None => {
                    let there = workspace::on_branch(&v.cwd, repo, branch).await;
                    folders.insert(v.cwd.clone(), there);
                    there
                }
            };
            if there {
                on.push(v.id);
            }
        }
        on
    }

    /// Whether `session` is still open here.
    pub(super) fn is_open(&self, session: Uuid) -> bool {
        self.desk
            .view(session)
            .is_ok_and(|v| v.state != SessionState::Closed)
    }

    /// [`Self::changes_unpassed`] of what `session` last said, read whole,
    /// as its verdict is its last line: as Desk heard it, else (the hub
    /// started again since) from its transcript, else as its card keeps it.
    pub(crate) async fn ended_unpassed(&self, session: Uuid) -> bool {
        if !matches!(self.desk.store().pr_review_of(session).await, Ok(Some(_))) {
            return false;
        }
        let said = match self.desk.reply(session) {
            Some(heard) => Some(heard.text),
            None => self
                .desk
                .transcript_page(session, TranscriptAsk::default())
                .await
                .ok()
                .and_then(|p| Some(p.exchanges.first()?["answer"].as_str()?.to_string()))
                .filter(|said| !said.trim().is_empty())
                .or_else(|| self.desk.view(session).ok()?.last_reply),
        };
        match said {
            Some(said) => self.changes_unpassed(session, &said).await,
            None => false,
        }
    }

    /// Whether `reply`, what review session `review` ended on, asks for
    /// changes that Desk gives to no session: none is known to be the
    /// work's, or it has no plan's ticket ([`Self::sweep_reviews`]).
    pub(crate) async fn changes_unpassed(&self, review: Uuid, reply: &str) -> bool {
        if !matches!(plan::review_verdict(reply), Some((false, _))) {
            return false;
        }
        let Ok(Some(link)) = self.desk.store().pr_review_of(review).await else {
            return false;
        };
        match link.for_session {
            Some(s) => self.plan_ticket_of(s).await.is_none(),
            None => true,
        }
    }

    /// The sessions whose work a review session `boss` runs reviews while
    /// it works: each holds its ticket's slot through it.
    pub(super) async fn reviewing(&self, boss: &str) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for session in self.desk.sessions_of(boss) {
            if !self.desk.view(session).is_ok_and(|v| v.state.busy()) {
                continue;
            }
            if let Ok(Some(l)) = self.desk.store().pr_review_of(session).await {
                out.extend(l.for_session.map(|s| s.to_string()));
            }
        }
        out
    }

    /// Holds the next read of `id` to reach `at`: what is sent once it does,
    /// and what lets it go on.
    #[cfg(test)]
    pub(super) fn hold_read(
        &self,
        id: Uuid,
        at: ReadAt,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, at_it) = tokio::sync::oneshot::channel();
        let (go, gone) = tokio::sync::oneshot::channel();
        self.read_gates.lock().insert((id, at), (reached, gone));
        (at_it, go)
    }

    /// Waits here while a test holds this read ([`Self::hold_read`]).
    #[cfg(test)]
    pub(super) async fn read_held(&self, id: Uuid, at: ReadAt) {
        let gate = self.read_gates.lock().remove(&(id, at));
        if let Some((reached, go)) = gate {
            let _ = reached.send(());
            let _ = go.await;
        }
    }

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

    /// Records the verdict of review session `id` that `boss`, as
    /// `service`, runs, once its turn has ended: the review kept, and its
    /// final reply.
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
            return Err(Unrecorded::Busy);
        }
        let head = Self::head_of(&github::in_time(self.pull_now(service, &pr)).await?)?;
        let folder = match workspace::workspace_of(&v.cwd).await {
            Workspace::Repo(r) => r.head,
            _ => None,
        }
        .ok_or("Its folder's HEAD couldn't be read.")?;
        #[cfg(test)]
        self.read_held(id, ReadAt::Reply).await;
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
        let verdict = verdict_at(&reply, &folder, &head);
        // Before the verdict counts for anything: a turn begun under the read
        // has no reply yet, which says nothing of the review.
        if self
            .desk
            .view(id)
            .is_ok_and(|now| now.updated_at != v.updated_at)
        {
            return Err(Unrecorded::Moving);
        }
        let clean = verdict?;
        let review = PrReview {
            boss: boss.to_string(),
            pr,
            head_sha: head,
            clean,
            by_session: id,
            at: chrono::Utc::now(),
        };
        self.desk
            .store()
            .pr_review_put(&review)
            .await
            .map_err(|e| format!("Desk couldn't keep the review: {e}"))?;
        Ok((review, reply))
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
        let mut said = json!({
            "recorded": match review.clean {
                true => "clean",
                false => "changes",
            },
            "pull_request": named(&review.pr),
            "head_sha": review.head_sha,
        });
        let verdict = format!("REVIEW: changes {}", review.head_sha);
        if !review.clean && self.changes_unpassed(id, &verdict).await {
            said["note"] = UNPASSED.into();
        }
        Ok(said)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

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
    fn a_green_head_is_reviewed_once_and_its_review_settles_it_whatever_it_said() {
        use SessionState::*;
        let clean = review(HEAD, true);
        let changes = review(HEAD, false);
        let older = review(OLD, true);
        for at in [Reviewing::Never, Reviewing::Open, Reviewing::Ended] {
            assert_eq!(step(HEAD, Some(&clean), at), Step::Settled, "{at:?}");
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
        let told = changes_message(
            &pr(),
            HEAD,
            "The empty state is missing.\nREVIEW: changes x",
            Some(Merging::Own),
        );
        assert!(
            told.contains(
                "Its reviewer said:\n\n> The empty state is missing.\n> REVIEW: changes x\n\n"
            ),
            "{told}"
        );
        assert!(
            told.contains("any review of it the person's rules ask for is done, merge it yourself"),
            "{told}"
        );
        assert!(!told.contains("No review needs"), "{told}");
        // Its boss below Act fully, neither is told of merging.
        let told = changes_message(&pr(), HEAD, "It is missing.", None);
        assert!(told.contains("Make them and push."), "{told}");
        assert!(told.contains(HOLD_STANDS), "{told}");
        assert!(!told.contains("merge it yourself"), "{told}");
        let line = changes_line("DES-1", &pr(), HEAD, None);
        assert!(
            line.ends_with("gave them to DES-1's session, to make."),
            "{line}"
        );
        // With a rule of the person's on merging, or on hold, neither it
        // nor its boss is told a review isn't needed.
        for (merging, says, boss) in [
            (
                Merging::Rules,
                "any review of that head included",
                "what the person's rules ask for",
            ),
            (
                Merging::Held,
                "You are on hold: don't merge",
                "is on hold and merges nothing",
            ),
        ] {
            let told = changes_message(&pr(), HEAD, "It is missing.", Some(merging));
            assert!(
                told.contains("> It is missing.") && told.contains(says),
                "{told}"
            );
            assert!(!told.contains("No review needs"), "{told}");
            let line = changes_line("DES-1", &pr(), HEAD, Some(merging));
            assert!(line.contains(boss), "{line}");
        }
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
