//! Act fully ships (DW-761), end to end on a Desk whose sessions keep
//! Claude Code transcripts and a GitHub that serves `acme/web#7`:
//!
//! - a review session the boss starts on the pull request reads its head
//!   from GitHub; its verdict, read from its transcript at that head, is
//!   recorded;
//! - a verdict is recorded only from the boss's own review session, once
//!   its turn has ended, from a reply that has one, at the folder's and
//!   the pull request's head;
//! - a directive that releases need the person's OK has the boss ask them
//!   at once;
//! - a plan's ticket, end to end (DW-765): its pull request green, Desk
//!   starts its review with no model asked, records the verdict, and tells
//!   the ticket's session to merge it pinned to that head, which it may at
//!   once (DW-812); once merged the next ticket starts; changes asked for
//!   go to the ticket's session, and its next head is reviewed again;
//! - a clean review is cleared to merge only once its head's checks pass,
//!   and its session told with no boss turn; with the person's directives,
//!   one decision call first, which may hold it;
//! - Desk never merges (DW-819): no boss tool can, nor a check on the
//!   person's machines, and an approved pull request whose session is gone
//!   is merged by a session started for it, pinned to its head, tried again
//!   each look until one starts; one whose session the person took back is
//!   theirs, told in one line, with no session started.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use workforce_desk::charge::How;
use workforce_desk::crew::Party;
use workforce_desk::model::SessionView;
use workforce_desk::plan::{PrRef, PrReview};

use super::super::directives::NAME as DIRECTIVES;
use super::super::github_seen::Pull;
use super::super::review::{tests::github, NO_VERDICT, RECORD};
use super::act_fully::{git, repo};
use super::goals::{boss_over, run};
use super::plan_watch::{asked_with, names_pr, turn_ends};
use super::plans::started;
use super::unbound::UNBOUND;
use super::*;
use workforce_desk::board::TicketState;
use workforce_desk::model::SessionState;
use workforce_desk::plan::{Draft, DraftTicket, ReviewLink};
use workforce_desk::NewPlan;

const MERGED: &str = "3333333333333333333333333333333333333333";

/// The boss at Act fully, its GitHub `gh` as the person's own key, over a
/// Desk whose sessions' Claude Code transcripts are under `base`'s `home`.
async fn shipping(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    gh: &MockServer,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, MockServer) {
    shipping_with(base, pool, gh, UNBOUND).await
}

/// [`shipping`], its boss set as `oversight` says.
async fn shipping_with(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    gh: &MockServer,
    oversight: &str,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, MockServer) {
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".claude/projects/-acme-web")).unwrap();
    let mut options = options(base, installed_cli(base), not_installed(base));
    options
        .env
        .insert("HOME".into(), home.to_string_lossy().into_owned());
    let floor = workforce_desk::Floor {
        redactor: Some(Arc::new(super::inside::Hides)),
        ..Default::default()
    };
    let d = desk_on(pool, options, floor).await;
    let (overseer, crew, d, llm) =
        boss_over(base, d, oversight, gh, CancellationToken::new()).await;
    crew.read_spent_today(&crew.overseers()).await;
    // As the hub sets it at start.
    d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: base.to_path_buf(),
        ..Default::default()
    });
    eventually("Desk to know the boss is unbound", async || {
        d.boss_unbound("desk").then_some(())
    })
    .await;
    (overseer, crew, d, llm)
}

/// `acme/web` checked out at `base/web` on `dw-761`, a commit ahead of
/// `main` and pushed, and a detached worktree of it at that commit in
/// `base/web-review`: its head.
fn pull_request(base: &Path) -> String {
    let web = base.join("web");
    repo(&web, "git@github.com:acme/web.git");
    git(&web, &["checkout", "-q", "-b", "dw-761"]);
    std::fs::write(web.join("picker.ts"), "export const picker = 1;\n").unwrap();
    git(&web, &["add", "picker.ts"]);
    git(&web, &["commit", "-q", "-m", "The date picker"]);
    git(&web, &["update-ref", "refs/remotes/origin/dw-761", "HEAD"]);
    let review = base.join("web-review");
    git(
        &web,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &review.to_string_lossy(),
            "dw-761",
        ],
    );
    head_of(&web)
}

/// `dir`'s HEAD commit.
pub(super) fn head_of(dir: &Path) -> String {
    let out = crate::git_hardening::hardened_git()
        .as_std_mut()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The implementing session in `base/web`, handed to the boss.
async fn implementing(d: &Desk, overseer: &AgentService, base: &Path) -> SessionView {
    let s = new_session(d, &base.join("web"), "web").await;
    let boss = Party::manager("desk", &super::super::name_of(overseer));
    d.take_on(s.id, &boss, How::Handed, &Default::default(), &By::you())
        .await
        .unwrap();
    s
}

/// The review session the boss starts on `acme/web#7`, in `base/web-review`.
async fn reviewing(d: &Desk, overseer: &AgentService, base: &Path) -> SessionView {
    let r = run(
        overseer,
        "crew.start_session",
        json!({
            "folder": base.join("web-review").to_string_lossy(),
            "goal": "Review acme/web#7",
            "review_of": { "repo": "acme/web", "number": 7 },
            "reason": "It is ready for review.",
        }),
    )
    .await;
    assert!(r.success, "{r:?}");
    eventually("its review session", async || {
        d.list().into_iter().find(|v| v.goal == "Review acme/web#7")
    })
    .await
}

/// A session's Claude Code, as its hooks and transcript say it works.
struct Claude {
    url: String,
    transcript: PathBuf,
}

static LINE: AtomicU32 = AtomicU32::new(0);

impl Claude {
    /// Session `s` started, its transcript under `base`'s `home`.
    async fn started(base: &Path, s: uuid::Uuid) -> Self {
        let url = hook_url(base, s).await;
        let transcript = base
            .join("home/.claude/projects/-acme-web")
            .join(format!("cc-{s}.jsonl"));
        std::fs::write(&transcript, "").unwrap();
        hook(
            &url,
            json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{s}"),
                "transcript_path": transcript}),
        )
        .await;
        Self { url, transcript }
    }

    fn record(&self, line: Value) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    fn at() -> String {
        let n = LINE.fetch_add(1, Ordering::Relaxed);
        (chrono::Utc::now() + chrono::Duration::milliseconds(i64::from(n))).to_rfc3339()
    }

    /// It is asked `ask`, and works on it.
    async fn asked(&self, ask: &str) {
        self.record(
            json!({"type": "user", "uuid": uuid::Uuid::new_v4().to_string(),
            "timestamp": Self::at(), "message": {"role": "user", "content": ask}}),
        );
        hook(
            &self.url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": ask}),
        )
        .await;
    }

    /// It thinks on a line of its own that says its turn ended, as Claude
    /// Code writes a message's thinking before its reply.
    fn thinks(&self) {
        self.record(
            json!({"type": "assistant", "uuid": uuid::Uuid::new_v4().to_string(),
            "timestamp": Self::at(), "message": {"role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "thinking", "thinking": "Weighing it up", "signature": "c2ln"}]}}),
        );
    }

    /// Its turn ends replying `reply`.
    async fn replies(&self, d: &Desk, s: uuid::Uuid, reply: &str) {
        self.record(
            json!({"type": "assistant", "uuid": uuid::Uuid::new_v4().to_string(),
            "timestamp": Self::at(), "message": {"role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": reply}]}}),
        );
        hook(
            &self.url,
            json!({"hook_event_name": "Stop", "transcript_path": self.transcript,
                "last_assistant_message": reply}),
        )
        .await;
        eventually("its turn to end", async || {
            d.view(s).ok().filter(|v| !v.state.busy())
        })
        .await;
    }
}

/// What `tool` answers `input` with, as the boss: its output, or why not.
async fn said(overseer: &AgentService, tool: &str, input: Value) -> Result<Value, String> {
    let r = run(overseer, tool, input).await;
    match r.success {
        true => Ok(r.output),
        false => Err(r.error.unwrap_or_default()),
    }
}

/// Review and record: the review session reads the pull request's head
/// from GitHub, and its verdict at that head is recorded; nothing is
/// written to GitHub.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_reviewed_clean_at_its_head_is_recorded_at_that_head() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, _crew, d, _llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;

        let review = reviewing(&d, &overseer, &base).await;
        assert_eq!(
            d.store().pr_review_of(review.id).await.unwrap(),
            Some(ReviewLink {
                session: review.id,
                boss: "desk".into(),
                pr: PrRef::new("acme", "web", 7),
                head_sha: Some(head.clone()),
                for_session: Some(web.id),
                settled: false,
                recorded: false,
            }),
            "linked to the session whose branch it is"
        );
        let claude = Claude::started(&base, review.id).await;
        claude.asked("Review acme/web#7.").await;
        claude
            .replies(
                &d,
                review.id,
                &format!("It reads well and the tests cover it.\n\n`REVIEW: clean {head}`"),
            )
            .await;
        let recorded = said(
            &overseer,
            RECORD,
            json!({ "session_id": review.id.to_string() }),
        )
        .await
        .unwrap();
        assert_eq!(recorded["recorded"], "clean", "{recorded}");
        assert_eq!(recorded["head_sha"], head.as_str());
    })
    .await;
}

/// A review the boss started itself is closed once Desk records its
/// verdict, read from its reply though Claude Code wrote the thinking
/// before it on a line of its own saying the turn ended (DW-834); a
/// session it started to fix the pull request is linked to it, and closed
/// once it merged.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_the_boss_started_closes_once_its_verdict_is_recorded_and_its_fix_once_merged() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh.server).await;
        *crew.close_settle.lock() = chrono::Duration::zero();
        implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        claude.thinks();
        claude
            .replies(
                &d,
                review.id,
                &format!("It needs a test for the empty state.\n\nREVIEW: changes {head}"),
            )
            .await;
        eventually("its review closed", async || {
            d.view(review.id)
                .map_or(true, |v| v.state == SessionState::Closed)
                .then_some(())
        })
        .await;
        let recorded = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((recorded.clean, recorded.by_session), (false, review.id));

        let r = run(
            &overseer,
            "crew.start_session",
            json!({
                "folder": base.join("web-review").to_string_lossy(),
                "goal": "Add the empty state's test to acme/web#7",
                "name": "fix-web-7-review",
                "pull_request": { "repo": "acme/web", "number": 7 },
                "reason": "Its review asked for a test.",
            }),
        )
        .await;
        assert!(r.success, "{r:?}");
        let fix = eventually("the fix session", async || {
            d.list()
                .into_iter()
                .find(|v| v.name == "fix-web-7-review" && v.last_prompt.is_some())
        })
        .await;
        assert_eq!(
            d.store().session_pull_of(fix.id).await.unwrap(),
            Some(PrRef::new("acme", "web", 7)),
            "linked to the pull request it fixes"
        );
        let claude = Claude::started(&base, fix.id).await;
        claude.asked(fix.last_prompt.as_deref().unwrap()).await;
        claude.replies(&d, fix.id, "Pushed the test.").await;
        gh.merged.store(true, Ordering::SeqCst);
        crew.pull_seen(
            "acme/web",
            7,
            Pull {
                number: 7,
                merged: true,
                head: Some(head.clone()),
                ..Default::default()
            },
        );
        eventually("the fix closed once #7 merged", async || {
            d.view(fix.id)
                .map_or(true, |v| v.state == SessionState::Closed)
                .then_some(())
        })
        .await;
    })
    .await;
}

/// `acme/web#7` reviewed clean at its head for `web`'s work, by a review
/// session no longer there, and `web`'s folder moved to another branch.
async fn reviewed_for(d: &Desk, web: &SessionView, base: &Path, head: &str) -> PrRef {
    git(&base.join("web"), &["switch", "-q", "-c", "dw-762"]);
    let web7 = PrRef::new("acme", "web", 7);
    let by = uuid::Uuid::new_v4();
    let store = d.store();
    store
        .pr_review_link(
            by,
            "desk",
            &workforce_desk::plan::ReviewOf {
                pr: web7.clone(),
                head_sha: head.to_string(),
                for_session: Some(web.id),
            },
        )
        .await
        .unwrap();
    store
        .pr_review_put(&PrReview {
            boss: "desk".into(),
            pr: web7.clone(),
            head_sha: head.to_string(),
            clean: true,
            by_session: by,
            at: chrono::Utc::now(),
            cleared: false,
        })
        .await
        .unwrap();
    web7
}

/// `acme/web#7` open at `head`, its checks `state`.
fn checks_at(head: &str, state: &str) -> Pull {
    Pull {
        number: 7,
        open: true,
        head: Some(head.to_string()),
        checks: Some(state.into()),
        ..Default::default()
    }
}

/// What `session`'s line says that has `words` in it.
async fn line_says(d: &Desk, session: uuid::Uuid, words: &str) -> Option<String> {
    d.line_thread(session, None, Some(30))
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.text)
        .find(|t| t.contains(words))
}

/// A clean review whose head's checks haven't passed yet clears nothing
/// and tells no one; once GitHub says they passed, Desk keeps that and
/// tells the session whose work it was linked to, with no boss turn and,
/// the person having no directives, no decision call, though its folder
/// has moved to another branch and no plan has it; and its merge runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_is_cleared_to_merge_once_its_heads_checks_pass_with_no_boss_turn() {
    use super::decides_at_once::calls_about;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let web7 = reviewed_for(&d, &web, &base, &head).await;
        let (service, o) = crew.overseers().into_iter().next().unwrap();
        let merge = format!("gh pr merge 7 -R acme/web --squash --match-head-commit {head}");
        let cleared = async || {
            d.store()
                .pr_review_newest("desk", &web7)
                .await
                .unwrap()
                .unwrap()
                .cleared
        };

        crew.pull_seen("acme/web", 7, checks_at(&head, "pending"));
        crew.clear_reviewed(&service, &o).await;
        assert!(!cleared().await, "its checks haven't passed");
        assert!(
            line_says(&d, web.id, &merge).await.is_none(),
            "nor is its session told"
        );

        crew.pull_seen("acme/web", 7, checks_at(&head, "success"));
        crew.clear_reviewed(&service, &o).await;
        assert!(cleared().await);
        eventually("its session told to merge #7", async || {
            line_says(&d, web.id, &merge).await
        })
        .await;
        assert_eq!(
            asked_with(&llm, &["Desk approved the merge of acme/web#7"]).await,
            0,
            "no boss turn stands before the merge"
        );
        assert!(
            calls_about(&llm, "acme/web#7").await.is_empty(),
            "with no directives, no decision call"
        );
        let url = hook_url(&base, web.id).await;
        let pre = hook(
            &url,
            json!({"hook_event_name": "PreToolUse", "permission_mode": "bypassPermissions",
                "tool_name": "Bash", "tool_use_id": "toolu_merge", "tool_input": {"command": merge}}),
        )
        .await;
        assert_ne!(
            pre["hookSpecificOutput"]["permissionDecision"], "deny",
            "{pre}"
        );
    })
    .await;
}

/// With the person's directive that releases need their OK, a release's
/// clean, green pull request is put to one decision call, not a boss
/// turn: held, it stays uncleared, so its session's merge is refused, and
/// the session and the person's brief are told which directive held it,
/// once while the directives read the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_the_persons_directive_holds_is_not_cleared_and_says_which_directive() {
    use super::decides_at_once::{calls_about, decides};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let added = said(
            &overseer,
            DIRECTIVES,
            json!({ "action": "add", "text": "Releases need my OK" }),
        )
        .await
        .unwrap();
        assert!(added.to_string().contains("Releases need my OK"), "{added}");
        let web7 = reviewed_for(&d, &web, &base, &head).await;
        let about = "is about to tell a session to merge acme/web#7";
        decides(
            &llm,
            about,
            "DENY: The person's directive \"Releases need my OK\" holds it: this pull request is the release.\nINSTEAD: Wait for the person's OK.",
        )
        .await;
        let (service, o) = crew.overseers().into_iter().next().unwrap();

        crew.pull_seen("acme/web", 7, checks_at(&head, "success"));
        crew.clear_reviewed(&service, &o).await;
        let held = eventually("its session told", async || {
            line_says(&d, web.id, "Desk holds the merge of acme/web#7").await
        })
        .await;
        assert!(held.contains("Releases need my OK"), "{held}");
        crew.clear_reviewed(&service, &o).await;
        assert_eq!(calls_about(&llm, about).await.len(), 1, "one decision call");
        assert!(
            !d.store()
                .pr_review_newest("desk", &web7)
                .await
                .unwrap()
                .unwrap()
                .cleared,
            "held, it isn't cleared"
        );
        assert!(line_says(&d, web.id, "gh pr merge 7").await.is_none());
        let brief = d
            .store()
            .decisions_since("desk", chrono::Utc::now() - chrono::Duration::hours(1), 20)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.what.contains("held the merge of acme/web#7"))
            .expect("the hold recorded");
        assert!(brief.brief().contains("Releases need my OK"), "{}", brief.brief());
        assert_eq!(
            asked_with(&llm, &["Desk approved the merge of acme/web#7"]).await,
            0,
            "no boss turn"
        );
        let url = hook_url(&base, web.id).await;
        let merge = format!("gh pr merge 7 -R acme/web --squash --match-head-commit {head}");
        let pre = hook(
            &url,
            json!({"hook_event_name": "PreToolUse", "permission_mode": "bypassPermissions",
                "tool_name": "Bash", "tool_use_id": "toolu_merge", "tool_input": {"command": merge}}),
        )
        .await;
        assert_eq!(
            pre["hookSpecificOutput"]["permissionDecision"], "deny",
            "{pre}"
        );
    })
    .await;
}

/// Desk never merges: no tool its boss has at Act fully, unbound, can merge
/// a pull request, and none says one does.
#[tokio::test(flavor = "multi_thread")]
async fn no_boss_tool_can_merge_a_pull_request() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, _d, _llm) = shipping(&base, pool, &gh).await;
        let names = overseer.tools.names();
        assert!(names.iter().any(|n| n == RECORD), "at Act fully: {names:?}");
        let merging: Vec<&String> = names.iter().filter(|n| n.contains("merge")).collect();
        assert!(merging.is_empty(), "{merging:?}");
        let crew_tools = super::super::tools::ACT
            .iter()
            .chain(super::super::tools::READ.iter());
        for name in crew_tools {
            assert!(!name.contains("merge"), "{name}");
        }
        for name in &names {
            let said = overseer.tools.get(name).unwrap().description().to_string();
            assert!(!said.contains("github_merge"), "{name}: {said}");
        }
    })
    .await;
}

/// What `overseer`'s DM to the person says that has `words` in it.
async fn dm_says(overseer: &AgentService, words: &str) -> Vec<String> {
    overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.content)
        .filter(|t| t.contains(words))
        .collect()
}

/// A clean review cleared once its head's checks pass, the session whose
/// work it was gone from Desk: Desk starts a session in a worktree of this
/// computer's checkout detached at that head, told only to merge it pinned
/// there, which its merge may at once; GitHub is written nothing by Desk,
/// the person isn't told, and a later look starts no other.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_pull_request_whose_session_is_gone_gets_a_session_started_to_merge_it_pinned()
{
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let home = base.join("home");
        let head = pull_request(&home);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &home).await;
        reviewed_for(&d, &web, &home, &head).await;
        d.end(web.id, Some(By::manager("desk", "Desk", "Its work is done.")))
            .await
            .unwrap();
        d.remove_closed(web.id).await.unwrap();
        let (service, o) = crew.overseers().into_iter().next().unwrap();

        crew.pull_seen("acme/web", 7, checks_at(&head, "success"));
        crew.clear_reviewed(&service, &o).await;
        let merging = eventually("a session started to merge #7", async || {
            d.list().into_iter().find(|v| v.name == "Merge acme/web#7")
        })
        .await;
        let merge = format!("gh pr merge 7 -R acme/web --squash --match-head-commit {head}");
        assert!(merging.goal.contains(&merge), "{}", merging.goal);
        assert!(
            merging
                .goal
                .ends_with("That merge is all you do here: change, commit and push nothing."),
            "{}",
            merging.goal
        );
        assert!(
            merging
                .cwd
                .ends_with(&format!("home/web/.worktrees/merge-7-{}", &head[..7])),
            "{}",
            merging.cwd
        );
        assert_eq!(merging.branch, None);
        assert_eq!(head_of(Path::new(&merging.cwd)), head, "at its head");
        assert_eq!(
            d.charge_of(merging.id).map(|c| c.boss),
            Some("desk".to_string()),
            "its boss runs it"
        );
        let url = hook_url(&base, merging.id).await;
        let pre = hook(
            &url,
            json!({"hook_event_name": "PreToolUse", "permission_mode": "bypassPermissions",
                "tool_name": "Bash", "tool_use_id": "toolu_merge", "tool_input": {"command": merge}}),
        )
        .await;
        assert_ne!(
            pre["hookSpecificOutput"]["permissionDecision"], "deny",
            "{pre}"
        );
        assert!(dm_says(&overseer, "acme/web#7").await.is_empty());
        assert_eq!(
            asked_with(&llm, &["Desk approved the merge of acme/web#7"]).await,
            0,
            "no boss turn"
        );
        crew.clear_reviewed(&service, &o).await;
        assert_eq!(
            d.list()
                .iter()
                .filter(|v| v.name == "Merge acme/web#7")
                .count(),
            1,
            "handed once"
        );
    })
    .await;
}

/// An approved pull request whose session is gone, with no checkout of its
/// repository on this computer to start a session for its merge in: the
/// person is told once that it's ready for them, and each look tries again
/// until a session starts for it, once.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_merge_no_session_could_be_given_is_tried_again_each_look_and_said_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let away = base.join("away");
        let head = pull_request(&away);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &away).await;
        reviewed_for(&d, &web, &away, &head).await;
        d.end(web.id, Some(By::manager("desk", "Desk", "Its work is done.")))
            .await
            .unwrap();
        d.remove_closed(web.id).await.unwrap();
        let (service, o) = crew.overseers().into_iter().next().unwrap();
        let merging = || {
            d.list()
                .iter()
                .filter(|v| v.name == "Merge acme/web#7")
                .count()
        };

        crew.pull_seen("acme/web", 7, checks_at(&head, "success"));
        crew.clear_reviewed(&service, &o).await;
        let told = eventually("the person told", async || {
            dm_says(&overseer, "acme/web#7").await.into_iter().next()
        })
        .await;
        assert!(
            told.contains("couldn't give its merge to a session yet (this computer has no checkout of acme/web) and tries again"),
            "{told}"
        );
        crew.clear_reviewed(&service, &o).await;
        crew.clear_reviewed(&service, &o).await;
        assert_eq!(merging(), 0);
        assert_eq!(dm_says(&overseer, "acme/web#7").await.len(), 1, "said once");

        std::fs::rename(away.join("web"), base.join("home/web")).unwrap();
        eventually("a session started to merge #7", async || {
            crew.clear_reviewed(&service, &o).await;
            (merging() > 0).then_some(())
        })
        .await;
        crew.clear_reviewed(&service, &o).await;
        crew.clear_reviewed(&service, &o).await;
        assert_eq!(merging(), 1, "started once");
        assert_eq!(dm_says(&overseer, "acme/web#7").await.len(), 1, "said once");
    })
    .await;
}

/// The boss never merges on one of the person's machines either: a check
/// that merges a pull request is refused at Act fully, unbound, and never
/// becomes a suggestion.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_check_that_merges_a_pull_request_is_refused() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (_overseer, crew, _d, _llm) = shipping(&base, pool, &gh).await;
        let (_, o) = crew.overseers().into_iter().next().unwrap();
        let run = |command: &str| super::super::actions::Action::MachineRun {
            boss: "desk".into(),
            machine: "mac".into(),
            command: command.into(),
            cwd: None,
            timeout_secs: None,
        };
        for merge in [
            "gh pr merge 7 -R acme/web --squash",
            "cd web && gh api -X PUT repos/acme/web/pulls/7/merge",
        ] {
            assert!(
                matches!(
                    crew.gate(&run(merge), &o),
                    super::super::actions::Gate::No(why) if why == workforce_desk::plan::NEVER_MERGES
                ),
                "{merge}"
            );
        }
        assert!(matches!(
            crew.gate(&run("gh pr view 7 -R acme/web"), &o),
            super::super::actions::Gate::Run
        ));
    })
    .await;
}

/// A clean review cleared once its head's checks pass, the session whose
/// work it was taken back by the person: it is theirs, so they are told in
/// one line that it's approved and ready for them to merge, and no session
/// is started or told.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_pull_request_whose_session_was_taken_back_is_the_persons_to_merge() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let web7 = reviewed_for(&d, &web, &base, &head).await;
        d.release(web.id, &By::you()).await.unwrap();
        let before: Vec<uuid::Uuid> = d.list().iter().map(|v| v.id).collect();
        let (service, o) = crew.overseers().into_iter().next().unwrap();

        crew.pull_seen("acme/web", 7, checks_at(&head, "success"));
        crew.clear_reviewed(&service, &o).await;
        let told = eventually("the person told", async || {
            dm_says(&overseer, "acme/web#7").await.into_iter().next()
        })
        .await;
        assert!(
            told.contains(&super::super::review::approved_line(&web7, &head)),
            "{told}"
        );
        assert!(
            d.list().iter().all(|v| before.contains(&v.id)),
            "no session started"
        );
        assert!(line_says(&d, web.id, "gh pr merge 7").await.is_none());
    })
    .await;
}

/// A verdict is recorded only from the boss's own review session, once its
/// turn has ended, from a reply that has one, at the folder's and the pull
/// request's head.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_is_recorded_only_as_its_session_said_it_at_the_head() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, _crew, d, _llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let record =
            |s: uuid::Uuid| said(&overseer, RECORD, json!({ "session_id": s.to_string() }));

        let not_review = record(web.id).await.unwrap_err();
        assert!(
            not_review.starts_with("It wasn't started to review a pull request"),
            "{not_review}"
        );
        let review = reviewing(&d, &overseer, &base).await;
        let claude = Claude::started(&base, review.id).await;
        claude.asked("Review acme/web#7.").await;
        eventually("it to be at work", async || {
            d.view(review.id).ok().filter(|v| v.state.busy())
        })
        .await;
        assert_eq!(
            record(review.id).await.unwrap_err(),
            "It's still reviewing: record its verdict once its turn has ended."
        );
        claude
            .replies(&d, review.id, "Looked through it all; it reads well.")
            .await;
        assert_eq!(record(review.id).await.unwrap_err(), NO_VERDICT);

        claude.asked("End with your verdict line.").await;
        claude
            .replies(
                &d,
                review.id,
                &format!("The empty state is missing.\n**REVIEW: changes {head}**"),
            )
            .await;
        let changes = record(review.id).await.unwrap();
        assert_eq!(changes["recorded"], "changes", "{changes}");

        claude.asked("The empty state is in: review again.").await;
        claude
            .replies(
                &d,
                review.id,
                &format!("Good now.\n  REVIEW: clean {head}."),
            )
            .await;
        assert_eq!(record(review.id).await.unwrap()["recorded"], "clean");
        let newest = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert!(newest.clean);
        assert_eq!(newest.by_session, review.id);

        // Its folder moved on from the head it reviewed.
        let folder = Path::new(&review.cwd);
        std::fs::write(folder.join("later.ts"), "export {};\n").unwrap();
        git(folder, &["add", "later.ts"]);
        git(folder, &["commit", "-q", "-m", "Later"]);
        let moved = record(review.id).await.unwrap_err();
        assert!(
            moved.starts_with(&format!(
                "Its folder is at {}, the PR is at {head}",
                head_of(folder)
            )),
            "{moved}"
        );
    })
    .await;
}

/// The boss's model, scripted: once the person's directive says releases
/// need their OK, which every turn is told, it asks them at once; and
/// nothing is written to GitHub.
#[tokio::test(flavor = "multi_thread")]
async fn a_directive_that_releases_need_the_persons_ok_has_the_boss_ask_at_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        github(&gh, &head, json!(true)).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let tell = async |text: &str| {
            d.line_call(web.id, "tell", &json!({ "to": "desk", "text": text }), None)
                .await
                .unwrap();
        };

        // At Act fully, recording a review is the person's standing
        // choice, so a turn that has read a transcript still runs it.
        assert!(overseer
            .tools
            .get(RECORD)
            .unwrap()
            .standing_choice(&json!({ "session_id": web.id.to_string() })));

        let added = said(
            &overseer,
            DIRECTIVES,
            json!({ "action": "add", "text": "Releases need my OK" }),
        )
        .await
        .unwrap();
        assert!(added.to_string().contains("Releases need my OK"), "{added}");
        let ask = json!({
            "text": "acme/web#7's release is ready: it needs your OK to go out.",
            "session_id": web.id.to_string(),
            "cant_decide": "Your directive: releases need your OK.",
        });
        // At Act fully the first ask is checked against the directives
        // once, then asked.
        for _ in 0..2 {
            calls_tool_once(&llm, "Releases need my OK", "crew_ask_person", ask.clone()).await;
        }
        tell("acme/web#7 carries the release now.").await;
        let item = eventually("the person is asked", async || {
            d.store()
                .items_not_closed(Some("desk"))
                .await
                .unwrap()
                .into_iter()
                .find(|i| i.session == Some(web.id) && i.text.contains("needs your OK"))
        })
        .await;
        assert_eq!(
            item.cant_decide.as_deref(),
            Some("Your directive: releases need your OK.")
        );
    })
    .await;
}

/// GitHub as it stands for `acme/web#7` from `dw-761`: its head is what
/// `head` holds now, every check on it passes, and it merges once asked.
struct Github {
    server: MockServer,
    head: Arc<parking_lot::Mutex<String>>,
    merged: Arc<AtomicBool>,
    /// Its pull request can't be read while set.
    down: Arc<AtomicBool>,
}

impl Github {
    async fn at(head: &str) -> Self {
        let server = MockServer::start().await;
        let head = Arc::new(parking_lot::Mutex::new(head.to_string()));
        let merged = Arc::new(AtomicBool::new(false));
        let down = Arc::new(AtomicBool::new(false));
        let (h, m, gone) = (head.clone(), merged.clone(), down.clone());
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/7"))
            .respond_with(move |_: &Request| {
                if gone.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(503);
                }
                let merged = m.load(Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "number": 7, "state": if merged { "closed" } else { "open" },
                    "merged": merged, "draft": false,
                    "mergeable": true, "mergeable_state": "clean",
                    "head": {"ref": "dw-761", "sha": *h.lock(), "repo": {"full_name": "acme/web"}},
                    "base": {"ref": "main", "repo": {"full_name": "acme/web"}},
                }))
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"number": 7, "state": "open", "merged_at": null,
                 "head": {"ref": "dw-761"}, "base": {"ref": "main"}},
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(
                r"^/repos/acme/web/commits/[0-9a-f]{40}/check-runs$",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
                    {"name": "Test", "status": "completed", "conclusion": "success"},
                ]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "full_name": "acme/web", "allow_squash_merge": true, "allow_merge_commit": true,
            })))
            .mount(&server)
            .await;
        let m = merged.clone();
        Mock::given(method("PUT"))
            .and(path("/repos/acme/web/pulls/7/merge"))
            .respond_with(move |_: &Request| {
                m.store(true, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "merged": true, "sha": MERGED, "message": "Merged" }))
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Self {
            server,
            head,
            merged,
            down,
        }
    }
}

/// The boss at Act fully running a plan of two tickets in `acme/web`, one
/// at a time, its first one's session started on `dw-761` with #7 open:
/// the plan's first ticket's session.
async fn a_plan_of_two(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
    gh: &Github,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    MockServer,
    SessionView,
) {
    let one_at_a_time = format!("{UNBOUND}[oversight.work]\nparallel = 1\n");
    let (overseer, crew, d, llm) = shipping_with(base, pool, &gh.server, &one_at_a_time).await;
    *crew.close_settle.lock() = chrono::Duration::zero();
    let p = d
        .propose_plan(
            NewPlan {
                draft: Draft {
                    goal: "Ship the date picker".into(),
                    tickets: ["The date picker", "Its empty state"]
                        .into_iter()
                        .map(|title| DraftTicket {
                            title: title.into(),
                            folder: base.join("web").to_string_lossy().into_owned(),
                            ..Default::default()
                        })
                        .collect(),
                },
                board: None,
                parallel: None,
                engine: Engine::Claude,
                group: None,
                budget: None,
                result: None,
                goal_ticket: None,
            },
            &Party::manager("desk", "Desk"),
            &By::manager("desk", "Desk", "Sam asked for the date picker."),
        )
        .await
        .unwrap();
    d.approve_plan(p.summary.plan.id, 1, &By::you())
        .await
        .unwrap();
    let first = eventually("its first ticket's session", async || {
        started(&d).into_iter().find(|v| v.name == "DES-1")
    })
    .await;
    (overseer, crew, d, llm, first)
}

/// The review session Desk started of `acme/web#7` at `head`, once it is
/// linked: it is listed as it starts, just before.
async fn reviewed_by_desk(d: &Desk, head: &str) -> SessionView {
    let r = eventually("Desk to start its review", async || {
        let r = d
            .list()
            .into_iter()
            .find(|v| v.goal.starts_with("Review acme/web#7") && v.goal.contains(&head[..7]))?;
        d.store().pr_review_of(r.id).await.ok()?.map(|_| r)
    })
    .await;
    assert_eq!(r.name, "Review DES-1");
    assert_eq!(r.branch, None, "detached");
    assert!(
        r.cwd
            .ends_with(&format!(".worktrees/review-7-{}", &head[..7])),
        "{}",
        r.cwd
    );
    assert_eq!(head_of(Path::new(&r.cwd)), head, "at the head it reviews");
    r
}

/// `dw-761` a commit on, pushed, and #7 green at it: its new head.
fn pushed_again(base: &Path, gh: &Github, crew: &CrewHub, file: &str) -> String {
    let web = base.join("web");
    std::fs::write(web.join(file), "export const more = 1;\n").unwrap();
    git(&web, &["add", file]);
    git(&web, &["commit", "-q", "-m", file]);
    git(&web, &["update-ref", "refs/remotes/origin/dw-761", "HEAD"]);
    let next = head_of(&web);
    *gh.head.lock() = next.clone();
    crew.pull_seen(
        "acme/web",
        7,
        Pull {
            number: 7,
            open: true,
            head: Some(next.clone()),
            checks: Some("success".into()),
            ..Default::default()
        },
    );
    next
}

/// Whether Desk is done with `review`'s link.
async fn settled(d: &Desk, review: &SessionView) -> bool {
    d.store()
        .pr_review_of(review.id)
        .await
        .unwrap()
        .is_some_and(|l| l.settled)
}

/// Waits for `review` to be closed and its worktree removed.
async fn closed(d: &Desk, review: &SessionView) {
    eventually("the review closed and its worktree removed", async || {
        (!Path::new(&review.cwd).exists()
            && d.view(review.id)
                .map_or(true, |v| v.state == SessionState::Closed))
        .then_some(())
    })
    .await;
}

/// The ticket's lifecycle (DW-765, DW-812): its session opens #7 and CI
/// goes green; Desk starts the review with no model asked; its verdict is
/// recorded and the review closed; the ticket's session is told to merge
/// it pinned to the reviewed head, with no boss turn, and may at once;
/// once it merged, the boss moves the ticket to Done; the next ticket
/// starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_green_pull_request_is_reviewed_by_desk_merged_by_its_session_and_the_next_ticket_starts()
{
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        calls_tool_once(
            &llm,
            "#7 merged",
            "crew_move_ticket",
            json!({ "ticket": "DES-1", "state": "done", "reason": "#7 merged." }),
        )
        .await;

        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        assert_eq!(
            d.store().pr_review_of(review.id).await.unwrap(),
            Some(ReviewLink {
                session: review.id,
                boss: "desk".into(),
                pr: PrRef::new("acme", "web", 7),
                head_sha: Some(head.clone()),
                for_session: Some(first.id),
                settled: false,
                recorded: false,
            })
        );
        assert_eq!(
            asked_with(&llm, &["acme/web#7"]).await,
            0,
            "no model chose to start it"
        );

        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(
                &d,
                review.id,
                &format!("It reads well.\n\nREVIEW: clean {head}"),
            )
            .await;
        let merge = format!("gh pr merge 7 -R acme/web --squash --match-head-commit {head}");
        let told = eventually("its session told to merge #7", async || {
            d.line_thread(first.id, None, Some(30))
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text.contains(&merge))
        })
        .await;
        assert!(
            told.text.contains("Desk approved the merge of acme/web#7"),
            "{}",
            told.text
        );
        let recorded = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert!(recorded.clean);
        assert_eq!(
            (recorded.head_sha.as_str(), recorded.by_session),
            (head.as_str(), review.id)
        );
        assert_eq!(
            asked_with(&llm, &["Desk approved the merge of acme/web#7"]).await,
            0,
            "no boss turn stands before the merge"
        );
        let url = hook_url(&base, first.id).await;
        let pre = hook(
            &url,
            json!({"hook_event_name": "PreToolUse", "permission_mode": "bypassPermissions",
                "tool_name": "Bash", "tool_use_id": "toolu_merge", "tool_input": {"command": merge}}),
        )
        .await;
        assert_ne!(
            pre["hookSpecificOutput"]["permissionDecision"], "deny",
            "{pre}"
        );

        gh.merged.store(true, Ordering::SeqCst);
        crew.pull_seen(
            "acme/web",
            7,
            Pull {
                number: 7,
                merged: true,
                head: Some(head.clone()),
                ..Default::default()
            },
        );
        names_pr(&d, first.id, 7).await;
        let first = d.view(first.id).unwrap();
        turn_ends(&d, &base, &first, "Merged #7.").await;

        eventually("the next ticket to start", async || {
            started(&d).into_iter().find(|v| v.name == "DES-2")
        })
        .await;
        closed(&d, &review).await;
        let des1 = d.store().linked_tickets(&[first.id]).await.unwrap();
        assert!(
            des1.iter().all(|t| t.state == TicketState::Done),
            "{des1:?}"
        );
    })
    .await;
}

/// A review that asks for changes merges nothing: Desk gives the changes
/// to the ticket's session, and its next green head is reviewed again.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_asking_for_changes_goes_to_its_session_and_the_next_head_is_reviewed_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;

        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(
                &d,
                review.id,
                &format!("The empty state is missing.\n\nREVIEW: changes {head}"),
            )
            .await;
        let told = eventually("its session given the changes", async || {
            d.line_thread(first.id, None, Some(30))
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text.contains("asked for changes"))
        })
        .await;
        assert!(
            told.text.contains("> The empty state is missing."),
            "{}",
            told.text
        );
        assert!(
            told.text.contains("Don't merge it before then."),
            "{}",
            told.text
        );
        let recorded = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert!(!recorded.clean);
        closed(&d, &review).await;

        let next = pushed_again(&base, &gh, &crew, "empty.ts");
        let first = d.view(first.id).unwrap();
        turn_ends(&d, &base, &first, "Pushed the empty state; CI is green.").await;
        reviewed_by_desk(&d, &next).await;
        assert!(!gh.merged.load(Ordering::SeqCst), "nothing merged");
    })
    .await;
}

/// Each review asks for its changes once: a second review at the same head
/// still has its own sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_review_at_the_same_head_has_its_changes_sent_too() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        let (service, o) = crew.overseer_named("desk").unwrap();
        let (plan, _, key) = crew.plan_ticket_of(first.id).await.unwrap();
        let pr = PrRef::new("acme", "web", 7);
        let asked = async |review: uuid::Uuid, said: &str| {
            crew.changes_asked(&service, &o, review, plan, &key, first.id, &pr, &head, said)
                .await;
        };
        let (one, two) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        asked(one, "The empty state is missing.").await;
        asked(one, "The empty state is missing.").await;
        asked(two, "The error state is missing.").await;
        let told = d
            .line_thread(first.id, None, Some(30))
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.text.contains("asked for changes"))
            .map(|m| m.text)
            .collect::<Vec<_>>();
        assert_eq!(told.len(), 2, "once a review: {told:?}");
        assert!(
            told.iter()
                .any(|t| t.contains("> The error state is missing.")),
            "{told:?}"
        );
    })
    .await;
}

/// A session's own merge at Act fully reaches its boss's decision as the
/// merge class, and is decided at once with no model asked: refused while
/// no clean review with passing checks is recorded at the head it pins,
/// saying what is missing; allowed once both are (DW-812).
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_own_merge_is_decided_at_once_by_the_review_at_its_pinned_head() {
    use super::decides_at_once::{asked, behavior, calls_about};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        let decided = async |command: String| {
            tokio::time::timeout(Duration::from_secs(10), asked(&url, &command))
                .await
                .expect("decided within seconds")
                .unwrap()
        };
        let message =
            |answer: &Value| answer["hookSpecificOutput"]["decision"]["message"].to_string();
        let pinned = |at: &str| format!("gh pr merge 7 --squash --match-head-commit {at}");

        let unpinned = decided("gh pr merge 7 --squash".into()).await;
        assert_eq!(behavior(&unpinned), "deny", "{unpinned}");
        assert!(
            message(&unpinned).contains("--match-head-commit")
                && message(&unpinned).contains(workforce_desk::plan::OWN_MERGE_INSTEAD),
            "{unpinned}"
        );
        let unreviewed = decided(pinned(&head)).await;
        assert_eq!(behavior(&unreviewed), "deny", "{unreviewed}");
        assert!(
            message(&unreviewed).contains("No review of acme/web#7 is recorded yet."),
            "{unreviewed}"
        );

        let web7 = PrRef::new("acme", "web", 7);
        d.store()
            .pr_review_put(&PrReview {
                boss: "desk".into(),
                pr: web7.clone(),
                head_sha: head.clone(),
                clean: true,
                by_session: uuid::Uuid::new_v4(),
                at: chrono::Utc::now(),
                cleared: false,
            })
            .await
            .unwrap();
        let unchecked = decided(pinned(&head)).await;
        assert_eq!(behavior(&unchecked), "deny", "{unchecked}");
        assert!(
            message(&unchecked).contains("hasn't seen its checks pass there yet"),
            "{unchecked}"
        );
        assert!(d
            .store()
            .pr_review_clear("desk", &web7, &head)
            .await
            .unwrap());
        let reviewed = decided(pinned(&head)).await;
        assert_eq!(behavior(&reviewed), "allow", "{reviewed}");
        let stale = decided(pinned(MERGED)).await;
        assert_eq!(behavior(&stale), "deny", "{stale}");
        assert!(
            message(&stale).contains(&format!("recorded at {head}, not at {MERGED}")),
            "{stale}"
        );
        assert!(
            calls_about(&llm, "gh pr merge").await.is_empty(),
            "no model asked"
        );
    })
    .await;
}

/// A review whose pull request moved on while it read records nothing of
/// the head it read: it is closed, its worktree removed, and the new head
/// is reviewed once its ticket's session rests.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_of_a_head_that_moved_on_is_closed_unrecorded_and_the_new_head_reviewed() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        let next = pushed_again(&base, &gh, &crew, "more.ts");

        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(&d, review.id, &format!("Fine.\n\nREVIEW: clean {head}"))
            .await;
        closed(&d, &review).await;
        assert!(settled(&d, &review).await);
        assert_eq!(
            d.store()
                .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
                .await
                .unwrap(),
            None,
            "nothing recorded of the head it read"
        );
        let first = d.view(first.id).unwrap();
        turn_ends(&d, &base, &first, "Pushed more; CI is green.").await;
        reviewed_by_desk(&d, &next).await;
        assert!(!gh.merged.load(Ordering::SeqCst), "nothing merged");
    })
    .await;
}

/// A review Desk can't record (its pull request unreadable) is tried
/// again less often each time; after the last try its boss is told, and
/// Desk is done with it, so nothing keeps it open.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_desk_cant_record_is_given_up_its_boss_told_and_nothing_holds_it_open() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        gh.down.store(true, Ordering::SeqCst);
        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(&d, review.id, &format!("Fine.\n\nREVIEW: clean {head}"))
            .await;
        eventually("Desk to give the review up", async || {
            settled(&d, &review).await.then_some(())
        })
        .await;
        eventually("its boss told", async || {
            llm.received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .any(|r| String::from_utf8_lossy(&r.body).contains("couldn't record its review"))
                .then_some(())
        })
        .await;
        let open = d.view(review.id).unwrap();
        let held = crew.close_held(&open, "desk").await;
        assert!(
            held.as_deref()
                .is_none_or(|h| !h.contains("review isn't recorded yet")),
            "{held:?}"
        );
        assert!(!gh.merged.load(Ordering::SeqCst), "nothing merged");
    })
    .await;
}

/// A review its boss would close before Desk recorded it stays open; one
/// the person closes first is still recorded from what it said, and its
/// ticket's session told to merge it.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_closed_before_it_was_recorded_is_recorded_from_what_it_said() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        // Its turn never rests long enough for Desk to record it.
        *crew.close_settle.lock() = chrono::Duration::hours(1);
        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let unrecorded = d.view(review.id).unwrap();
        let held = crew.close_held(&unrecorded, "desk").await;
        assert!(
            held.as_deref()
                .is_some_and(|h| h.contains("review isn't recorded yet")),
            "{held:?}"
        );

        d.end(review.id, Some(By::you())).await.unwrap();
        eventually("its session told to merge #7", async || {
            d.line_thread(first.id, None, Some(30))
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text.contains(&format!("--match-head-commit {head}")))
        })
        .await;
        let recorded = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((recorded.clean, recorded.by_session), (true, review.id));
        closed(&d, &review).await;
        assert!(settled(&d, &review).await);
    })
    .await;
}

/// A review Desk started at Act fully is still recorded and closed once
/// its boss acts at a lower level, but its boss isn't told to merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_is_recorded_and_closed_after_its_boss_drops_below_act_fully_and_nothing_merges() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, _crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        write_config(
            &overseer,
            &format!(
                "{}[oversight.work]\nparallel = 1\n",
                UNBOUND.replace("level = \"full\"", "level = \"act\"")
            ),
        );

        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        closed(&d, &review).await;
        assert!(settled(&d, &review).await);
        let recorded = d
            .store()
            .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
            .await
            .unwrap()
            .unwrap();
        assert!(recorded.clean);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            asked_with(&llm, &["Desk recorded a clean review"]).await,
            0,
            "no merge is asked for below Act fully"
        );
        assert!(!gh.merged.load(Ordering::SeqCst));
    })
    .await;
}
