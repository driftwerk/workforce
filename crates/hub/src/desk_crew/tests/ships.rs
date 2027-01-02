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
//!   starts its review with no model asked and records the verdict, and
//!   the ticket's session, told its CI is green, merges it pinned to that
//!   head with no review approving it (DW-841); once merged the next ticket
//!   starts; changes asked for go to the ticket's session;
//! - a session's own merge is allowed at once once every check passed at
//!   its pin, and refused while one failed or still runs;
//! - Desk never merges: no boss tool can, nor a check on the person's
//!   machines.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use workforce_desk::charge::How;
use workforce_desk::crew::Party;
use workforce_desk::model::SessionView;
use workforce_desk::plan::PrRef;

use super::super::directives::NAME as DIRECTIVES;
use super::super::github_seen::Pull;
use super::super::hold::{Hold, Until};
use super::super::plan_watch::Untold;
use super::super::review::{tests::github, ReadAt, NO_VERDICT, RECORD, UNPASSED};
use super::act_fully::{git, repo};
use super::decides_at_once::calls_about;
use super::goals::{boss_over, run};
use super::plan_watch::{asked_with, names_pr, told_times, turn_ends};
use super::plans::started;
use super::unbound::UNBOUND;
use super::*;
use workforce_desk::board::TicketState;
use workforce_desk::merging::{hold_said, Merging};
use workforce_desk::model::SessionState;
use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind, OpenState};
use workforce_desk::plan::{Draft, DraftTicket, ReviewLink};
use workforce_desk::preference::{PrefState, MAIN};
use workforce_desk::rooms::YOU;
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
    let tools = super::standing::gh_answering(base, &[]);
    options
        .env
        .insert("PATH".into(), format!("{}:/usr/bin:/bin", tools.display()));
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

/// GitHub, as the person's own `gh` reads it under `base`, says
/// `acme/web`'s one check at `head` is `status`, concluded `conclusion`.
pub(super) fn checks_say(base: &Path, head: &str, status: &str, conclusion: &str) {
    let at = |what: &str| {
        base.join("github")
            .join(format!("repos_acme_web_commits_{head}_{what}"))
    };
    std::fs::write(
        at("check-runs?per_page=100"),
        format!(
            r#"{{"check_runs":[{{"name":"Test","status":"{status}","conclusion":{conclusion}}}]}}"#
        ),
    )
    .unwrap();
    std::fs::write(at("status"), r#"{"statuses":[]}"#).unwrap();
}

/// GitHub, as [`checks_say`] says it, has no check at `head` of
/// `acme/web#7`, which changes a runbook in a repository with no workflow
/// and nothing required: none applies.
pub(super) fn no_check_applies(base: &Path, head: &str) {
    let of = |tail: &str| format!("repos_acme_web_{tail}");
    let merge = "7".repeat(40);
    for (path, said) in [
        (
            of(&format!("commits_{head}_check-runs?per_page=100")),
            json!({ "total_count": 0, "check_runs": [] }),
        ),
        (
            of(&format!("commits_{head}_status")),
            json!({ "statuses": [] }),
        ),
        (
            of("pulls_7"),
            json!({
                "mergeable": true, "merge_commit_sha": merge, "changed_files": 1,
                "head": { "sha": head, "ref": "dw-761", "repo": { "full_name": "acme/web" } },
                "base": { "ref": "main", "repo": { "full_name": "acme/web" } },
            }),
        ),
        (
            of("pulls_7_files?per_page=100&page=1"),
            json!([{ "filename": "runbooks/restore.md" }]),
        ),
        (
            of("actions_workflows?per_page=100"),
            json!({ "total_count": 0, "workflows": [] }),
        ),
        (of("rules_branches_main?per_page=100"), json!([])),
        (of("branches_main"), json!({ "protected": false })),
        (
            "graphql".to_string(),
            json!({ "data": { "repository": {
                "merge": { "parents": { "nodes": [{ "oid": head }] } },
                "head": { "oid": head },
                "defaultBranchRef": { "target": { "oid": "8".repeat(40) } },
                "atMerge": null, "atHead": null, "atDefault": null,
            } } }),
        ),
    ] {
        std::fs::write(base.join("github").join(path), said.to_string()).unwrap();
    }
}

/// `acme/web` checked out at `base/web` on `dw-761`, a commit ahead of
/// `main` and pushed, and a detached worktree of it at that commit in
/// `base/web-review`: its head.
pub(super) fn pull_request(base: &Path) -> String {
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

/// The boss never merges on one of the person's machines either: a check
/// that merges a pull request is refused at Act fully, unbound, and never
/// becomes a suggestion.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_check_that_merges_a_pull_request_runs() {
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
                matches!(crew.gate(&run(merge), &o), super::super::actions::Gate::Run),
                "{merge}: a boss's check may merge"
            );
        }
        assert!(matches!(
            crew.gate(&run("gh pr view 7 -R acme/web"), &o),
            super::super::actions::Gate::Run
        ));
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
            branch: Some("dw-761".into()),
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
/// recorded and the review closed; the ticket's session, told its CI is
/// green, merges it pinned to that head with no review approving it, and
/// may at once; once it merged, the boss moves the ticket to Done; the next ticket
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

        names_pr(&d, first.id, 7).await;
        crew.pull_seen(
            "acme/web",
            7,
            Pull {
                number: 7,
                open: true,
                head: Some(head.clone()),
                branch: Some("dw-761".into()),
                checks: Some("success".into()),
                ..Default::default()
            },
        );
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
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let told = eventually("its session told to merge #7", async || {
            d.line_thread(first.id, None, Some(30))
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text.contains(&merge))
        })
        .await;
        assert!(
            told.text
                .contains("any review the person's rules ask for is done too"),
            "{}",
            told.text
        );
        let recorded = eventually("its review recorded", async || {
            d.store()
                .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
                .await
                .unwrap()
        })
        .await;
        assert!(recorded.clean);
        assert_eq!(
            (recorded.head_sha.as_str(), recorded.by_session),
            (head.as_str(), review.id)
        );
        checks_say(&base, &head, "completed", r#""success""#);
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
        // Told of its clean review before it merges, so nothing wakes it
        // once it has.
        told_of(&d, first.id, "is clean").await;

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
            told.text
                .contains("any review of it the person's rules ask for is done"),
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

/// What `s` was told on its line that says `words`, once it was.
async fn told_of(d: &Desk, s: uuid::Uuid, words: &str) -> String {
    eventually(&format!("it told “{words}”"), async || {
        d.line_thread(s, None, Some(30))
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.text.contains(words))
            .map(|m| m.text)
    })
    .await
}

/// Has a review of `acme/web#7` at `head` ask `first` for changes: what it
/// is told.
async fn asked_for_changes(
    crew: &Arc<CrewHub>,
    d: &Desk,
    first: &SessionView,
    head: &str,
) -> String {
    let (service, o) = crew.overseer_named("desk").unwrap();
    let (plan, _, key) = crew.plan_ticket_of(first.id).await.unwrap();
    crew.changes_asked(
        &service,
        &o,
        uuid::Uuid::new_v4(),
        plan,
        &key,
        first.id,
        &PrRef::new("acme", "web", 7),
        head,
        "The empty state is missing.",
    )
    .await;
    told_of(d, first.id, "asked for changes").await
}

/// VEL-88: a session on hold is told so when CI goes green and when a
/// review asks for changes, and by neither to merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_session_is_told_its_hold_never_to_merge() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        let directive = d
            .store()
            .directive_own(YOU, MAIN, "Releases need my OK")
            .await
            .unwrap()
            .unwrap();
        d.store()
            .hold_put(&Hold {
                session: first.id,
                boss: "desk".into(),
                owner: YOU.into(),
                directive_id: directive.id,
                question: uuid::Uuid::new_v4(),
                until: Until::Condition("the release is out".into()),
            })
            .await
            .unwrap();
        names_pr(&d, first.id, 7).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;

        let green = told_of(&d, first.id, "CI on #7's head").await;
        let changes = asked_for_changes(&crew, &d, &first, &head).await;
        for told in [&green, &changes] {
            assert!(told.contains("You are on hold: don't merge"), "{told}");
            assert!(!told.contains("merge it yourself"), "{told}");
            assert!(!told.contains("gh pr merge"), "{told}");
            assert!(!told.to_lowercase().contains("no review"), "{told}");
        }
    })
    .await;
}

/// VEL-88: with the person's rule that a merge waits for its review, kept
/// as a preference beside the starter answer that asks for checks alone,
/// neither note says a review isn't needed; both still say it may merge.
#[tokio::test(flavor = "multi_thread")]
async fn with_a_rule_that_asks_for_reviews_no_note_says_one_isnt_needed() {
    use workforce_desk::preference::{PrefScope, PrefSource, Preference};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        d.store()
            .directive_answer(YOU, MAIN, "merge", Some("checks"))
            .await
            .unwrap()
            .unwrap();
        d.store()
            .preference_put(&Preference::new(
                MAIN,
                "a session's pull request is ready to merge",
                "merge only once CI is green and any review is done",
                PrefScope::All,
                PrefSource::Said,
            ))
            .await
            .unwrap();
        names_pr(&d, first.id, 7).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;

        let green = told_of(&d, first.id, "CI on #7's head").await;
        assert!(
            green.contains(&format!(
                "gh pr merge 7 --squash --match-head-commit {head}"
            )),
            "{green}"
        );
        let changes = asked_for_changes(&crew, &d, &first, &head).await;
        for told in [&green, &changes] {
            assert!(told.contains("what the person's rules ask for"), "{told}");
            assert!(told.contains("any review"), "{told}");
            assert!(told.contains("merge it yourself"), "{told}");
            assert!(!told.to_lowercase().contains("no review"), "{told}");
        }
    })
    .await;
}

/// VEL-88: a session the person's rule has wait for its review is told
/// once that the review is clean, with what the rule still asks; one whose
/// pull request merged meanwhile isn't told of one.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_waiting_on_its_review_is_told_once_that_it_is_clean() {
    use workforce_desk::preference::{PrefScope, PrefSource, Preference};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        d.store()
            .preference_put(&Preference::new(
                MAIN,
                "a session's pull request is ready to merge",
                "merge only once CI is green and any review is done",
                PrefScope::All,
                PrefSource::Said,
            ))
            .await
            .unwrap();
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        let review = reviewed_by_desk(&d, &head).await;
        let clean = format!("Desk's review of acme/web#7 at {} is clean", &head[..7]);
        assert_eq!(told_times(&d, first.id, &clean).await, 0);

        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        claude
            .replies(
                &d,
                review.id,
                &format!("It reads well.\n\nREVIEW: clean {head}"),
            )
            .await;
        let told = told_of(&d, first.id, &clean).await;
        assert!(told.contains("any review included"), "{told}");
        assert!(told.contains("ask Desk first"), "{told}");
        closed(&d, &review).await;

        // Told again by none: not by a hub that forgot it said so.
        let (service, o) = crew.overseer_named("desk").unwrap();
        let pr = PrRef::new("acme", "web", 7);
        let tell = async |head: &str| crew.clean_told(&service, &o, first.id, &pr, head).await;
        assert_eq!(tell(&head).await, Ok(()));
        assert_eq!(told_times(&d, first.id, &clean).await, 1, "once");

        // Nor while a question about it waits on the person.
        let ask = NewItem::ask("desk", OpenKind::Ask, Some(first.id), "Merge it now?");
        let asked = d.store().item_open(&ask).await.unwrap().item().id;
        let untold = tell(MERGED).await;
        assert!(matches!(untold, Err(Untold::Person(_))), "{untold:?}");
        let answered = d
            .store()
            .item_close(asked, ClosedBy::Person, "You answered: Yes");
        assert!(answered.await.unwrap().is_some());

        // Merged since Desk last looked: GitHub is asked, not what is kept.
        crew.pull_seen(
            "acme/web",
            7,
            Pull {
                number: 7,
                open: true,
                head: Some(head.clone()),
                branch: Some("dw-761".into()),
                checks: Some("success".into()),
                ..Default::default()
            },
        );
        gh.merged.store(true, Ordering::SeqCst);
        assert_eq!(tell(MERGED).await, Ok(()));
        assert_eq!(told_times(&d, first.id, "is clean").await, 1, "merged");
    })
    .await;
}

/// Waits for enough looks that Desk would have given up on what it tries a
/// few times: 1, 2, 4 and 8 minutes apart, with looks a minute apart or more.
async fn past_its_tries(crew: &CrewHub) {
    let looks = || crew.plan_watch.lock().looks;
    let from = looks();
    eventually("looks past its last try", async || {
        (looks() >= from + 25).then_some(())
    })
    .await;
}

/// Prints why each try of a review was counted, should the test that holds
/// it fail.
struct SaysTries(Arc<CrewHub>, uuid::Uuid);

impl Drop for SaysTries {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let why = self.0.plan_watch.lock().why_tried(self.1);
            eprintln!("tries counted: [{why}]");
        }
    }
}

/// Has Postgres refuse to `doing` (`INSERT`, `UPDATE` or `DELETE`) the rows
/// of `table` that are `when`, till [`allowed`].
async fn refused(pool: &workforce_postgres::PostgresPool, doing: &str, table: &str, when: &str) {
    let sql = format!(
        "CREATE FUNCTION refuse_{table}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
         CREATE TRIGGER refuse_{table} BEFORE {doing} ON {table} FOR EACH ROW \
         WHEN ({when}) EXECUTE FUNCTION refuse_{table}();"
    );
    let client = pool.get().await.unwrap();
    client.batch_execute(&sql).await.unwrap();
}

/// Ends what [`refused`] started on `table`.
async fn allowed(pool: &workforce_postgres::PostgresPool, table: &str) {
    let sql = format!("DROP TRIGGER refuse_{table} ON {table}");
    let client = pool.get().await.unwrap();
    client.batch_execute(&sql).await.unwrap();
}

/// Waits for the boss to be asked something that says `words`.
async fn boss_told(llm: &MockServer, words: &str) {
    eventually(&format!("its boss told “{words}”"), async || {
        let asked = llm.received_requests().await.unwrap_or_default();
        let told = |r: &Request| String::from_utf8_lossy(&r.body).contains(words);
        asked.iter().any(told).then_some(())
    })
    .await;
}

/// VEL-88: a clean review its session can't be told of, as the person
/// drives it, stays unrecorded and is told once they hand it back, however
/// long they drive it, with no plan to pass it on.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_kept_back_while_the_person_drives_is_told_once_they_hand_back() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        let _says = SaysTries(crew.clone(), review.id);
        let recorded = async || {
            let link = d.store().pr_review_of(review.id).await.unwrap();
            link.unwrap().recorded
        };
        d.drive(web.id).await.unwrap();

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        past_its_tries(&crew).await;
        assert_eq!(
            crew.plan_watch.lock().why_tried(review.id),
            "",
            "none spent"
        );
        assert!(!recorded().await);
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);
        d.hand_back(web.id).await.unwrap();
        told_of(&d, web.id, "is clean").await;
        eventually("its review recorded", async || {
            recorded().await.then_some(())
        })
        .await;
        assert_eq!(told_times(&d, web.id, "is clean").await, 1, "once");
    })
    .await;
}

/// VEL-88: a clean review kept while the person drives its session outlasts
/// a GitHub that can't be read, however often: it is told once they hand
/// the session back.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_waiting_on_the_person_outlasts_failed_github_reads() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        let _says = SaysTries(crew.clone(), review.id);
        d.drive(web.id).await.unwrap();

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let pr = PrRef::new("acme", "web", 7);
        eventually("its verdict kept", async || {
            let kept = d.store().pr_review_by(review.id, &pr, &head).await;
            kept.unwrap().filter(|r| r.clean).map(|_| ())
        })
        .await;

        gh.down.store(true, Ordering::SeqCst);
        eventually("GitHub not read five times", async || {
            (crew.plan_watch.lock().tries(review.id) == 5).then_some(())
        })
        .await;
        // And once more, as long after as its tries are ever apart.
        past_its_tries(&crew).await;
        let link = d.store().pr_review_of(review.id).await.unwrap().unwrap();
        assert!(!link.settled && !link.recorded, "{link:?}");
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);

        // Read again before they hand it back: a read still failing as they
        // do would leave it to its boss.
        gh.down.store(false, Ordering::SeqCst);
        past_its_tries(&crew).await;
        d.hand_back(web.id).await.unwrap();
        told_of(&d, web.id, "is clean").await;
        eventually("its review recorded", async || {
            let link = d.store().pr_review_of(review.id).await.unwrap();
            link.unwrap().recorded.then_some(())
        })
        .await;
        assert_eq!(told_times(&d, web.id, "is clean").await, 1, "once");
    })
    .await;
}

/// VEL-88: a clean review that can never be read again, its folder gone, is
/// left to its boss from what was kept, once, and only once the person hands
/// its session back.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_that_can_never_be_read_again_is_left_to_its_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        d.drive(web.id).await.unwrap();

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let pr = PrRef::new("acme", "web", 7);
        eventually("its verdict kept", async || {
            let kept = d.store().pr_review_by(review.id, &pr, &head).await;
            kept.unwrap().filter(|r| r.clean).map(|_| ())
        })
        .await;

        // The worktree Desk made for it to read in, not the folder it was
        // started from.
        std::fs::remove_dir_all(&review.cwd).unwrap();
        eventually("its verdict not read five times", async || {
            (crew.plan_watch.lock().tries(review.id) == 5).then_some(())
        })
        .await;
        past_its_tries(&crew).await;
        let untold = "is clean, and Desk couldn't tell";
        assert_eq!(asked_with(&llm, &[untold]).await, 0, "they drive it");
        let link = d.store().pr_review_of(review.id).await.unwrap().unwrap();
        assert!(!link.settled && !link.recorded, "{link:?}");

        d.hand_back(web.id).await.unwrap();
        boss_told(&llm, untold).await;
        eventually("its review recorded", async || {
            let link = d.store().pr_review_of(review.id).await.unwrap();
            link.unwrap().recorded.then_some(())
        })
        .await;
        past_its_tries(&crew).await;
        assert_eq!(asked_with(&llm, &[untold]).await, 1, "once");
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);
    })
    .await;
}

/// VEL-88: while Act fully's budget is spent, a clean review that is kept
/// isn't read again at each look: only once it is in force again, and then
/// its session is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_isnt_read_again_while_act_fullys_budget_is_spent() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let budgeted = UNBOUND.replace(
            "anywhere = true\n",
            "anywhere = true\nbudget_usd_per_day = 200\n",
        );
        let (overseer, crew, d, _llm) = shipping_with(&base, pool, &gh.server, &budgeted).await;
        let web = implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        crew.pin_spent_today("desk", 500.0);

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let pr = PrRef::new("acme", "web", 7);
        let kept = async || d.store().pr_review_by(review.id, &pr, &head).await.unwrap();
        // Each read keeps it anew, at its own time.
        let first = eventually("its verdict kept", kept).await;
        assert!(first.clean);
        let untried = |when: &str| {
            let w = crew.plan_watch.lock();
            assert_eq!(w.why_tried(review.id), "", "{when}");
        };
        untried("no try by the time its verdict is kept");
        past_its_tries(&crew).await;
        let waiting = kept().await.unwrap().at;
        past_its_tries(&crew).await;
        assert_eq!(kept().await.unwrap().at, waiting, "not read again");
        untried("no try before GitHub is down");
        gh.down.store(true, Ordering::SeqCst);
        past_its_tries(&crew).await;
        untried("nor tried");
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);

        gh.down.store(false, Ordering::SeqCst);
        crew.pin_spent_today("desk", 0.0);
        told_of(&d, web.id, "is clean").await;
        eventually("its review recorded", async || {
            let link = d.store().pr_review_of(review.id).await.unwrap();
            link.unwrap().recorded.then_some(())
        })
        .await;
        assert!(kept().await.unwrap().at > waiting, "read afresh");
        assert_eq!(told_times(&d, web.id, "is clean").await, 1, "once");
    })
    .await;
}

/// A try counted before the verdict is first kept, here by one refused write
/// of it, is forgotten once a read keeps the verdict and telling it only waits,
/// as while Act fully's budget is spent: a later failure has all its tries.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_failed_before_the_verdict_was_kept_is_forgotten_once_it_is() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let budgeted = UNBOUND.replace(
            "anywhere = true\n",
            "anywhere = true\nbudget_usd_per_day = 200\n",
        );
        let (overseer, crew, d, _llm) =
            shipping_with(&base, pool.clone(), &gh.server, &budgeted).await;
        implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        crew.pin_spent_today("desk", 500.0);
        // Only the first write is refused: a sequence keeps what a refused
        // statement took from it.
        let client = pool.get().await.unwrap();
        client
            .batch_execute("CREATE SEQUENCE first_write")
            .await
            .unwrap();
        refused(&pool, "INSERT", "pr_reviews", "nextval('first_write') = 1").await;

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked, so the refused
        // write is its one failure.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let pr = PrRef::new("acme", "web", 7);
        let kept = async || d.store().pr_review_by(review.id, &pr, &head).await.unwrap();
        eventually("its verdict kept", kept).await;
        past_its_tries(&crew).await;
        let w = crew.plan_watch.lock();
        let why = w.why_tried(review.id);
        assert_eq!(w.tries(review.id), 0, "left over: {why}");
        assert!(why.contains("Desk couldn't keep the review"), "{why}");
    })
    .await;
}

/// A look finds a review at rest, and a turn of it begins before it is read:
/// at `at`. That is no failed read, and nothing is asked of the session; it is
/// read once the turn ends.
async fn a_turn_begun_under_a_read(at: ReadAt) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let budgeted = UNBOUND.replace(
            "anywhere = true\n",
            "anywhere = true\nbudget_usd_per_day = 200\n",
        );
        let (overseer, crew, d, _llm) = shipping_with(&base, pool, &gh.server, &budgeted).await;
        implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        crew.pin_spent_today("desk", 500.0);

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        let (reached, go) = crew.hold_read(review.id, at);
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        let clean = format!("Good.\n\nREVIEW: clean {head}");
        claude.replies(&d, review.id, &clean).await;
        tokio::time::timeout(Duration::from_secs(30), reached)
            .await
            .expect("a look reads it")
            .unwrap();
        let prompts = d.view(review.id).unwrap().prompts;
        claude.asked("Look at the picker once more.").await;
        go.send(()).unwrap();
        past_its_tries(&crew).await;
        let pr = PrRef::new("acme", "web", 7);
        let kept = async || d.store().pr_review_by(review.id, &pr, &head).await.unwrap();
        assert_eq!(kept().await, None);
        {
            let w = crew.plan_watch.lock();
            assert_eq!(w.why_tried(review.id), "", "no try");
            let nudged = w.keeps(&format!("verdict:{}:{prompts}", review.id)).0;
            assert!(!nudged, "not asked for a verdict while it works");
        }

        claude.replies(&d, review.id, &clean).await;
        eventually("its verdict kept", kept).await;
        assert_eq!(crew.plan_watch.lock().why_tried(review.id), "");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_that_turns_busy_before_it_is_read_counts_no_try() {
    a_turn_begun_under_a_read(ReadAt::Start).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_that_turns_busy_while_it_is_read_counts_no_try() {
    a_turn_begun_under_a_read(ReadAt::Reply).await;
}

/// VEL-88: a clean review kept while Act fully's budget is spent is read
/// again when its reviewer answers again: the changes it asks for by then
/// aren't missed.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_that_changes_its_verdict_is_read_while_act_fullys_budget_is_spent() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let budgeted = UNBOUND.replace(
            "anywhere = true\n",
            "anywhere = true\nbudget_usd_per_day = 200\n",
        );
        let (overseer, crew, d, _llm) = shipping_with(&base, pool, &gh.server, &budgeted).await;
        implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        crew.pin_spent_today("desk", 500.0);

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let pr = PrRef::new("acme", "web", 7);
        let kept = async || d.store().pr_review_by(review.id, &pr, &head).await.unwrap();
        let first = eventually("its verdict kept", kept).await;
        assert!(first.clean);
        past_its_tries(&crew).await;

        claude.asked("Look at the picker once more.").await;
        claude
            .replies(
                &d,
                review.id,
                &format!("One bug.\n\nREVIEW: changes {head}"),
            )
            .await;
        eventually("its new verdict kept", async || {
            kept().await.filter(|r| !r.clean)
        })
        .await;
    })
    .await;
}

/// VEL-88: a clean review its session can't be told of is left to its boss
/// after a few tries, once: with that not kept yet, only keeping it is
/// tried again.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_left_to_its_boss_is_tried_again_only_to_be_kept() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, llm) = shipping(&base, pool.clone(), &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        let recorded = async || {
            let link = d.store().pr_review_of(review.id).await.unwrap();
            link.unwrap().recorded
        };
        refused(
            &pool,
            "INSERT",
            "line_messages",
            "NEW.text LIKE '%is clean%'",
        )
        .await;
        let kept = "NEW.recorded_at IS NOT NULL";
        refused(&pool, "UPDATE", "pr_review_sessions", kept).await;

        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        // Only now: no look reads it while it rests unasked.
        *crew.close_settle.lock() = chrono::Duration::zero();
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        boss_told(&llm, "is clean, and Desk couldn't tell").await;
        past_its_tries(&crew).await;
        let told = asked_with(&llm, &["is clean, and Desk couldn't tell"]).await;
        assert_eq!(told, 1, "once");
        assert_eq!(
            crew.plan_watch.lock().tries(review.id),
            5,
            "not begun again"
        );
        assert!(!recorded().await);

        allowed(&pool, "pr_review_sessions").await;
        eventually("its review recorded", async || {
            recorded().await.then_some(())
        })
        .await;
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);
    })
    .await;
}

/// VEL-88: telling a session its review is clean is given up on in time when
/// GitHub takes what it is asked and never answers: a later look tells it.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_review_github_never_answers_about_is_given_up_on_in_time() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .with_priority(1)
            .mount(&gh.server)
            .await;
        let (service, o) = crew.overseer_named("desk").unwrap();
        let pr = PrRef::new("acme", "web", 7);
        let within = super::super::github::READ_WITHIN + Duration::from_secs(10);
        let tell = crew.clean_told(&service, &o, web.id, &pr, &head);
        let untold = tokio::time::timeout(within, tell)
            .await
            .expect("answered though GitHub isn't");
        assert!(
            matches!(&untold, Err(Untold::Failed(why)) if why.contains("didn't answer within")),
            "{untold:?}"
        );
        assert_eq!(told_times(&d, web.id, "is clean").await, 0);
    })
    .await;
}

/// VEL-88: nor does the read before it, of the head a review is recorded
/// at, wait longer on a GitHub that never answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_verdict_github_never_answers_about_is_given_up_on_in_time() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, _llm) = shipping(&base, pool, &gh.server).await;
        implementing(&d, &overseer, &base).await;
        let review = reviewing(&d, &overseer, &base).await;
        let claude = Claude::started(&base, review.id).await;
        let asked = eventually("its review asked", async || {
            d.view(review.id).ok()?.last_prompt
        })
        .await;
        claude.asked(&asked).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .with_priority(1)
            .mount(&gh.server)
            .await;
        claude
            .replies(&d, review.id, &format!("Good.\n\nREVIEW: clean {head}"))
            .await;
        let (service, _) = crew.overseer_named("desk").unwrap();
        let within = super::super::github::READ_WITHIN + Duration::from_secs(10);
        let read = crew.record_of(&service, "desk", review.id);
        let unread = tokio::time::timeout(within, read)
            .await
            .expect("answered though GitHub isn't")
            .unwrap_err();
        assert!(
            unread.to_string().contains("didn't answer within"),
            "{unread:?}"
        );
    })
    .await;
}

/// VEL-88: a session the person drives as its CI goes green isn't taken as
/// told: it is once they hand it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_green_kept_back_while_the_person_drives_is_told_once_they_hand_back() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, _crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        d.drive(first.id).await.unwrap();
        names_pr(&d, first.id, 7).await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        // Its look came as far as the review it starts once green.
        reviewed_by_desk(&d, &head).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(told_times(&d, first.id, "CI on #7's head").await, 0);

        d.hand_back(first.id).await.unwrap();
        told_of(&d, first.id, "CI on #7's head").await;
    })
    .await;
}

/// VEL-88: a review's changes kept back while the person drives the session
/// aren't taken as given to it: its boss is told Desk couldn't.
#[tokio::test(flavor = "multi_thread")]
async fn changes_kept_back_while_the_person_drives_are_left_to_the_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        let (plan, _, key) = crew.plan_ticket_of(first.id).await.unwrap();
        let (service, o) = crew.overseer_named("desk").unwrap();
        let pr = PrRef::new("acme", "web", 7);
        d.drive(first.id).await.unwrap();
        crew.changes_asked(
            &service,
            &o,
            uuid::Uuid::new_v4(),
            plan,
            &key,
            first.id,
            &pr,
            &head,
            "The error state is missing.",
        )
        .await;
        eventually("its boss told Desk couldn't", async || {
            llm.received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .any(|r| {
                    String::from_utf8_lossy(&r.body)
                        .contains("asked for changes, and Desk couldn't tell its session")
                })
                .then_some(())
        })
        .await;
        assert_eq!(
            told_times(&d, first.id, "The error state is missing.").await,
            0
        );
    })
    .await;
}

/// A hold of `session`'s on a directive of the person's, with a question
/// open for it, as `boss` keeps one until `until`.
async fn held_on(d: &Desk, session: uuid::Uuid, boss: &str, until: Until) -> Hold {
    let store = d.store();
    let directive = store.directive_own(YOU, MAIN, "Releases need my OK").await;
    let ask = NewItem::ask(boss, OpenKind::Ask, Some(session), "Merge it now?");
    let h = Hold {
        session,
        boss: boss.into(),
        owner: YOU.into(),
        directive_id: directive.unwrap().unwrap().id,
        question: store.item_open(&ask).await.unwrap().item().id,
        until,
    };
    store.hold_put(&h).await.unwrap();
    h
}

/// The person withdraws the directive `h` is for.
async fn withdrawn(d: &Desk, h: &Hold) {
    let gone = d
        .store()
        .preference_set_state(h.directive_id, PrefState::Retired)
        .await;
    assert!(gone.unwrap().is_some());
}

/// Waits for `h` to be dropped, and its question to be closed.
async fn hold_dropped(d: &Desk, h: &Hold) {
    eventually("the hold dropped, its question closed", async || {
        let kept = d.store().hold_of(h.session).await.unwrap();
        let asked = d.store().open_item(h.question).await.unwrap().unwrap();
        (kept.is_none() && asked.state == OpenState::Closed).then_some(())
    })
    .await;
}

/// VEL-88: a session held on a directive the person withdrew is told once
/// that its hold is over, with what it may do now, once they no longer
/// drive it, however long they do, and never by a hub started again; its
/// question is closed. One the person had answered is dropped with nothing
/// said, as what their answer means is its boss's to say; so is one of a
/// session that is gone, once its directive is withdrawn too.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_holds_directive_is_withdrawn_is_told_once_that_it_is_over() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        turn_ends(&d, &base, &first, "Opened #7.").await;
        d.drive(first.id).await.unwrap();
        let h = held_on(&d, first.id, "desk", Until::DirectiveWithdrawn).await;
        let over = hold_said(h.directive_id);
        assert_eq!(d.merging(first.id, "desk").await, Merging::Held);
        withdrawn(&d, &h).await;
        past_its_tries(&crew).await;
        assert_eq!(crew.plan_watch.lock().tries(h.question), 0, "none spent");
        assert_eq!(d.store().hold_of(first.id).await.unwrap(), Some(h.clone()));
        d.hand_back(first.id).await.unwrap();
        let told = told_of(&d, first.id, &over).await;
        assert!(told.contains("Merge your own pull request"), "{told}");
        assert!(!told.contains("You are on hold"), "{told}");
        hold_dropped(&d, &h).await;

        // As a hub that stopped before it dropped it finds it.
        d.store().hold_put(&h).await.unwrap();
        hold_dropped(&d, &h).await;
        assert_eq!(told_times(&d, first.id, &over).await, 1, "once");

        let h = held_on(&d, first.id, "desk", Until::PersonAnswers).await;
        let answered = d
            .store()
            .item_close(h.question, ClosedBy::Person, "You answered: Wait");
        assert!(answered.await.unwrap().is_some());
        withdrawn(&d, &h).await;
        hold_dropped(&d, &h).await;
        let over = hold_said(h.directive_id);
        assert_eq!(told_times(&d, first.id, &over).await, 0);

        let gone = held_on(&d, uuid::Uuid::new_v4(), "desk", Until::PersonAnswers).await;
        crew.sweep_holds().await;
        let kept = d.store().hold_of(gone.session).await.unwrap();
        assert_eq!(kept.as_ref(), Some(&gone), "it can be brought back");
        withdrawn(&d, &gone).await;
        hold_dropped(&d, &gone).await;
    })
    .await;
}

/// VEL-88: a session held until the person answers is still held once it
/// was closed and resumed: closing it answered nothing, though its question
/// closed with it. Its boss is told once that nothing asks them now. It ends
/// as any does, its directive withdrawn.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_the_person_hasnt_answered_survives_its_sessions_close_and_resume() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        turn_ends(&d, &base, &web, "Opened #7.").await;
        let h = held_on(&d, web.id, "desk", Until::PersonAnswers).await;
        assert_eq!(d.merging(web.id, "desk").await, Merging::Held);

        d.end(web.id, Some(By::you())).await.unwrap();
        let asked = eventually("its question closed with it", async || {
            let asked = d.store().open_item(h.question).await.unwrap().unwrap();
            (asked.state == OpenState::Closed).then_some(asked)
        })
        .await;
        assert_eq!(asked.closed_by, Some(ClosedBy::Session), "{asked:?}");
        assert_eq!(d.view(web.id).unwrap().state, SessionState::Closed);
        crew.sweep_holds().await;
        let kept = async || d.store().hold_of(web.id).await.unwrap();
        assert_eq!(kept().await.as_ref(), Some(&h), "closed");
        let unasked = "closed with no answer, so nothing asks them now";
        assert_eq!(asked_with(&llm, &[unasked]).await, 0, "it isn't open");

        eventually("it resumed", async || {
            d.resume(web.id, None, Some(By::you())).await.ok()
        })
        .await;
        crew.sweep_holds().await;
        assert_eq!(kept().await.as_ref(), Some(&h), "resumed");
        assert_eq!(d.merging(web.id, "desk").await, Merging::Held);
        // Nothing asks the person any more: its boss is told, once.
        boss_told(&llm, unasked).await;
        past_its_tries(&crew).await;
        assert_eq!(asked_with(&llm, &[unasked]).await, 1, "once");
        let asked = d.store().open_item(h.question).await.unwrap().unwrap();
        assert_eq!(asked.state, OpenState::Closed, "not opened again");

        withdrawn(&d, &h).await;
        hold_dropped(&d, &h).await;
    })
    .await;
}

/// VEL-88: nothing is said of a hold whose question closed unanswered while
/// another question asks the person about its session: only once none does.
/// What the watcher keeps of what it told a boss asks them nothing. Below
/// Act fully, where asking again moves no hold, the person is told instead
/// of its boss.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_nothing_asks_about_is_said_once_no_question_is_open_and_to_whom_can_act() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh.server).await;
        let web = implementing(&d, &overseer, &base).await;
        let key = format!("quiet:{}:1", web.id);
        crew.mark_raised("desk", &key, "web is quiet", chrono::Utc::now())
            .await;
        let again = NewItem::ask("desk", OpenKind::Ask, Some(web.id), "Ship it today?");
        let again = d.store().item_open(&again).await.unwrap().item().id;
        let h = held_on(&d, web.id, "desk", Until::PersonAnswers).await;
        let close = async |id: uuid::Uuid, by: ClosedBy| {
            let closed = d.store().item_close(id, by, "Closed by the test.").await;
            assert!(closed.unwrap().is_some());
        };
        close(h.question, ClosedBy::Session).await;
        past_its_tries(&crew).await;
        let unasked = "closed with no answer, so nothing asks them now";
        assert_eq!(asked_with(&llm, &[unasked]).await, 0, "one is open");
        close(again, ClosedBy::Person).await;
        boss_told(&llm, unasked).await;
        let todos = async || {
            let open = d.store().items_not_closed(Some("desk")).await.unwrap();
            let todo = open.into_iter().filter(|i| i.kind == OpenKind::Todo);
            todo.filter(|i| i.session == Some(web.id))
                .map(|i| i.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(todos().await, Vec::<String>::new());

        // Kept when the boss's DM was busy as it was told: the person wasn't.
        let mark = format!("unasked:{}:{}", web.id, h.question);
        crew.mark_raised("desk", &mark, "web is still on hold", chrono::Utc::now())
            .await;
        write_config(
            &overseer,
            &UNBOUND.replace("level = \"full\"", "level = \"act\""),
        );
        let raised = eventually("the person told", async || {
            let raised = todos().await;
            (!raised.is_empty()).then_some(raised)
        })
        .await;
        past_its_tries(&crew).await;
        assert_eq!(todos().await, raised, "once");
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(
            raised[0].contains("Withdraw the directive it is held for"),
            "{raised:?}"
        );
        assert_eq!(asked_with(&llm, &[unasked]).await, 1, "its boss once");
    })
    .await;
}

/// VEL-88: a session held again, on another directive, before it was told
/// that its hold is over isn't told so: it still reads as held.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_still_reads_as_held_isnt_told_its_hold_is_over() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool, &gh).await;
        let old = held_on(&d, first.id, "desk", Until::DirectiveWithdrawn).await;
        // The same question, so that no other one keeps the note back.
        let directive = d.store().directive_own(YOU, MAIN, "Ship on Fridays").await;
        let new = Hold {
            directive_id: directive.unwrap().unwrap().id,
            ..old.clone()
        };
        d.store().hold_put(&new).await.unwrap();
        withdrawn(&d, &old).await;

        let untold = crew.hold_over_said(&old).await.unwrap_err().to_string();
        assert!(untold.contains("still reads as held"), "{untold}");
        let over = hold_said(old.directive_id);
        assert_eq!(told_times(&d, first.id, &over).await, 0);
        assert_eq!(d.store().hold_of(first.id).await.unwrap(), Some(new));
    })
    .await;
}

/// VEL-88: a session held again on the question of a hold that is over, just
/// as it is told so, keeps the new hold, and its question stays open: it is
/// the new hold's now.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_that_takes_an_ended_ones_place_keeps_its_question_open() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, _llm, first) = a_plan_of_two(&base, pool.clone(), &gh).await;
        turn_ends(&d, &base, &first, "Opened #7.").await;
        let old = held_on(&d, first.id, "desk", Until::DirectiveWithdrawn).await;
        let directive = d.store().directive_own(YOU, MAIN, "Ship on Fridays").await;
        let new = Hold {
            directive_id: directive.unwrap().unwrap().id,
            ..old.clone()
        };
        // Put in the old one's place as the note that it is over is kept:
        // after Desk read the holds, before it closes the question.
        let sql = format!(
            "CREATE FUNCTION held_again() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN UPDATE boss_holds SET directive_id = '{}' WHERE session_id = '{}'; \
             RETURN NULL; END $$; \
             CREATE TRIGGER held_again AFTER INSERT ON line_messages FOR EACH ROW \
             WHEN (NEW.text LIKE '%The hold Desk kept on you%') EXECUTE FUNCTION held_again();",
            new.directive_id, first.id
        );
        let client = pool.get().await.unwrap();
        client.batch_execute(&sql).await.unwrap();
        drop(client);
        withdrawn(&d, &old).await;

        let over = hold_said(old.directive_id);
        told_of(&d, first.id, &over).await;
        past_its_tries(&crew).await;
        assert_eq!(d.store().hold_of(first.id).await.unwrap(), Some(new));
        let asked = d.store().open_item(old.question).await.unwrap().unwrap();
        assert_eq!(asked.state, OpenState::Open, "{asked:?}");
        assert_eq!(d.merging(first.id, "desk").await, Merging::Held);
        assert_eq!(told_times(&d, first.id, &over).await, 1, "once");
    })
    .await;
}

/// VEL-88: a session that can't be told its hold is over is tried a few
/// times, twice as long apart each time; then its boss is told to, once,
/// and its question closed before the hold is dropped, however long that
/// takes to keep. The person is told when that boss isn't on here, by the
/// main boss when its group has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_whose_session_cant_be_told_it_is_over_is_left_to_its_boss_or_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (_overseer, crew, d, llm, first) = a_plan_of_two(&base, pool.clone(), &gh).await;
        let note = "NEW.text LIKE '%The hold Desk kept on you%'";
        refused(&pool, "INSERT", "line_messages", note).await;
        refused(&pool, "DELETE", "boss_holds", "true").await;
        let h = held_on(&d, first.id, "desk", Until::DirectiveWithdrawn).await;
        let began = std::time::Instant::now();
        withdrawn(&d, &h).await;
        eventually("its question closed", async || {
            let asked = d.store().open_item(h.question).await.unwrap().unwrap();
            (asked.state == OpenState::Closed).then_some(())
        })
        .await;
        // 1, 2, 4 and 8 minutes between its five tries.
        assert!(
            began.elapsed() >= crew.timing.minute * 15,
            "{:?}",
            began.elapsed()
        );
        let over = hold_said(h.directive_id);
        assert_eq!(told_times(&d, first.id, &over).await, 0);
        boss_told(&llm, "the directive it was for was withdrawn").await;
        past_its_tries(&crew).await;
        let told = asked_with(&llm, &["the directive it was for was withdrawn"]).await;
        assert_eq!(told, 1, "once");
        assert_eq!(
            crew.plan_watch.lock().tries(h.question),
            5,
            "not begun again"
        );
        assert_eq!(d.store().hold_of(first.id).await.unwrap(), Some(h.clone()));
        allowed(&pool, "boss_holds").await;
        hold_dropped(&d, &h).await;

        let beside = new_session(&d, &base.join("web"), "beside").await;
        // In a group whose boss isn't on here either.
        d.change_layout(|l| {
            let beside = workforce_desk::session_item(beside.id);
            l.create("acme", "Acme", &[], None)?
                .put(&beside, "acme", None)
        })
        .await
        .unwrap();
        d.bound_groups_read(["acme".to_string()], chrono::Utc::now());
        assert!(crew.overseer_of_session(beside.id).is_none());
        let h = held_on(&d, beside.id, "elsewhere", Until::DirectiveWithdrawn).await;
        assert!(crew.hold_untold(&h, "its boss isn't running here").await);
        let theirs = d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(
            theirs.iter().any(|i| i.kind == OpenKind::Todo
                && i.session == Some(beside.id)
                && i.text
                    .contains("Tell beside it may go on, within your rules on merging")),
            "{theirs:?}"
        );
    })
    .await;
}

/// VEL-88: with two open sessions on the branch, whoever runs them, Desk
/// doesn't guess whose work a review is: it starts none and tells the boss
/// why, and once one is left the review is kept as that one's.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_is_started_only_once_one_session_is_shown_to_own_its_pull_request() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, _crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        let beside = new_session(&d, &base.join("web"), "beside").await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        d.take_on(
            beside.id,
            &boss,
            How::Taken,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        turn_ends(&d, &base, &beside, "Looked around.").await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;
        eventually("the boss told why no review started", async || {
            (asked_with(&llm, &["acme/web#7", "Desk can't tell whose work it is"]).await >= 1)
                .then_some(())
        })
        .await;
        assert!(d
            .list()
            .iter()
            .all(|v| !v.goal.starts_with("Review acme/web#7")));

        // Taken back by the person, it is still there: nothing changes.
        d.release(beside.id, &By::you()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(d
            .list()
            .iter()
            .all(|v| !v.goal.starts_with("Review acme/web#7")));

        d.end(beside.id, Some(By::you())).await.unwrap();
        let review = reviewed_by_desk(&d, &head).await;
        let link = d.store().pr_review_of(review.id).await.unwrap().unwrap();
        assert_eq!(link.for_session, Some(first.id));
    })
    .await;
}

/// VEL-88: a review the boss starts while two open sessions share the
/// branch is kept as nobody's work, though one's ticket names the pull
/// request, and its changes are said to be passed to no session. One
/// started to fix the pull request is its worker, as Desk recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_the_boss_starts_with_two_sessions_on_the_branch_is_kept_as_nobodys_work() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = Github::at(&head).await;
        let (overseer, crew, d, llm, first) = a_plan_of_two(&base, pool, &gh).await;
        // Desk records a review's verdict and closes it once it rested this
        // long: past this test, which ends the review's turn itself.
        *crew.close_settle.lock() = chrono::Duration::hours(1);
        let beside = new_session(&d, &base.join("web"), "beside").await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        d.take_on(
            beside.id,
            &boss,
            How::Taken,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        let (_, ticket, _) = crew.plan_ticket_of(first.id).await.unwrap();
        let link = workforce_desk::board::Link::Pr {
            number: 7,
            url: "https://github.com/acme/web/pull/7".into(),
        };
        d.store()
            .put_link(ticket, &link, chrono::Utc::now())
            .await
            .unwrap();
        turn_ends(&d, &base, &beside, "Looked around.").await;
        turn_ends(&d, &base, &first, "Opened #7; CI is green.").await;

        let review = reviewing(&d, &overseer, &base).await;
        let kept = d.store().pr_review_of(review.id).await.unwrap().unwrap();
        assert_eq!(kept.for_session, None);
        let changes = format!("It is missing.\n\nREVIEW: changes {head}");
        assert!(crew.changes_unpassed(review.id, &changes).await);
        let clean = format!("It reads well.\n\nREVIEW: clean {head}");
        assert!(!crew.changes_unpassed(review.id, &clean).await);

        // Its reply not heard by this Desk (the hub started again since) is
        // read whole from its transcript, past what its card keeps.
        let long = format!("{}\n\n{changes}", "The empty state is missing. ".repeat(60));
        let claude = Claude::started(&base, review.id).await;
        claude.record(
            json!({"type": "user", "uuid": uuid::Uuid::new_v4().to_string(),
            "timestamp": Claude::at(), "message": {"role": "user", "content": "Review it."}}),
        );
        claude.record(
            json!({"type": "assistant", "uuid": uuid::Uuid::new_v4().to_string(),
            "timestamp": Claude::at(), "message": {"role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": long}]}}),
        );
        assert!(d.reply(review.id).is_none());
        assert!(crew.ended_unpassed(review.id).await);
        std::fs::remove_file(&claude.transcript).unwrap();

        // A boss in the classic loop is told so, however it hears of the
        // turn's end: a reply whose verdict is past what its card keeps.
        crew.focused_turn_ends();
        let ended = turn_ends(&d, &base, &review, &long).await;
        let notice = crew.turn_end_notice(&ended).await;
        assert!(notice.contains(UNPASSED), "{notice}");
        eventually("its focused call told", async || {
            calls_about(&llm, UNPASSED).await.into_iter().next()
        })
        .await;
        let other = crew.turn_end_notice(&d.view(first.id).unwrap()).await;
        assert!(!other.contains(UNPASSED), "{other}");

        let pr = PrRef::new("acme", "web", 7);
        assert_eq!(
            crew.worker_of("desk", &pr, "acme/web", "dw-761").await,
            None
        );
        d.store()
            .session_pull_link(beside.id, "desk", &pr)
            .await
            .unwrap();
        assert_eq!(
            crew.worker_of("desk", &pr, "acme/web", "dw-761").await,
            Some(beside.id)
        );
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
/// merge class, and is decided at once with no model asked and no review
/// recorded: allowed once every check passed at the head it pins; refused
/// while one failed, still runs, or it pins none, saying why (DW-841).
/// While the person has a standing order, a green one is the boss's to
/// decide by it, and it holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_own_merge_is_decided_at_once_by_the_checks_at_its_pinned_head() {
    use super::decides_at_once::{asked, behavior, calls_about, decides};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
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

        std::fs::write(
            base.join("github/repos_acme_web_pulls_7"),
            format!(r#"{{"head":{{"sha":"{head}"}}}}"#),
        )
        .unwrap();
        let unread = decided("gh pr merge 7 --squash".into()).await;
        assert_eq!(
            behavior(&unread),
            "allow",
            "checks GitHub can't say are no reason to refuse: {unread}"
        );
        std::fs::write(
            base.join(format!(
                "github/repos_acme_web_commits_{head}_check-runs?per_page=100"
            )),
            r#"{"check_runs":[]}"#,
        )
        .unwrap();
        std::fs::write(
            base.join(format!("github/repos_acme_web_commits_{head}_status")),
            r#"{"statuses":[]}"#,
        )
        .unwrap();
        let none = decided("gh pr merge 7 --squash".into()).await;
        assert_eq!(behavior(&none), "deny", "no check ran: {none}");
        assert!(
            message(&none).contains("No checks have reported")
                && message(&none).contains("Desk can't tell whether any applies"),
            "GitHub says neither what it changes nor its workflows: {none}"
        );
        checks_say(&base, &head, "in_progress", "null");
        for form in [
            "gh pr merge 7 --rebase --admin",
            "gh api -X PUT repos/acme/web/pulls/7/merge",
        ] {
            let unpinned = decided(form.into()).await;
            assert_eq!(behavior(&unpinned), "deny", "{form}: {unpinned}");
            assert!(
                message(&unpinned).contains("still running")
                    && message(&unpinned).contains(workforce_desk::plan::MERGE_INSTEAD),
                "{form}: {unpinned}"
            );
        }
        let running = decided(pinned(&head)).await;
        assert_eq!(behavior(&running), "deny", "{running}");
        assert!(message(&running).contains("still running"), "{running}");
        checks_say(&base, &head, "completed", r#""failure""#);
        let red = decided(pinned(&head)).await;
        assert_eq!(behavior(&red), "deny", "{red}");
        assert!(
            message(&red).contains(&format!("Checks failed on acme/web#7 at {head}: Test.")),
            "{red}"
        );
        checks_say(&base, &head, "completed", r#""success""#);
        let green = decided(pinned(&head)).await;
        assert_eq!(behavior(&green), "allow", "{green}");
        for form in [
            "gh pr merge 7 --rebase --admin",
            "gh api -X PUT repos/acme/web/pulls/7/merge",
        ] {
            let any = decided(form.into()).await;
            assert_eq!(behavior(&any), "allow", "{form}: {any}");
        }
        assert_eq!(
            d.store()
                .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
                .await
                .unwrap(),
            None,
            "no review is recorded"
        );
        assert!(
            calls_about(&llm, "gh pr merge").await.is_empty(),
            "no model asked"
        );

        d.store()
            .item_open(&workforce_desk::open_item::NewItem::ask(
                "desk",
                workforce_desk::open_item::OpenKind::Order,
                None,
                "Merge nothing until I say so.",
            ))
            .await
            .unwrap();
        decides(
            &llm,
            "gh pr merge",
            "DENY: the person's order holds every merge\nINSTEAD: wait until they say so",
        )
        .await;
        let held = decided(pinned(&head)).await;
        assert_eq!(behavior(&held), "deny", "{held}");
        assert!(message(&held).contains("order holds every merge"), "{held}");
        let calls = calls_about(&llm, "gh pr merge").await;
        assert_eq!(calls.len(), 1, "decided by it");
        assert!(
            calls[0].contains("no review of its work is recorded"),
            "{}",
            calls[0]
        );

        // Reviewed clean at that head, the boss is told so as it decides.
        let pr = PrRef::new("acme", "web", 7);
        let review = uuid::Uuid::new_v4();
        d.store()
            .pr_review_link(
                review,
                "desk",
                &workforce_desk::plan::ReviewOf {
                    pr: pr.clone(),
                    head_sha: head.clone(),
                    for_session: Some(web.id),
                },
            )
            .await
            .unwrap();
        d.store()
            .pr_review_put(&workforce_desk::plan::PrReview {
                boss: "desk".into(),
                pr,
                head_sha: head.clone(),
                clean: true,
                by_session: review,
                at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        decided(pinned(&head)).await;
        let facts = format!("the newest review recorded of acme/web#7 is clean, at head {head}");
        assert!(
            calls_about(&llm, "gh pr merge")
                .await
                .iter()
                .any(|c| c.contains(&facts)),
            "{facts}"
        );

        // A hold its answered question ended: their answer may not have
        // reached the boss, so it is told of both.
        let h = held_on(&d, web.id, "desk", Until::PersonAnswers).await;
        let answered = d
            .store()
            .item_close(h.question, ClosedBy::Person, "You answered: Wait");
        assert!(answered.await.unwrap().is_some());
        let facts = crew.merge_facts("desk", web.id).await;
        assert!(
            facts.contains("on hold until the person answered")
                && facts.contains("You answered: Wait"),
            "{facts}"
        );

        // DW-1222: with no check that applies, it is told so, never left to
        // think they passed.
        no_check_applies(&base, &head);
        let unchecked = decided(pinned(&head)).await;
        assert_eq!(behavior(&unchecked), "deny", "{unchecked}");
        let calls = calls_about(&llm, "no check applies to what acme/web#7 changes").await;
        assert_eq!(calls.len(), 1, "told that none applies");
        assert!(
            calls[0].contains("none passed and none is still to come"),
            "{}",
            calls[0]
        );
    })
    .await;
}

/// DW-1222: a session's own merge that no check applies to is allowed at
/// once, with no model asked, and that is the reason kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_own_merge_no_check_applies_to_is_allowed_saying_so() {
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
        no_check_applies(&base, &head);
        let since = chrono::Utc::now();
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let answer = tokio::time::timeout(Duration::from_secs(10), asked(&url, &merge))
            .await
            .expect("decided within seconds")
            .unwrap();
        assert_eq!(behavior(&answer), "allow", "{answer}");
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());
        let kept = eventually("its decision in the audit", async || {
            let rows = d.store().decisions_since("desk", since, 50).await.unwrap();
            rows.into_iter().find(|r| r.session == Some(web.id))
        })
        .await;
        let none = "no check applies to what acme/web#7 changes";
        assert!(kept.why.starts_with(none), "{kept:?}");
    })
    .await;
}

/// What the boss, or Desk for it, answers `command`, asked at `url`.
async fn answered(url: &str, command: &str) -> Value {
    let asked = super::decides_at_once::asked(url, command);
    tokio::time::timeout(Duration::from_secs(20), asked)
        .await
        .expect("decided within seconds")
        .unwrap()
}

/// Whether `answer` allows its request, and the words of one that doesn't.
fn said_of(answer: &Value) -> (Value, String) {
    let words = &answer["hookSpecificOutput"]["decision"]["message"];
    (
        super::decides_at_once::behavior(answer),
        words.as_str().unwrap_or_default().to_string(),
    )
}

/// A preference of the person's for every session: when `when`, `then`.
fn prefers(when: &str, then: &str) -> workforce_desk::preference::Preference {
    use workforce_desk::preference::{PrefScope, PrefSource, Preference};
    Preference::new(MAIN, when, then, PrefScope::All, PrefSource::Said)
}

/// VEL-94: a held session's merge is refused for its hold, its checks
/// passed or not and whatever else it runs, with no model asked that might
/// allow it. With the hold over, and no rule, a green one is allowed at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_sessions_green_merge_is_refused_for_its_hold_with_no_model_asked() {
    use super::decides_at_once::decides;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        decides(&llm, "gh pr merge", "ALLOW: every check passed").await;
        let h = held_on(
            &d,
            web.id,
            "desk",
            Until::Condition("the release is out".into()),
        )
        .await;
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        for command in [merge.clone(), format!("make docs && {merge}")] {
            let (did, why) = said_of(&answered(&url, &command).await);
            assert_eq!(did, "deny", "held, it merges nothing: {command}");
            assert!(
                why.contains("on hold for the person's directive"),
                "{command}: {why}"
            );
            assert!(
                why.contains("until Desk tells you the hold is over"),
                "{why}"
            );
        }
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());

        d.store().hold_end(web.id).await.unwrap();
        withdrawn(&d, &h).await;
        let (did, why) = said_of(&answered(&url, &merge).await);
        assert_eq!(did, "allow", "{why}");
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());
    })
    .await;
}

/// VEL-94: a hold stops a merge, never reading: a held session's search for
/// the words is allowed at once, and a command Desk can't tell merges
/// nothing is refused as just that, not as a merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_session_still_reads_what_mentions_a_merge() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        held_on(
            &d,
            web.id,
            "desk",
            Until::Condition("the release is out".into()),
        )
        .await;
        let (did, why) = said_of(&answered(&url, "grep -rn 'gh pr merge' docs").await);
        assert_eq!(did, "allow", "held, it still reads: {why}");
        let commit = "git commit -m 'Fix the gh pr merge gate'";
        let (did, why) = said_of(&answered(&url, commit).await);
        assert_eq!(did, "deny", "{why}");
        assert!(why.contains("can't tell that this merges nothing"), "{why}");
        assert!(why.contains("put that text in a file"), "{why}");
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());
    })
    .await;
}

/// VEL-94: while Desk can't read whether a session is held, its green merge
/// isn't allowed at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_green_merge_isnt_allowed_at_once_while_its_hold_cant_be_read() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool.clone(), &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let client = pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO boss_holds (session_id, boss, owner, directive_id, question, until) \
                 VALUES ($1, 'desk', 'you', $1, $1, 'someday')",
                &[&web.id],
            )
            .await
            .unwrap();
        let (did, why) = said_of(&answered(&url, &merge).await);
        assert_eq!(did, "deny", "its hold can't be read");
        assert!(
            why.contains("couldn't read whether this session is on hold"),
            "{why}"
        );
        client
            .execute("DELETE FROM boss_holds WHERE session_id = $1", &[&web.id])
            .await
            .unwrap();
        let (did, why) = said_of(&answered(&url, &merge).await);
        assert_eq!(did, "allow", "{why}");
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());
    })
    .await;
}

/// VEL-94: a saved preference that covers the session and may ask for more
/// than passed checks, in words Desk doesn't look for too, has its boss
/// decide a green merge, that preference in front of it: never allowed at
/// once, and never refused for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_preference_that_asks_for_more_has_the_boss_decide_a_green_merge() {
    use super::decides_at_once::decides;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let rule = prefers("a PR is ready", "it needs a second pair of eyes");
        d.store().preference_put(&rule).await.unwrap();
        decides(&llm, "gh pr merge", "ALLOW: Sam looked at it").await;
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let (did, why) = said_of(&answered(&url, &merge).await);
        let calls = calls_about(&llm, "gh pr merge").await;
        assert_eq!(calls.len(), 1, "its boss decides it");
        assert!(calls[0].contains("may bear on this merge"), "{}", calls[0]);
        assert!(calls[0].contains("second pair of eyes"), "{}", calls[0]);
        assert_eq!(did, "allow", "as its boss decided: {why}");
    })
    .await;
}

/// VEL-94: so too a merge that isn't classed as one: a connector's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_preference_that_asks_for_more_has_the_boss_decide_a_connectors_merge() {
    use super::decides_at_once::decides;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        let rule = prefers("a PR is ready", "it needs a second pair of eyes");
        d.store().preference_put(&rule).await.unwrap();
        decides(
            &llm,
            "merge_pull_request",
            "DENY: nobody looked at it\nINSTEAD: wait",
        )
        .await;
        let body = json!({"hook_event_name": "PermissionRequest",
            "tool_name": "mcp__github__merge_pull_request",
            "tool_input": {"owner": "acme", "repo": "web", "pullNumber": 7}});
        let (did, _) = said_of(&hook(&url, body).await);
        let calls = calls_about(&llm, "merge_pull_request").await;
        assert_eq!(calls.len(), 1, "its boss decides a connector's merge");
        assert!(calls[0].contains("second pair of eyes"), "{}", calls[0]);
        assert_eq!(did, "deny");
    })
    .await;
}

/// VEL-94: with no hold, a preference that asks for passed checks alone, or
/// one for another repository, stops no green merge: it is allowed at once,
/// with no model asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_green_merge_no_rule_asks_more_of_is_still_allowed_at_once() {
    use workforce_desk::preference::PrefScope;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, _crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let green = prefers(
            "a session wants to merge with CI red",
            "make it wait for green",
        );
        d.store().preference_put(&green).await.unwrap();
        let mut elsewhere = prefers("a pull request is ready", "have it reviewed first");
        elsewhere.scope = PrefScope::Repo("globex/api".into());
        d.store().preference_put(&elsewhere).await.unwrap();
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let (did, why) = said_of(&answered(&url, &merge).await);
        assert_eq!(did, "allow", "{why}");
        assert!(calls_about(&llm, "gh pr merge").await.is_empty());
    })
    .await;
}

/// VEL-94: a hold given while its boss decides a merge refuses it all the
/// same, the boss's own allow beside that call and the call's answer alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_given_while_its_merge_is_decided_refuses_it_whatever_the_boss_says() {
    use super::super::actions::Action;
    use wiremock::matchers::body_string_contains;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let order = NewItem::ask("desk", OpenKind::Order, None, "Keep the changelog short.");
        d.store().item_open(&order).await.unwrap();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(super::super::decide::MARK))
            .and(body_string_contains("gh pr merge"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(8))
                    .set_body_json(json!({
                        "id": "d1", "object": "chat.completion", "model": "mock",
                        "choices": [{"index": 0, "message": {"role": "assistant",
                            "content": "ALLOW: every check passed"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                    })),
            )
            .with_priority(1)
            .mount(&llm)
            .await;
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        let asked = super::decides_at_once::asked(&url, &merge);
        eventually("its boss asked", async || {
            (!calls_about(&llm, "gh pr merge").await.is_empty()).then_some(())
        })
        .await;
        held_on(
            &d,
            web.id,
            "desk",
            Until::Condition("the release is out".into()),
        )
        .await;
        let approval = d.view(web.id).unwrap().pending.expect("it waits").id;
        let allow = Action::Approve {
            session: web.id,
            approval,
        };
        let by = crew.by_overseer("Its checks passed.").unwrap();
        let refused = crew.perform(&allow, by).await;
        let why = refused.expect_err("held, its boss's own allow isn't done");
        assert!(why.contains("on hold for the person's directive"), "{why}");
        let answer = tokio::time::timeout(Duration::from_secs(30), asked)
            .await
            .expect("decided")
            .unwrap();
        let (did, why) = said_of(&answer);
        assert_eq!(did, "deny", "held since it was asked");
        assert!(why.contains("on hold for the person's directive"), "{why}");
    })
    .await;
}

/// VEL-94: the boss deciding a merge is told of each review still running
/// of what it merges, and its head, beside the newest one recorded: one for
/// the session's work, and one the merge alone names.
#[tokio::test(flavor = "multi_thread")]
async fn the_boss_deciding_a_merge_is_told_of_a_review_still_running_and_its_head() {
    use super::decides_at_once::decides;
    use workforce_desk::plan::{PrReview, ReviewOf};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let head = pull_request(&base);
        let gh = MockServer::start().await;
        super::super::github::tests::no_writes(&gh).await;
        let (overseer, crew, d, llm) = shipping(&base, pool, &gh).await;
        let web = implementing(&d, &overseer, &base).await;
        let url = hook_url(&base, web.id).await;
        checks_say(&base, &head, "completed", r#""success""#);
        let order = NewItem::ask("desk", OpenKind::Order, None, "Keep the changelog short.");
        d.store().item_open(&order).await.unwrap();
        decides(&llm, "gh pr merge", "DENY: not yet\nINSTEAD: wait").await;

        let pr = PrRef::new("acme", "web", 7);
        let (old, other) = ("a".repeat(40), "b".repeat(40));
        let verdict = |head: &str, by: uuid::Uuid| PrReview {
            boss: "desk".into(),
            pr: pr.clone(),
            head_sha: head.into(),
            clean: true,
            by_session: by,
            at: chrono::Utc::now(),
        };
        let earlier = verdict(&old, uuid::Uuid::new_v4());
        d.store().pr_review_put(&earlier).await.unwrap();
        // Each at work on its turn: Desk reads no verdict of it yet.
        // Under way before it is linked: Desk never sees it at rest.
        let mut reviews = Vec::new();
        for (name, at, for_session) in [
            ("its review", &head, Some(web.id)),
            ("another", &other, None),
        ] {
            let r = new_session(&d, &base.join("web-review"), name).await;
            let of = ReviewOf {
                pr: pr.clone(),
                head_sha: at.clone(),
                for_session,
            };
            let begun = json!({"hook_event_name": "UserPromptSubmit", "prompt": "Review it."});
            hook(&hook_url(&base, r.id).await, begun).await;
            d.store().pr_review_link(r.id, "desk", &of).await.unwrap();
            reviews.push(r.id);
        }
        let merge = format!("gh pr merge 7 --squash --match-head-commit {head}");
        answered(&url, &merge).await;
        let calls = calls_about(&llm, "gh pr merge").await;
        let running = |at: &str| format!("a review of acme/web#7 at head {at} is still running");
        for at in [&head, &other] {
            assert!(
                calls.iter().any(|c| c.contains(&running(at))),
                "{}: {calls:?}",
                running(at)
            );
        }
        let newest = format!("the newest review recorded of acme/web#7 is clean, at head {old}");
        assert!(calls.iter().any(|c| c.contains(&newest)), "{newest}");

        // So too one that names its pull request by its branch alone, and a
        // connector's: no link to this session's work says it is #7.
        let branch = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(base.join("web"))
            .output()
            .unwrap();
        let branch = String::from_utf8(branch.stdout).unwrap();
        let open = format!(
            "repos/acme/web/pulls?state=open&per_page=1&head=acme:{}",
            branch.trim()
        );
        std::fs::write(
            base.join("github").join(open.replace('/', "_")),
            json!([{"number": 7, "head": {"sha": head}}]).to_string(),
        )
        .unwrap();
        decides(&llm, "merge_pull_request", "DENY: not yet\nINSTEAD: wait").await;
        answered(&url, "gh pr merge --squash --delete-branch").await;
        let body = json!({"hook_event_name": "PermissionRequest",
            "tool_name": "mcp__github__merge_pull_request",
            "tool_input": {"owner": "acme", "repo": "web", "pullNumber": 7}});
        hook(&url, body).await;
        for about in ["--delete-branch", "merge_pull_request"] {
            let calls = calls_about(&llm, about).await;
            assert!(
                calls.iter().any(|c| c.contains(&running(&other))),
                "{about}: {calls:?}"
            );
        }

        // Its verdict said, it runs no more.
        let said = verdict(&head, reviews[0]);
        d.store().pr_review_put(&said).await.unwrap();
        let facts = crew.merge_facts("desk", web.id).await;
        assert!(!facts.contains(&running(&head)), "{facts}");
        assert!(facts.contains(&format!("clean, at head {head}")), "{facts}");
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
        // Pushed again while it reviews: one at rest whose head moved on
        // is done with, and closes before it says anything (DW-860).
        let claude = Claude::started(&base, review.id).await;
        claude.asked(review.last_prompt.as_deref().unwrap()).await;
        let next = pushed_again(&base, &gh, &crew, "more.ts");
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
/// the person closes first is still recorded from what it said.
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
        let recorded = eventually("its review recorded", async || {
            d.store()
                .pr_review_newest("desk", &PrRef::new("acme", "web", 7))
                .await
                .unwrap()
        })
        .await;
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
