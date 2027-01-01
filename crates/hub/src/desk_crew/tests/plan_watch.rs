//! The plan watchdog (`plan_watch`), on the shapes the vellev plan stood
//! still in on 19 Nov:
//!
//! - VEL-6: its PR merged, its session done, its ticket still in Doing:
//!   the boss is told once, and once it moves the ticket to Done the close
//!   sweep closes and removes the session (the five sessions left `done`
//!   and open that afternoon).
//! - VEL-8: the same in Review, waiting on a nightly: told once, the
//!   re-check the boss's promise.
//! - VEL-5: waiting on CI: told when it lands, once a head and outcome.
//! - VEL-1: in Doing, its session gone: back to To do and started again,
//!   told to check what is already done first.
//! - A session the person stopped is theirs to resume: asked once; one the
//!   person runs by hand is left alone; a stall is said once; and the
//!   board says "in Doing, no session", never that it is being done.
//! - The overnight stall of 21 Nov, at its terminal, in the background and
//!   with nothing printed: a ticket whose session waits on its devbox build
//!   is stuck however busy it looks, said to the person once and to the
//!   plan's turn once, from what Desk sees alone.

use super::act_fully::{git, repo};
use super::conversing::with_stores;
use super::goal_checks::{checking, fast_ci, goal_running, mantis, CI, STALLED};
use super::goals::{boss_on, run};
use super::plans::{hub_on, hub_with, started, ACTS};
use super::stalls::{
    at_work_as, building_cli, builds_stop, looked_inside_never_asked, looked_until_woken,
    looks_inside_when_told, woken_by, Shape,
};
use super::*;
use workforce_desk::account::{self, Account, Ref, RefKind, Written};
use workforce_desk::account_store::Put;
use workforce_desk::board::TicketState;
use workforce_desk::crew::Party;
use workforce_desk::line::{Delivery, LineKind, LineMessage};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::open_item::OpenKind;
use workforce_desk::plan::{Draft, DraftTicket, Paused};
use workforce_desk::{AssignTo, Move, NewPlan};

use super::super::github_seen::Pull;

/// Act, the grace a tenth of a second and a stall half a second.
fn watching() -> String {
    format!("{ACTS}[oversight.work]\norphan_grace_minutes = 1\nstall_minutes = 5\n")
}

const REPO: &str = "acme/vellev";

/// A running plan of `n` tickets in `folder`, approved, its sessions
/// started by the runner.
async fn running(d: &Desk, folder: &Path, n: usize) -> (uuid::Uuid, Vec<SessionView>) {
    running_in(d, &vec![folder; n]).await
}

/// The same, a ticket in each of `folders`, its sessions in any order.
async fn running_in(d: &Desk, folders: &[&Path]) -> (uuid::Uuid, Vec<SessionView>) {
    let n = folders.len();
    let p = d
        .propose_plan(
            NewPlan {
                draft: Draft {
                    goal: "Ship vellev M8".into(),
                    tickets: (1..)
                        .zip(folders)
                        .map(|(i, folder)| DraftTicket {
                            title: format!("Milestone {i}"),
                            folder: folder.to_string_lossy().into_owned(),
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
            &By::manager("desk", "Desk", "Sam asked for M8."),
        )
        .await
        .unwrap();
    let id = p.summary.plan.id;
    d.approve_plan(id, 1, &By::you()).await.unwrap();
    // Each ticket given its session, and those sessions: a start retried
    // under load may have made a spare one, which no ticket has.
    let sessions = eventually("its tickets given their sessions", async || {
        let held: Vec<uuid::Uuid> = d
            .plan(id)
            .await
            .ok()?
            .tickets
            .iter()
            .filter_map(|t| t.ticket.ticket.session())
            .collect();
        let s: Vec<SessionView> = started(d)
            .into_iter()
            .filter(|v| held.contains(&v.id))
            .collect();
        (s.len() == n).then_some(s)
    })
    .await;
    (id, sessions)
}

/// Ends `s`'s turn with `said`, as its engine would.
pub(super) async fn turn_ends(d: &Desk, base: &Path, s: &SessionView, said: &str) -> SessionView {
    let url = hook_url(base, s.id).await;
    hook(
        &url,
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{}", s.id)}),
    )
    .await;
    hook(
        &url,
        json!({"hook_event_name": "Stop", "last_assistant_message": said}),
    )
    .await;
    eventually("its turn to end", async || {
        d.view(s.id).ok().filter(|v| v.state == SessionState::Done)
    })
    .await
}

/// `s`'s account names pull request `n`.
pub(super) async fn names_pr(d: &Desk, s: uuid::Uuid, n: u64) {
    names_prs(d, s, &[n]).await;
}

/// `s`'s account names each of `prs` too, merged onto the one kept, as its
/// next writing would be.
async fn names_prs(d: &Desk, s: uuid::Uuid, prs: &[u64]) {
    let written = Written {
        done: prs
            .iter()
            .map(|n| {
                let pr = Ref {
                    kind: RefKind::Pr,
                    id: format!("#{n}"),
                    url: None,
                };
                (format!("Opened #{n}"), vec![pr])
            })
            .collect(),
        ..Default::default()
    };
    eventually("its account kept", async || {
        let now = chrono::Utc::now();
        let kept = d.store().session_account(s).await.unwrap();
        let kept = kept.unwrap_or_else(|| Account::new(s, "", now));
        let a = account::merge(&kept, &written, now);
        let put = d.store().session_account_put(&a).await.unwrap();
        matches!(put, Put::Kept(_)).then_some(())
    })
    .await;
}

/// The ticket of plan `id` keyed `key`.
async fn ticket(d: &Desk, id: uuid::Uuid, key: &str) -> workforce_desk::PlanTicketView {
    d.plan(id)
        .await
        .unwrap()
        .tickets
        .into_iter()
        .find(|t| t.ticket.key.as_deref() == Some(key))
        .unwrap()
}

/// Waits till a look at the plans begun after this call has finished: the
/// second to finish, as the first may have begun before it. That holds only
/// while looks don't overlap, as the hub's own never do: a test that calls
/// `look_at_plans` or `look_at_items` itself mustn't use it.
async fn looked(crew: &CrewHub) {
    let looks = || crew.plan_watch.lock().looks;
    let before = looks();
    eventually("a look begun since", async || {
        (looks() >= before + 2).then_some(())
    })
    .await;
}

/// Makes `change` between two looks at plan `id`, never while one is under
/// way: a look that read one session before it and the next after sees a
/// state that never was. The plan is paused for it, till a look begun
/// since has finished: as [`looked`], not for a test that looks itself.
async fn between_looks(d: &Desk, crew: &CrewHub, id: uuid::Uuid, change: impl AsyncFnOnce()) {
    d.pause_plan(id, Paused::Person, &By::you()).await.unwrap();
    looked(crew).await;
    change().await;
    d.resume_plan(id, &[Paused::Person], &By::you())
        .await
        .unwrap();
}

/// How many of the boss's turns were woken with every one of `words`: in
/// what each was given, not in the history a later turn carries.
pub(super) async fn asked_with(llm: &wiremock::MockServer, words: &[&str]) -> usize {
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter_map(|b| {
            b["messages"]
                .as_array()?
                .iter()
                .rfind(|m| m["role"] == "user")
                .map(|m| m["content"].to_string())
        })
        .filter(|asked| {
            asked
                .rsplit("END SYSTEM CONTEXT")
                .next()
                .is_some_and(|given| words.iter().all(|w| given.contains(w)))
        })
        .count()
}

fn boss_by() -> By {
    By::manager("desk", "Desk", "Its work is done.")
}

fn to(state: TicketState) -> Move {
    Move {
        state,
        before: None,
        after: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merged_pr_with_its_ticket_still_in_doing_tells_the_boss_once_and_done_closes_its_session(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        // Its work committed on a branch it has left since, as sessions do
        // when theirs merges: named by number alone, only the folder's
        // reflog says #175 is this repository's.
        let at = Path::new(&s.cwd);
        git(at, &["checkout", "-q", "-b", "m1"]);
        std::fs::write(at.join("m1.ts"), "export const m1 = 1;\n").unwrap();
        git(at, &["add", "m1.ts"]);
        git(at, &["commit", "-q", "-m", "M1"]);
        let head = super::ships::head_of(at);
        git(at, &["checkout", "-q", "--detach", "HEAD~1"]);
        // VEL-6 at 14:47: merged, its last words a wait nothing ends.
        crew.pull_seen(
            REPO,
            175,
            Pull {
                merged: true,
                merged_at: Some("2026-11-19T14:45:32Z".into()),
                head: Some(head),
                ..Default::default()
            },
        );
        names_pr(&d, s.id, 175).await;
        turn_ends(
            &d,
            &base,
            s,
            "Background waits are on both runs, and I'll report when they finish.",
        )
        .await;
        let told = ["DES-1: #175 merged", "still in Doing", "crew.move_ticket"];
        eventually("the boss told", async || {
            (asked_with(&llm, &told).await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(asked_with(&llm, &told).await, 1, "once");
        assert_eq!(
            d.view(s.id).unwrap().state,
            SessionState::Done,
            "its ticket open, it isn't closed"
        );

        // The boss moves it to Done: the sweep closes and removes it.
        let t = ticket(&d, id, "DES-1").await;
        d.move_ticket(t.ticket.ticket.id, to(TicketState::Done), &boss_by())
            .await
            .unwrap();
        eventually("it closed and removed", async || {
            d.store().get(s.id).await.unwrap().is_none().then_some(())
        })
        .await;
        assert!(d.view(s.id).is_err());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_in_review_waiting_on_a_nightly_tells_the_boss_once_to_keep_the_check_itself() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        // VEL-8: both merged, the ticket in Review, the nightly tomorrow.
        for n in [184, 189] {
            crew.pull_seen(
                REPO,
                n,
                Pull {
                    merged: true,
                    ..Default::default()
                },
            );
            names_pr(&d, s.id, n).await;
        }
        let t = ticket(&d, id, "DES-1").await;
        d.move_ticket(t.ticket.ticket.id, to(TicketState::Review), &boss_by())
            .await
            .unwrap();
        turn_ends(
            &d,
            &base,
            s,
            "Both PRs are merged; tomorrow's nightly security audit will show it green.",
        )
        .await;
        let told = ["still in Review", "crew.promise"];
        eventually("the boss told", async || {
            (asked_with(&llm, &told).await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(asked_with(&llm, &told).await, 1, "once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_waiting_on_ci_is_told_when_it_lands_once_a_head_and_outcome() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        let open = |checks: &str, failed: u64| Pull {
            open: true,
            head: Some("d05e8a4c0ffee".into()),
            branch: Some("main".into()),
            checks: Some(checks.into()),
            failed,
            ..Default::default()
        };
        // VEL-5: its CI still running, nothing is said.
        crew.pull_seen(REPO, 191, open("pending", 0));
        names_pr(&d, s.id, 191).await;
        turn_ends(
            &d,
            &base,
            s,
            "I'll send Desk #191 and d05e8a4 once CI is green on that head.",
        )
        .await;
        let told = |words: &'static str| {
            let d = d.clone();
            let id = s.id;
            async move {
                d.line_thread(id, None, Some(30))
                    .await
                    .unwrap()
                    .iter()
                    .filter(|m| m.text.contains(words))
                    .count()
            }
        };
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(told("Desk checked GitHub").await, 0, "pending says nothing");

        crew.pull_seen(REPO, 191, open("success", 0));
        eventually("it told green", async || {
            (told("CI on #191's head d05e8a4 is green").await == 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(told("is green").await, 1, "once");
        // Its boss below Act fully: nothing of merging, but its hold stands.
        assert_eq!(told("merge it yourself").await, 0);
        assert_eq!(told(workforce_desk::merging::HOLD_STANDS).await, 1);

        // A new head goes red: said too, with how many failed.
        crew.pull_seen(
            REPO,
            191,
            Pull {
                head: Some("e1f2a3b4c5d6".into()),
                ..open("failure", 2)
            },
        );
        eventually("it told red", async || {
            (told("CI on #191's head e1f2a3b is red (2 failed checks)").await == 1).then_some(())
        })
        .await;
        assert_eq!(
            told(workforce_desk::merging::HOLD_STANDS).await,
            2,
            "said with the red one too"
        );
    })
    .await;
}

/// How many of the messages on `s`'s line say `words`.
pub(super) async fn told_times(d: &Desk, s: uuid::Uuid, words: &str) -> usize {
    d.line_thread(s, None, Some(30))
        .await
        .unwrap()
        .iter()
        .filter(|m| m.text.contains(words))
        .count()
}

/// `branch`'s open pull request, green at `head`.
fn green(branch: &str, head: &str) -> Pull {
    Pull {
        open: true,
        head: Some(head.into()),
        branch: Some(branch.into()),
        checks: Some("success".into()),
        ..Default::default()
    }
}

/// VEL-88: a session was told of the checks of another's pull request
/// that it only named. Both name it and both rest: the one whose
/// folder is on its branch is told, once, and the other isn't.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_sessions_naming_a_pull_request_only_its_owner_is_told_of_its_checks() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let theirs = base.join("vellev-acm-7");
        repo(&theirs, "git@github.com:acme/vellev.git");
        git(&theirs, &["checkout", "-q", "-b", "acm-7"]);
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running_in(&d, &[theirs.as_path(), folder.as_path()]).await;
        let at = |cwd: &Path| {
            let cwd = cwd.to_string_lossy().into_owned();
            sessions.iter().find(|s| s.cwd == cwd).unwrap()
        };
        let (owner, reader) = (at(&theirs), at(&folder));
        crew.pull_seen(REPO, 1407, green("acm-7", "4c5d6e78c0ffee"));
        names_pr(&d, owner.id, 1407).await;
        turn_ends(&d, &base, owner, "Opened #1407; waiting on CI.").await;
        eventually("its owner told", async || {
            (told_times(&d, owner.id, "CI on #1407's head 4c5d6e7 is green").await == 1)
                .then_some(())
        })
        .await;

        // Its owner told, the boss isn't told too of what the reader names;
        // nor of a new head, both at rest, whichever is looked at first.
        names_pr(&d, reader.id, 1407).await;
        turn_ends(&d, &base, reader, "I read #1407; it is ACM-7's.").await;
        looked(&crew).await;
        between_looks(&d, &crew, id, async || {
            crew.pull_seen(REPO, 1407, green("acm-7", "5d6e7f89c0ffee"));
        })
        .await;
        eventually("its owner told of the new head", async || {
            (told_times(&d, owner.id, "CI on #1407's head 5d6e7f8 is green").await == 1)
                .then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let names = &["CI on #1407's head", "session names it"];
        assert_eq!(asked_with(&llm, names).await, 0);

        // The reader is told of its own, so it was looked at all along.
        crew.pull_seen(REPO, 1490, green("main", "d05e8a4c0ffee"));
        names_pr(&d, reader.id, 1490).await;
        eventually("it told of its own", async || {
            (told_times(&d, reader.id, "CI on #1490's head d05e8a4 is green").await == 1)
                .then_some(())
        })
        .await;
        assert_eq!(told_times(&d, reader.id, "CI on #1407").await, 0);
        assert_eq!(told_times(&d, owner.id, "CI on #1407").await, 2);
    })
    .await;
}

/// VEL-88: with its owner's session closed, or on another computer (none
/// here is on its branch), nothing shows whose a pull request is: a session
/// that names it is told nothing, till Desk's own record says it is its.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_whose_owner_isnt_known_is_told_to_no_session_and_the_boss_is() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let theirs = base.join("vellev-acm-7");
        repo(&theirs, "git@github.com:acme/vellev.git");
        git(&theirs, &["checkout", "-q", "-b", "acm-7"]);
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let owner = new_session(&d, &theirs, "ACM-7").await;
        d.end(owner.id, Some(By::you())).await.unwrap();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        // One closed here, and one no folder here was ever on.
        for (n, branch, head) in [
            (1407, "acm-7", "4c5d6e78c0ffee"),
            (1488, "on-devbox", "5d6e7f89c0ffee"),
        ] {
            crew.pull_seen(REPO, n, green(branch, head));
            names_pr(&d, s.id, n).await;
            turn_ends(&d, &base, s, "I read it; it isn't mine.").await;
            let ci = format!("CI on #{n}'s head {} is green", &head[..7]);
            let none = "no open session here is on its branch";
            eventually("the boss told", async || {
                (asked_with(&llm, &[ci.as_str(), none]).await >= 1).then_some(())
            })
            .await;
            assert_eq!(told_times(&d, s.id, &format!("CI on #{n}")).await, 0);
        }

        // Started to fix it, as Desk recorded: its own, on any branch.
        d.store()
            .session_pull_link(
                s.id,
                "desk",
                &workforce_desk::plan::PrRef::new("acme", "vellev", 1488),
            )
            .await
            .unwrap();
        eventually("told once it is its own", async || {
            (told_times(&d, s.id, "CI on #1488's head 5d6e7f8 is green").await == 1).then_some(())
        })
        .await;
        assert_eq!(told_times(&d, s.id, "CI on #1407").await, 0);
    })
    .await;
}

/// VEL-88: with another open session in its folder, whoever runs that one,
/// the branch shows neither to own the pull request: neither is told, and
/// the boss is, once a head and outcome. Once the other closes, the one
/// left is told.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_sessions_in_one_folder_neither_is_told_of_its_branchs_checks_and_the_boss_is() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        // The person's own, which no boss runs.
        let beside = new_session(&d, &folder, "ACM-7").await;
        crew.pull_seen(REPO, 1490, green("main", "d05e8a4c0ffee"));
        names_pr(&d, s.id, 1490).await;
        turn_ends(&d, &base, s, "I read #1490; it is ACM-7's.").await;
        let whose = "Desk can't tell whose pull request it is: 2 open sessions are on its branch";
        let said = ["CI on #1490's head d05e8a4 is green", whose];
        eventually("the boss told", async || {
            (asked_with(&llm, &said).await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(asked_with(&llm, &said).await, 1, "once");
        assert_eq!(told_times(&d, s.id, "CI on #1490").await, 0);

        // Taken on by the boss, then taken back: it is still there.
        d.take_on(
            beside.id,
            &Party::manager("desk", "Desk"),
            workforce_desk::charge::How::Taken,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        d.release(beside.id, &By::you()).await.unwrap();
        crew.pull_seen(
            REPO,
            1490,
            Pull {
                checks: Some("failure".into()),
                failed: 2,
                ..green("main", "e1f2a3b4c5d6")
            },
        );
        eventually("the boss told of the red one", async || {
            let red = "CI on #1490's head e1f2a3b is red (2 failed checks)";
            (asked_with(&llm, &[red, whose]).await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(told_times(&d, s.id, "CI on #1490").await, 0);
        assert_eq!(told_times(&d, beside.id, "CI on #1490").await, 0);

        d.end(beside.id, Some(By::you())).await.unwrap();
        eventually("told once it is alone there", async || {
            (told_times(&d, s.id, "CI on #1490's head e1f2a3b is red").await == 1).then_some(())
        })
        .await;
    })
    .await;
}

/// VEL-88: a merged pull request kept as the work of a session that has
/// closed is said to the boss as that, not as one Desk knows nothing of.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_pull_request_of_a_session_that_closed_is_said_to_be_one() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let owner = new_session(&d, &base, "ACM-7").await;
        let pr = workforce_desk::plan::PrRef::new("acme", "vellev", 1407);
        d.store()
            .session_pull_link(owner.id, "desk", &pr)
            .await
            .unwrap();
        d.end(owner.id, Some(By::you())).await.unwrap();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        crew.pull_seen(
            REPO,
            1407,
            Pull {
                merged: true,
                branch: Some("acm-7".into()),
                ..Default::default()
            },
        );
        names_pr(&d, s.id, 1407).await;
        turn_ends(&d, &base, s, "I read #1407; it is ACM-7's.").await;
        eventually("the boss told whose it was", async || {
            let closed =
                "Desk's record has #1407 as another session's work, and that session has closed";
            (asked_with(&llm, &["DES-1: #1407 merged", closed]).await >= 1).then_some(())
        })
        .await;
        assert_eq!(
            asked_with(&llm, &["Desk couldn't tell whose pull request"]).await,
            0
        );
    })
    .await;
}

/// VEL-88: a pull request kept as the work of an open session that hears
/// nothing of it (one started to fix it, with no ticket; the stopped one of
/// a ticket started again) reaches the boss: its finished checks, then its
/// merge. No session is told.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_kept_as_a_session_s_that_isnt_told_reaches_the_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running(&d, &folder, 1).await;
        // The ticket's first session, and the one it is given to after.
        let before = &sessions[0];
        let s = new_session(&d, &folder, "DES-1, again").await;
        let fix = new_session(&d, &base, "Fix #1407").await;
        for taken in [&s, &fix] {
            d.take_on(
                taken.id,
                &Party::manager("desk", "Desk"),
                workforce_desk::charge::How::Handed,
                &Default::default(),
                &By::you(),
            )
            .await
            .unwrap();
        }
        for (kept, n) in [(&fix, 1407), (before, 1488)] {
            let pr = workforce_desk::plan::PrRef::new("acme", "vellev", n);
            d.store()
                .session_pull_link(kept.id, "desk", &pr)
                .await
                .unwrap();
        }
        let ticket = ticket(&d, id, "DES-1").await.ticket.ticket;
        assert_eq!(ticket.session(), Some(before.id));
        d.assign_ticket(ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        d.stop(before.id, Some(By::you())).unwrap();

        for (n, branch, head) in [
            (1407, "acm-7", "4c5d6e78c0ffee"),
            (1488, "des-1", "5d6e7f89c0ffee"),
        ] {
            let kept = "Desk's record has it as another session's work";
            crew.pull_seen(REPO, n, green(branch, head));
            names_pr(&d, s.id, n).await;
            turn_ends(&d, &base, &s, "I read it; it isn't mine.").await;
            let ci = format!("CI on #{n}'s head {} is green", &head[..7]);
            eventually("the boss told of its checks", async || {
                (asked_with(&llm, &[ci.as_str(), kept]).await >= 1).then_some(())
            })
            .await;

            crew.pull_seen(
                REPO,
                n,
                Pull {
                    merged: true,
                    branch: Some(branch.into()),
                    ..Default::default()
                },
            );
            let merged = format!("DES-1: #{n} merged");
            let kept = format!("Desk's record has #{n} as another session's work");
            eventually("the boss told of its merge", async || {
                (asked_with(&llm, &[merged.as_str(), kept.as_str()]).await >= 1).then_some(())
            })
            .await;
            for session in [s.id, fix.id, before.id] {
                assert_eq!(told_times(&d, session, &format!("#{n}")).await, 0);
            }
        }
    })
    .await;
}

/// VEL-88: an owner whose own look stays silent leaves nobody untold: the
/// boss hears of its checks while its account also names a pull request
/// GitHub can't return, and of its merge while it names another still open,
/// from a session that names one of its own still open too.
#[tokio::test(flavor = "multi_thread")]
async fn what_an_owner_isnt_told_of_its_own_pull_request_reaches_the_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let theirs = base.join("vellev-acm-7");
        repo(&theirs, "git@github.com:acme/vellev.git");
        git(&theirs, &["checkout", "-q", "-b", "acm-7"]);
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running_in(&d, &[theirs.as_path(), folder.as_path()]).await;
        let at = |cwd: &Path| {
            let cwd = cwd.to_string_lossy().into_owned();
            sessions.iter().find(|s| s.cwd == cwd).unwrap()
        };
        let (owner, reader) = (at(&theirs), at(&folder));
        // #1499 can't be read.
        crew.pull_seen(REPO, 1407, green("acm-7", "4c5d6e78c0ffee"));
        names_prs(&d, owner.id, &[1407, 1499]).await;
        turn_ends(&d, &base, owner, "Opened #1407; waiting on CI.").await;
        names_pr(&d, reader.id, 1407).await;
        turn_ends(&d, &base, reader, "I read #1407; it is ACM-7's.").await;
        let whose = "the only open session on its branch";
        eventually("the boss told of its checks", async || {
            let ci = "CI on #1407's head 4c5d6e7 is green";
            (asked_with(&llm, &[ci, whose]).await >= 1).then_some(())
        })
        .await;

        // Each goes on with one of its own, still open: neither's own look
        // says a merge.
        let pending = |branch: &str| Pull {
            checks: Some("pending".into()),
            ..green(branch, "d05e8a4c0ffee")
        };
        let merged = Pull {
            merged: true,
            branch: Some("acm-7".into()),
            ..Default::default()
        };
        between_looks(&d, &crew, id, async || {
            crew.pull_seen(REPO, 1499, pending("acm-7-next"));
            crew.pull_seen(REPO, 1501, pending("main"));
            names_pr(&d, reader.id, 1501).await;
            crew.pull_seen(REPO, 1407, merged);
        })
        .await;
        eventually("the boss told of its merge", async || {
            let said = format!("{}: #1407 merged", reader.name);
            (asked_with(&llm, &[said.as_str(), whose]).await >= 1).then_some(())
        })
        .await;
        for session in [owner, reader] {
            assert_eq!(told_times(&d, session.id, "#1407").await, 0);
        }
    })
    .await;
}

/// VEL-88: a merged pull request shown to be another session's isn't said
/// of the ticket of one that only names it; its own ticket's is, plainly.
/// One with no known owner is said to the boss, which is told to check.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_pull_request_is_said_of_its_owners_ticket_or_as_one_with_no_known_owner() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let theirs = base.join("vellev-acm-7");
        repo(&theirs, "git@github.com:acme/vellev.git");
        git(&theirs, &["checkout", "-q", "-b", "acm-7"]);
        let (_overseer, state, d, llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (_id, sessions) = running_in(&d, &[theirs.as_path(), folder.as_path()]).await;
        let at = |cwd: &Path| {
            let cwd = cwd.to_string_lossy().into_owned();
            sessions.iter().find(|s| s.cwd == cwd).unwrap()
        };
        let (owner, reader) = (at(&theirs), at(&folder));
        let merged = |branch: &str| Pull {
            merged: true,
            branch: Some(branch.into()),
            ..Default::default()
        };
        crew.pull_seen(REPO, 1407, merged("acm-7"));
        names_pr(&d, owner.id, 1407).await;
        turn_ends(&d, &base, owner, "Merged #1407.").await;
        let of = |s: &SessionView, n: u64| format!("{}: #{n} merged", s.name);
        eventually("its owner's ticket said", async || {
            (asked_with(&llm, &[of(owner, 1407).as_str()]).await >= 1).then_some(())
        })
        .await;
        names_pr(&d, reader.id, 1407).await;
        turn_ends(&d, &base, reader, "I read #1407; it is ACM-7's.").await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(asked_with(&llm, &[of(reader, 1407).as_str()]).await, 0);
        let unknown = "Desk couldn't tell whose pull request";
        assert_eq!(asked_with(&llm, &[unknown]).await, 0, "its owner is known");

        crew.pull_seen(REPO, 1491, merged("on-devbox"));
        names_pr(&d, reader.id, 1491).await;
        eventually("one with no known owner said, to check", async || {
            let said = of(reader, 1491);
            let check = format!("{unknown} #1491 is: check it was this ticket's work");
            (asked_with(&llm, &[said.as_str(), check.as_str()]).await >= 1).then_some(())
        })
        .await;
        assert_eq!(told_times(&d, reader.id, "#1491 merged").await, 0);

        // Its own, one after the other: the second is said without the first.
        for n in [1493, 1494] {
            crew.pull_seen(REPO, n, merged("main"));
            names_pr(&d, reader.id, n).await;
            eventually("its own said", async || {
                (asked_with(&llm, &[of(reader, n).as_str()]).await >= 1).then_some(())
            })
            .await;
        }
        assert_eq!(asked_with(&llm, &["#1493 merged", "#1494 merged"]).await, 0);

        // Another turn done, the reader's own are said again, together. Not
        // #1407: its owner has closed, so only the record that it was said
        // of that one's ticket keeps it from being said as nobody's.
        d.end(owner.id, Some(By::you())).await.unwrap();
        hook(
            &hook_url(&base, reader.id).await,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "Anything left?"}),
        )
        .await;
        turn_ends(&d, &base, reader, "Nothing left.").await;
        eventually("its own said again", async || {
            (asked_with(&llm, &["#1493 merged", "#1494 merged"]).await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(asked_with(&llm, &[of(reader, 1407).as_str()]).await, 0);
        assert_eq!(asked_with(&llm, &[unknown, "#1407 is:"]).await, 0);
    })
    .await;
}

/// VEL-88: a plan from before its boss ran as one conversation is left to
/// it. What became of a pull request with no known owner that the plan's
/// session names reaches that conversation, once: its checks, then its merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_left_to_a_conversation_still_tells_it_what_became_of_a_pull_request() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (cli, none) = (installed_cli(&base), not_installed(&base));
        let d = desk_running(pool, &base, Default::default(), cli, none).await;
        let stop = CancellationToken::new();
        let (overseer, crew, d, _llm) =
            overseeing_conversing_on(&base, d, &watching(), Arc::clone(&store), stop).await;
        overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        turn_ends(&d, &base, s, "I read #1407; it isn't mine.").await;

        // Its boss runs as one conversation from now on.
        let level = "level = \"act\"\n";
        let conversing = format!("{level}runtime = \"conversation\"\n");
        write_config(&overseer, &watching().replacen(level, &conversing, 1));
        assert!(!crew.runs_classic("desk"));
        let key = crate::boss::BossKey::main("desk", PERSON);
        let c = store.ensure(uuid::Uuid::new_v4(), &key).await.unwrap();
        store.begin_turn(c.id).await.unwrap();
        // Held, as main's Stop holds its Watch too, no turn takes its
        // notices before they are counted.
        let stopped = crate::boss::store::PauseWhy::Stop;
        store.pause(c.id, stopped, None).await.unwrap();
        let plan = d.plan(id).await.unwrap().summary.plan;
        assert!(!crew.runs_plan(&plan).await, "left to its boss");

        let noticed = async |words: &str| {
            // They wait in it, or in its Watch once handed there.
            let mut all = store.pending(c.id, 100).await.unwrap();
            let watch = crate::boss::channels::watching(store.as_ref(), c.id);
            if let Some(watch) = watch.await.unwrap() {
                all.extend(store.pending(watch.id, 100).await.unwrap());
            }
            // One handed over between the two reads is in both.
            let of = all.iter().filter(|n| n.notice.text.contains(words));
            of.map(|n| &n.notice.dedupe)
                .collect::<std::collections::HashSet<_>>()
                .len()
        };
        crew.pull_seen(REPO, 1407, green("on-devbox", "4c5d6e78c0ffee"));
        names_pr(&d, s.id, 1407).await;
        let ci = "CI on #1407's head 4c5d6e7 is green";
        eventually("its checks told", async || {
            (noticed(ci).await >= 1).then_some(())
        })
        .await;
        let merged = Pull {
            merged: true,
            branch: Some("on-devbox".into()),
            ..Default::default()
        };
        crew.pull_seen(REPO, 1407, merged);
        eventually("its merge told", async || {
            (noticed("#1407 merged").await >= 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(noticed(ci).await, 1, "once");
        assert_eq!(noticed("#1407 merged").await, 1, "once");
        assert_eq!(told_times(&d, s.id, "#1407").await, 0);
        // Desk starts no ticket of it, and neither notice says it does.
        assert_eq!(noticed("Desk doesn't start this plan's tickets").await, 2);
        assert_eq!(noticed("what waits on it is yours to hand out").await, 1);
        assert_eq!(noticed("Desk starts the ready tickets").await, 0);
        assert_eq!(noticed("what waits on it starts").await, 0);
    })
    .await;
}

/// VEL-88: a line whose turn never ran isn't kept as said. With its hour's
/// turns spent, the boss isn't told of a pull request's checks; a later
/// look tells it, and not every look between tries.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_dropped_turn_didnt_say_is_said_by_a_later_look() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let config = format!("{}max_turns_per_hour = 3\n", watching());
        let (_overseer, state, d, llm) = hub_with(&base, pool, &config).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        turn_ends(&d, &base, s, "I read #1407; it isn't mine.").await;
        let (service, o) = crew.overseer_named("desk").unwrap();
        while crew.spend_boss_turn(&service, &o) {}
        crew.pull_seen(REPO, 1407, green("on-devbox", "4c5d6e78c0ffee"));
        names_pr(&d, s.id, 1407).await;

        let dropped = || {
            let w = crew.plan_watch.lock();
            w.times_dropped(id, "CI on #1407's head 4c5d6e7")
        };
        eventually("its turn dropped", async || (dropped() >= 1).then_some(())).await;
        let ci = "CI on #1407's head 4c5d6e7 is green";
        assert_eq!(asked_with(&llm, &[ci]).await, 0);
        let mut most = 0;
        eventually("the boss told by a later look", async || {
            most = most.max(dropped());
            (asked_with(&llm, &[ci]).await >= 1).then_some(())
        })
        .await;
        // It looks each tenth of a second, for the six its hour lasts.
        assert!(most <= 20, "woken {most} times for one line");
        eventually("kept as said", async || (dropped() == 0).then_some(())).await;
        let told = asked_with(&llm, &[ci]).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(asked_with(&llm, &[ci]).await, told, "said once");
    })
    .await;
}

/// VEL-88: below Act fully a review's changes say nothing of merging.
#[tokio::test(flavor = "multi_thread")]
async fn below_act_fully_a_reviews_changes_say_nothing_of_merging() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        let (service, o) = crew.overseer_named("desk").unwrap();
        let (plan, _, key) = crew.plan_ticket_of(s.id).await.unwrap();
        crew.changes_asked(
            &service,
            &o,
            uuid::Uuid::new_v4(),
            plan,
            &key,
            s.id,
            &workforce_desk::plan::PrRef::new("acme", "vellev", 7),
            "4c5d6e78c0ffee",
            "The empty state is missing.",
        )
        .await;
        let told = eventually("told of the changes", async || {
            d.line_thread(s.id, None, Some(30))
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.text.contains("asked for changes"))
        })
        .await;
        assert!(told.text.contains("Make them and push."), "{}", told.text);
        assert!(!told.text.contains("merge it yourself"), "{}", told.text);
    })
    .await;
}

/// VEL-88: a head told of before the hub started again isn't told of
/// after; the next one is.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_told_of_isnt_told_again_after_the_hub_restarts() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let stop = CancellationToken::new();
        let crew = CrewHub::start(state, d.clone(), FAST, stop.clone());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        crew.pull_seen(REPO, 191, green("main", "d05e8a4c0ffee"));
        names_pr(&d, s.id, 191).await;
        turn_ends(&d, &base, s, "Opened #191; waiting on CI.").await;
        eventually("it told once", async || {
            (told_times(&d, s.id, "head d05e8a4 is green").await == 1).then_some(())
        })
        .await;

        stop.cancel();
        drop(crew);
        let again = CrewHub::start(
            hub(std::slice::from_ref(&overseer)),
            d.clone(),
            FAST,
            CancellationToken::new(),
        );
        again.pull_seen(REPO, 191, green("main", "d05e8a4c0ffee"));
        *again.close_settle.lock() = chrono::Duration::zero();
        tokio::time::sleep(Duration::from_millis(600)).await;
        again.pull_seen(REPO, 191, green("main", "e1f2a3b4c5d6"));
        eventually("the next head told", async || {
            (told_times(&d, s.id, "head e1f2a3b is green").await == 1).then_some(())
        })
        .await;
        assert_eq!(told_times(&d, s.id, "head d05e8a4 is green").await, 1);
    })
    .await;
}

/// VEL-88: a head the session was told of by the boss that ran it before
/// isn't told again by the one that runs it now. The next head is told, so
/// the session was looked at.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_the_sessions_last_boss_told_it_of_isnt_told_again_by_the_next() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        *crew.close_settle.lock() = chrono::Duration::zero();
        let (_id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        // On its line from the boss before. Not made by passing a session
        // on: that takes it out of auto mode and starts it again, and the
        // stand-in for its CLI never says it is up.
        let mut told = LineMessage::new(
            Party::manager("sarah", "Sarah"),
            Party::session(s),
            LineKind::Tell,
            "Desk checked GitHub: CI on #191's head d05e8a4 is green.".into(),
            1,
        );
        told.delivery = Delivery::Delivered;
        d.store().put_line(&told).await.unwrap();
        crew.pull_seen(REPO, 191, green("main", "d05e8a4c0ffee"));
        names_pr(&d, s.id, 191).await;
        turn_ends(&d, &base, s, "Opened #191; waiting on CI.").await;
        looked(&crew).await;
        crew.pull_seen(REPO, 191, green("main", "e1f2a3b4c5d6"));
        let next = eventually("the next head told", async || {
            let line = d.line_thread(s.id, None, Some(30)).await.unwrap();
            line.into_iter()
                .find(|m| m.text.contains("head e1f2a3b is green"))
        })
        .await;
        assert_eq!(next.from.id, "desk");
        assert_eq!(told_times(&d, s.id, "head d05e8a4 is green").await, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_in_doing_whose_session_is_gone_starts_again_told_to_check_what_is_done() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (id, _) = running(&d, &base, 1).await;
        // The session its ticket has (a start retried under load may have
        // made another first).
        let first = eventually("its ticket given its session", async || {
            ticket(&d, id, "DES-1").await.ticket.ticket.session()
        })
        .await;
        let before: Vec<uuid::Uuid> = started(&d).iter().map(|v| v.id).collect();
        // VEL-1: its session went away with the ticket still in Doing.
        d.end(first, Some(boss_by())).await.unwrap();
        d.remove_closed(first).await.unwrap();
        // Ending it let the ticket go: in Doing, no one on it. Putting a
        // ticket that ran back in the queue is the person's call at Act:
        // suggested to them, once.
        let open = || async {
            d.store()
                .suggestions(50)
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.state == workforce_desk::crew::SuggestionState::Open)
                .filter(|s| s.text.contains("DES-1"))
                .collect::<Vec<_>>()
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        eventually("putting it back suggested", async || {
            // Looked at now, not when the items' minute comes round.
            crew.look_at_items().await;
            (!open().await.is_empty()).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(open().await.len(), 1, "once");
        let t = ticket(&d, id, "DES-1").await;
        assert_eq!(
            t.ticket.ticket.state,
            TicketState::Doing,
            "not moved under them"
        );
        assert!(
            started(&d).iter().all(|v| before.contains(&v.id)),
            "nothing started by itself"
        );

        // The person puts it back: the plan starts it again.
        d.move_ticket(t.ticket.ticket.id, to(TicketState::Todo), &By::you())
            .await
            .unwrap();
        let again = eventually("it started again", async || {
            started(&d).into_iter().find(|v| !before.contains(&v.id))
        })
        .await;
        assert!(
            again.last_prompt.as_deref().is_some_and(
                |p| p.contains("started before") && p.contains("Check what is already done")
            ),
            "{:?}",
            again.last_prompt
        );
        eventually("it given its new session", async || {
            let t = ticket(&d, id, "DES-1").await;
            (t.ticket.ticket.state == TicketState::Doing
                && t.ticket.ticket.session() == Some(again.id))
            .then_some(())
        })
        .await;
    })
    .await;
}

/// A session removed is gone from Desk before its ticket's let go of it is
/// written: one look sees the ticket in Doing still on a session that is
/// gone, the next sees it with no one on it. Putting it back is suggested
/// once across both.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_whose_session_is_gone_is_put_back_once_however_each_look_sees_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (id, _) = running(&d, &base, 1).await;
        let first = eventually("its ticket given its session", async || {
            ticket(&d, id, "DES-1").await.ticket.ticket.session()
        })
        .await;
        let held = ticket(&d, id, "DES-1").await.ticket.ticket.assignee;
        d.end(first, Some(boss_by())).await.unwrap();
        d.remove_closed(first).await.unwrap();
        let open = || async {
            d.store()
                .suggestions(50)
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.state == workforce_desk::crew::SuggestionState::Open)
                .filter(|s| s.text.contains("DES-1"))
                .collect::<Vec<_>>()
        };
        // The moment before the let go is written: the session gone, the
        // ticket still on it.
        let mut t = ticket(&d, id, "DES-1").await.ticket.ticket;
        let doing_since = t.state_at;
        t.assignee = held;
        d.store().put_ticket(&mut t).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        eventually("putting it back suggested", async || {
            crew.look_at_plans().await;
            (!open().await.is_empty()).then_some(())
        })
        .await;
        // Then the let go written: the ticket in Doing with no one on it,
        // since the same moment.
        let mut t = ticket(&d, id, "DES-1").await.ticket.ticket;
        t.assignee = None;
        d.store().put_ticket(&mut t).await.unwrap();
        assert_eq!(t.state, TicketState::Doing);
        assert_eq!(t.state_at, doing_since);
        for _ in 0..3 {
            crew.look_at_plans().await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(open().await.len(), 1, "once");
    })
    .await;
}

/// A ticket put back, then given another session while still in Doing (its
/// time in Doing the same): when that session goes too, it is put back
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_given_another_session_in_doing_is_put_back_again_when_that_one_goes() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (id, _) = running(&d, &base, 1).await;
        let first = eventually("its ticket given its session", async || {
            ticket(&d, id, "DES-1").await.ticket.ticket.session()
        })
        .await;
        let held = ticket(&d, id, "DES-1")
            .await
            .ticket
            .ticket
            .assignee
            .unwrap();
        let doing_since = ticket(&d, id, "DES-1").await.ticket.ticket.state_at;
        let open = || async {
            d.store()
                .suggestions(50)
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.state == workforce_desk::crew::SuggestionState::Open)
                .filter(|s| s.action["tool"] == "crew.move_ticket" && s.text.contains("DES-1"))
                .collect::<Vec<_>>()
        };
        let gone_and_put_back = async |s: uuid::Uuid, by: Option<By>| {
            d.end(s, by).await.unwrap();
            d.remove_closed(s).await.unwrap();
            eventually("putting it back suggested", async || {
                crew.look_at_plans().await;
                open().await.into_iter().next()
            })
            .await
        };
        // Its session goes: putting it back is suggested, and the person
        // says no.
        let once = gone_and_put_back(first, Some(boss_by())).await;
        assert!(d.store().suggestion_dismiss_open(&once.id).await.unwrap());
        // Given another session within Doing, seen by a look.
        let again = new_session(&d, &base, "again").await;
        let mut t = ticket(&d, id, "DES-1").await.ticket.ticket;
        t.assignee = Some(workforce_desk::crew::Party {
            id: again.id.to_string(),
            ..held
        });
        d.store().put_ticket(&mut t).await.unwrap();
        assert_eq!(t.state, TicketState::Doing);
        assert_eq!(t.state_at, doing_since);
        crew.look_at_plans().await;
        // That one (the person's own) goes too: it is put back again.
        let twice = gone_and_put_back(again.id, Some(By::you())).await;
        assert_ne!(twice.id, once.id);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_session_is_the_persons_a_hand_run_ticket_is_left_alone_and_a_stall_is_said_once()
{
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (id, sessions) = running(&d, &base, 2).await;
        let one = sessions.iter().find(|v| v.name == "DES-1").unwrap().id;
        let two = sessions.iter().find(|v| v.name == "DES-2").unwrap().id;
        // DES-2 the person runs in a session of their own.
        let mine = new_session(&d, &base, "mine").await;
        let t2 = ticket(&d, id, "DES-2").await;
        d.assign_ticket(
            t2.ticket.ticket.id,
            Some(AssignTo::Session(mine.id)),
            &By::you(),
        )
        .await
        .unwrap();
        d.stop(two, Some(By::you())).ok();
        d.stop(mine.id, Some(By::you())).ok();
        d.stop(one, Some(By::you())).unwrap();

        let stopped = || async {
            d.store()
                .items_not_closed(Some("desk"))
                .await
                .unwrap()
                .into_iter()
                .filter(|i| i.dedupe_key.starts_with("plan-stopped:"))
                .collect::<Vec<_>>()
        };
        let asked = eventually("the person asked", async || {
            let s = stopped().await;
            (!s.is_empty()).then_some(s)
        })
        .await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].kind, OpenKind::Todo);
        assert_eq!(asked[0].session, Some(one), "never the person's own");
        assert!(
            asked[0].text.contains("DES-1 is in Doing"),
            "{}",
            asked[0].text
        );
        assert_eq!(
            d.view(one).unwrap().state,
            SessionState::Stopped,
            "never resumed under them"
        );

        // The board says it plainly.
        let board = overseer
            .tools
            .get("crew.board")
            .unwrap()
            .execute(json!({}))
            .await
            .unwrap();
        let table = board.output["table"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(table.contains("in Doing, no session"), "{table}");

        // Nothing moves: the person is told once what is stuck.
        let stalls = || async {
            overseer
                .sessions
                .find(DESK_CHANNEL, PERSON)
                .unwrap()
                .map(|s| s.messages)
                .unwrap_or_default()
                .iter()
                .filter(|m| m.content.contains("hasn't moved in"))
                .map(|m| m.content.clone())
                .collect::<Vec<_>>()
        };
        let said = eventually("the stall said", async || {
            let s = stalls().await;
            (!s.is_empty()).then_some(s)
        })
        .await;
        assert!(said[0].contains("DES-1 is in Doing"), "{said:?}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(stalls().await.len(), 1, "once");
        assert_eq!(stopped().await.len(), 1, "asked once");
    })
    .await;
}

/// The overnight stall of 21 Nov on a plan, as `shape`: its ticket's
/// session waits, so is stuck however busy it looks, the person is told
/// the plan's stall once naming it, its plan's turn is told once, the
/// watcher says it to the boss once, and what Desk saw was enough: nothing
/// asked the session.
async fn a_ticket_stuck_on_its_build_is_said_once_and_its_turn_told_once(shape: Shape) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = sighted_desk(pool, &base, building_cli(&base, shape.says())).await;
        let oversight = format!("{}[oversight.wake]\nquiet_minutes = 5\n", watching());
        let (overseer, state, d, llm) = hub_on(&base, &oversight, d).await;
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (_, sessions) = running(&d, &base, 1).await;
        let s = sessions[0].id;
        looks_inside_when_told(&llm, s).await;
        at_work_as(&d, &base, s, shape).await;
        let plan_line = format!("{}. Look inside (crew.inside)", shape.stall());
        looked_until_woken(&d, &llm, &plan_line).await;
        let stalls = || {
            overseer
                .sessions
                .find(DESK_CHANNEL, PERSON)
                .unwrap()
                .map(|s| s.messages)
                .unwrap_or_default()
                .iter()
                .filter(|m| m.content.contains("hasn't moved in"))
                .map(|m| m.content.clone())
                .collect::<Vec<_>>()
        };
        let said = eventually("the plan's stall said", async || {
            d.sight_pass().await;
            let s = stalls();
            (!s.is_empty()).then_some(s)
        })
        .await;
        assert!(said[0].contains(PLANS_LINE), "{said:?}");
        assert!(said[0].contains(shape.stall()), "{said:?}");
        eventually("its turn told and the watcher's line", async || {
            let (plan, watcher) = plan_and_watcher(&llm, &plan_line).await;
            (!plan.is_empty() && !watcher.is_empty()).then_some(())
        })
        .await;
        for _ in 0..8 {
            d.sight_pass().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(stalls().len(), 1, "said once");
        let (plan, watcher) = plan_and_watcher(&llm, &plan_line).await;
        assert_eq!(plan.len(), 1, "its turn told once: {plan:?}");
        assert_eq!(watcher.len(), 1, "the watcher's line once: {watcher:?}");
        looked_inside_never_asked(&llm, &d, s).await;
        builds_stop(&base);
    })
    .await;
}

/// What the line its plan's turn is told begins with.
const PLANS_LINE: &str = "DES-1's session ";

/// The boss's turns woken by `line` ([`woken_by`]): its plan's turn's, then
/// the watcher's own.
async fn plan_and_watcher(llm: &wiremock::MockServer, line: &str) -> (Vec<String>, Vec<String>) {
    woken_by(llm, line)
        .await
        .into_iter()
        .partition(|l| l.contains(PLANS_LINE))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_waiting_on_a_build_slot_at_its_terminal_is_stuck_said_once_and_told_once() {
    a_ticket_stuck_on_its_build_is_said_once_and_its_turn_told_once(Shape::AtItsTerminal).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_waiting_on_a_build_slot_in_the_background_is_stuck_said_once_and_told_once() {
    a_ticket_stuck_on_its_build_is_said_once_and_its_turn_told_once(Shape::InTheBackground).await;
}

/// The overnight session gone silent on a plan: an ssh build that prints
/// nothing and moves nothing under it may still run on the other computer,
/// so its plan's turn is told once to look and the watcher says so once,
/// but its ticket isn't stuck: the person is never told, and nothing says
/// to free what it waits on.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_whose_silent_ssh_build_moves_nothing_is_only_looked_at() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = sighted_desk(pool, &base, building_cli(&base, Shape::Silent.says())).await;
        let oversight = format!("{}[oversight.wake]\nquiet_minutes = 5\n", watching());
        let (overseer, state, d, llm) = hub_on(&base, &oversight, d).await;
        let _crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (_, sessions) = running(&d, &base, 1).await;
        let s = sessions[0].id;
        looks_inside_when_told(&llm, s).await;
        at_work_as(&d, &base, s, Shape::Silent).await;
        let look = format!(
            "{}. Look inside (crew.inside) to see whether it still works there.",
            Shape::Silent.stall()
        );
        looked_until_woken(&d, &llm, &look).await;
        // The first wake may be its plan's turn alone: the watcher's own
        // line is waited for too before anything is counted.
        eventually("its turn told and the watcher's line", async || {
            d.sight_pass().await;
            let (plan, watcher) = plan_and_watcher(&llm, &look).await;
            (!plan.is_empty() && !watcher.is_empty()).then_some(())
        })
        .await;
        for _ in 0..15 {
            d.sight_pass().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let told: Vec<String> = overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .map(|s| s.messages)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.content.contains("hasn't moved in"))
            .map(|m| m.content)
            .collect();
        assert!(told.is_empty(), "never the person's: {told:?}");
        let (plan, watcher) = plan_and_watcher(&llm, &look).await;
        assert_eq!(plan.len(), 1, "its turn told once: {plan:?}");
        assert_eq!(watcher.len(), 1, "the watcher's line once: {watcher:?}");
        let moved = woken_by(&llm, "free what it waits on").await;
        assert!(moved.is_empty(), "{moved:?}");
        looked_inside_never_asked(&llm, &d, s).await;
        builds_stop(&base);
    })
    .await;
}

/// What closing a session would leave, as the person reads it before a
/// close from the sidebar: its folder, its open ticket, its open pull
/// request and its uncommitted work, read as its boss's own close reads
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn what_closing_a_session_leaves_is_read_for_the_person_as_its_boss_reads_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("vellev");
        repo(&folder, "git@github.com:acme/vellev.git");
        let (_overseer, state, d, _llm) = hub_with(&base, pool, &watching()).await;
        let crew = CrewHub::start(state, d.clone(), FAST, CancellationToken::new());
        let (id, sessions) = running(&d, &folder, 1).await;
        let s = &sessions[0];
        let key = d.plan(id).await.unwrap().tickets[0]
            .ticket
            .key
            .clone()
            .unwrap();
        let c = d.closing(s.id).await.unwrap();
        assert_eq!(
            (c.folder.as_str(), c.tickets.clone()),
            (s.cwd.as_str(), vec![key])
        );
        assert_eq!(
            (c.pulls.clone(), c.changes.clone()),
            (vec![], None),
            "nothing left behind"
        );

        names_pr(&d, s.id, 175).await;
        crew.pull_seen(
            REPO,
            175,
            Pull {
                open: true,
                ..Default::default()
            },
        );
        std::fs::write(folder.join("half-done.rs"), "fn main() {}").unwrap();
        let c = d.closing(s.id).await.unwrap();
        assert_eq!(c.pulls, [175]);
        assert_eq!(c.changes.as_deref(), Some("1 uncommitted file"));
    })
    .await;
}

/// The night of 22 November replayed (DW-729): a goal of two parts, CI
/// per job at most 5 minutes and one judged. Its session works on another
/// branch all night, the boss's checkpoint from those commits is refused as
/// off the goal, CI stays at 22 minutes, and the boss arms no watch. The
/// hub reads it alone and wakes the boss at the stall window, at twice, at
/// four and at eight times it, once a spell with both parts; the person's
/// roundup says the goal once, however many spells it was noted in, and
/// nothing else is said to them.
///
/// The night is a hundred seconds, and the window is what moves. The clock
/// still runs: all four spells have to be seen within about eighty seconds
/// of the goal being aged, before the next one comes due.
#[tokio::test(flavor = "multi_thread")]
async fn the_night_of_22_november() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let gh = mantis(chrono::Utc::now(), 22, "diverged").await;
        let (overseer, crew, d, llm) = boss_on(&base, pool.clone(), &checking(1440), &gh).await;
        let (id, s) = goal_running(&d, &base, fast_ci(true)).await;
        turn_ends(&d, &base, &s, "Pushed the cache work to spike-cache.").await;

        // Read with no boss turn and no watch.
        let read = eventually("the goal read on its own", async || {
            let p = d.plan(id).await.ok()?;
            let part = p.goal?.parts.first()?.newest.clone()?;
            (part.value == Some(22.0)).then_some(part)
        })
        .await;
        assert!(!read.met);
        assert!(d
            .store()
            .watches_open("desk", PERSON)
            .await
            .unwrap()
            .is_empty());

        // Its checkpoint from those commits is refused as off the goal, and
        // says what it would take.
        let r = run(
            &overseer,
            "crew.plan_update",
            json!({ "plan_id": id.to_string(), "why": "Showing the work",
                    "checkpoint": { "part": 2, "said": "Only api's tests ran",
                                    "evidence": [{ "kind": "commit", "repo": "acme/mantis", "sha": "d05e8a4c0ffee" }] } }),
        )
        .await;
        assert!(!r.success, "{r:?}");
        let refused = r.error.unwrap_or_default();
        assert!(
            refused.contains("isn't on the goal's work (main of acme/mantis)")
                && refused.contains("open a pull request from its branch"),
            "{refused}"
        );

        // It has stood still since a hundred seconds ago.
        let client = pool.get().await.unwrap();
        for sql in [
            "UPDATE plan_readings SET at = at - interval '100 seconds' WHERE plan = $1",
            "UPDATE plans SET agreed_at = agreed_at - interval '100 seconds' WHERE id = $1",
        ] {
            assert!(client.execute(sql, &[&id]).await.unwrap() > 0);
        }
        drop(client);

        // Woken once at the window, at twice, at four and at eight times
        // it, each time with both parts.
        let turns = async || asked_with(&llm, &[STALLED]).await;
        let notes = || crew.goal_notes("desk", chrono::Utc::now());
        for (spell, window) in [(1, 900), (2, 450), (3, 225), (4, 112)] {
            write_config(&overseer, &checking(window));
            eventually("the spell's turn", async || {
                (turns().await >= spell).then_some(())
            })
            .await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(turns().await, spell, "nothing more within the spell");
            match spell {
                1 | 2 => assert_eq!(notes(), Vec::<String>::new()),
                3 => assert_eq!(notes().len(), 1, "{:?}", notes()),
                _ => assert!(!notes().is_empty()),
            }
        }
        let both = [STALLED, CI, "22 minutes", "only the services"];
        assert_eq!(asked_with(&llm, &both).await, 4);

        // No checkpoint moved the judged part, and the person was told
        // nothing until their roundup, which says the goal once.
        let p = d.plan(id).await.unwrap();
        assert!(p.facts.iter().all(|f| !f.checked));
        let said = |words: &str| super::decides_at_once::said(&overseer, &[words]);
        assert_eq!(said(STALLED), 0);
        assert_eq!(said("hasn't moved in"), 0);
        assert_eq!(said("No progress on “Mantis CI"), 0);
        assert_eq!(
            crew.roundup_now("desk").await,
            Some(workforce_desk::crew::RoundupNow::Asked)
        );
        let roundup = eventually("the roundup says it", async || {
            let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).ok()??;
            dm.messages
                .into_iter()
                .map(|m| m.content)
                .find(|c| c.contains("No progress on “Mantis CI"))
        })
        .await;
        assert_eq!(
            roundup.matches("No progress on “Mantis CI").count(),
            1,
            "{roundup}"
        );
        eventually("the notes let go", async || {
            notes().is_empty().then_some(())
        })
        .await;
    })
    .await;
}
