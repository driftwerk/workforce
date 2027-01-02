//! The boss closes the sessions it runs once their work is done
//! (`closing`), as the person asked on 11/15: "after the Desk agent starts
//! up sessions to do work, they just hang around forever".
//!
//! - One it started whose work is done is closed at Act and removed, as on
//!   11/18 ("I'm having lots of sessions I have to go close by hand"): off
//!   the sidebar and the closed list, its conversation and folder kept,
//!   each close a decision whose Undo brings it back and reopens it.
//! - Asked to close what is finished, at Act fully it closes and removes
//!   its own (`crew.close_session`), never one with work left in its
//!   folder, and only suggests one that isn't its own.
//! - One the person handed it is only suggested at Act.
//! - One with uncommitted work, or one the person typed into just now,
//!   stays open; the first is said once.
//! - One whose close was undone is never closed again.
//! - With the setting off, nothing is closed.
//! - At Act fully a request the boss decides itself is cancelled, as its
//!   own decision, so the session closes.
//! - A session reviewing a ticket's pull request never supersedes the
//!   session whose work it reviews.
//! - One started for a pull request (DW-834): a review once that merged,
//!   closed or moved past the head it read; a fix or merge once it merged,
//!   never with uncommitted or unpushed work or the person in it; at Act
//!   fully what it still asks is cleared as moot first; and what was left
//!   finished before the hub started is closed as it starts.
//! - DW-860: a review closes once its boss recorded its verdict itself or
//!   its pull request moved on, whether the sweep or the boss closes it,
//!   its reviewer's report filed and kept; and a session judged done still
//!   closes after a restart.

use super::super::github_seen::Pull;
use super::act_fully::{git, repo};
use super::*;
use workforce_common::channels::desk::DeliveryKind;
use workforce_desk::account::{self, Account, Ref, RefKind, Written};
use workforce_desk::account_store::Put;
use workforce_desk::charge::How;
use workforce_desk::crew::Party;
use workforce_desk::decision::{Undo, UndoPlan};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::plan::{PrRef, ReviewOf};
use workforce_desk::update::{self, ClosedKind, ClosedLine};
use workforce_desk::{AssignTo, NewBoard, NewTicket};

use super::decides_at_once::{asked, behavior};
use super::unbound::UNBOUND;

const ACT: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n";

/// A session in `dir` that `boss` runs (as `how` says), whose turn ended
/// saying it shipped, judged done by its boss.
async fn finished(
    d: &Desk,
    crew: &CrewHub,
    base: &Path,
    dir: &Path,
    name: &str,
    boss: &Party,
    how: How,
) -> SessionView {
    let s = new_session(d, dir, name).await;
    let url = hook_url(base, s.id).await;
    hook(
        &url,
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{name}")}),
    )
    .await;
    d.take_on(s.id, boss, how, &Default::default(), &By::you())
        .await
        .unwrap();
    hook(
        &url,
        json!({"hook_event_name": "Stop", "last_assistant_message": "Shipped it."}),
    )
    .await;
    let v = eventually("its turn to end", async || {
        d.view(s.id).ok().filter(|v| v.state == SessionState::Done)
    })
    .await;
    crew.said_done(&v, "the release is out").await;
    v
}

/// Every finished-sessions line the boss's updates in the DM have said.
async fn said(overseer: &AgentService, d: &Desk) -> Vec<ClosedLine> {
    let ids: Vec<String> = overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.desk
                .as_ref()
                .and_then(|d| d.delivery)
                .is_some_and(|k| k == DeliveryKind::Update)
        })
        .map(|m| m.id)
        .collect();
    let extras = d.store().extras(&ids).await.unwrap();
    ids.iter()
        .filter_map(|id| extras.get(id).and_then(|e| e.update.clone()))
        .flat_map(|u| u.closed)
        .collect()
}

fn state(d: &Desk, id: uuid::Uuid) -> SessionState {
    d.view(id).map(|v| v.state).unwrap_or(SessionState::Closed)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_boss_closes_the_finished_sessions_it_started_and_never_what_holds_work_or_is_the_persons(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();

        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let clean = base.join("acme-web");
        repo(&clean, "git@github.com:acme/acme-web.git");
        let dirty = base.join("acme-api");
        repo(&dirty, "git@github.com:acme/acme-api.git");

        let notes = finished(&d, &crew, &base, &plain, "notes", &boss, How::Started).await;
        let web = finished(&d, &crew, &base, &clean, "web", &boss, How::Started).await;
        let api = finished(&d, &crew, &base, &dirty, "api", &boss, How::Started).await;
        std::fs::write(dirty.join("half-done.rs"), "fn main() {}").unwrap();
        let handed = finished(&d, &crew, &base, &plain, "handed", &boss, How::Handed).await;
        // The person prompted this one just now: theirs.
        let typed = finished(&d, &crew, &base, &plain, "typed", &boss, How::Started).await;
        let typed_url = hook_url(&base, typed.id).await;
        hook(
            &typed_url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "one more thing"}),
        )
        .await;
        hook(
            &typed_url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done that too."}),
        )
        .await;
        let typed = eventually("its turn to end again", async || {
            d.view(typed.id)
                .ok()
                .filter(|v| v.state == SessionState::Done && v.prompts > typed.prompts)
        })
        .await;
        crew.said_done(&typed, "it did the one more thing").await;

        // Rested: the boss looks.
        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("what it started and finished to close", async || {
            (state(&d, notes.id) == SessionState::Closed
                && state(&d, web.id) == SessionState::Closed)
                .then_some(())
        })
        .await;
        let suggested = eventually("the handed one suggested", async || {
            d.store()
                .suggestions(50)
                .await
                .unwrap()
                .into_iter()
                .find(|s| s.action["input"]["session_id"] == handed.id.to_string())
        })
        .await;
        assert_eq!(suggested.action["tool"], super::super::closing::TOOL);
        assert_eq!(suggested.state, SuggestionState::Open);
        // Its updates say what it closed, would close and left open.
        let of = |lines: &[ClosedLine], kind: ClosedKind| -> Vec<(String, Option<String>)> {
            lines
                .iter()
                .filter(|l| l.kind == kind)
                .flat_map(|l| {
                    l.sessions
                        .iter()
                        .map(|s| (s.session_id.clone(), s.why.clone()))
                })
                .collect()
        };
        let lines = eventually("its updates to say all three", async || {
            let lines = said(&overseer, &d).await;
            (of(&lines, ClosedKind::Closed).len() == 2
                && !of(&lines, ClosedKind::Suggested).is_empty()
                && !of(&lines, ClosedKind::KeptOpen).is_empty())
            .then_some(lines)
        })
        .await;
        let suggested_line = of(&lines, ClosedKind::Suggested);
        assert_eq!(suggested_line.len(), 1, "{suggested_line:?}");
        assert_eq!(suggested_line[0].0, handed.id.to_string());
        assert!(
            suggested_line[0]
                .1
                .as_deref()
                .is_some_and(|w| w.contains("the release is out")),
            "{suggested_line:?}"
        );
        assert_eq!(
            of(&lines, ClosedKind::KeptOpen),
            vec![(api.id.to_string(), Some("1 uncommitted file".into()))]
        );
        // Looked at again and again: nothing more is closed, said or
        // suggested.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        for (s, why) in [
            (&api, "uncommitted work"),
            (&handed, "handed, at Act"),
            (&typed, "the person in it"),
        ] {
            assert_ne!(state(&d, s.id), SessionState::Closed, "{} ({why})", s.name);
        }
        let again = said(&overseer, &d).await;
        for kind in [
            ClosedKind::Closed,
            ClosedKind::Suggested,
            ClosedKind::KeptOpen,
        ] {
            assert_eq!(of(&again, kind), of(&lines, kind), "said once: {kind:?}");
        }
        assert!(crew.closing_notes("desk", chrono::Utc::now()).is_empty());
        let rows: Vec<_> = d
            .store()
            .decisions_since("desk", since, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(update::is_close)
            .collect();
        assert_eq!(rows.len(), 2, "each closed once: {rows:?}");
        for r in &rows {
            assert_eq!(r.why, "It finished its work: the release is out.");
            assert_eq!(r.undo, Undo::Reverse, "its conversation resumes");
        }
        let line = update::closed_line(&rows).unwrap();
        // Newest first, as its decisions are.
        let (a, b) = (notes.label(), web.label());
        assert!(
            [
                format!("Closed and removed 2 finished sessions: {a}, {b}."),
                format!("Closed and removed 2 finished sessions: {b}, {a}.")
            ]
            .contains(&line.text),
            "{}",
            line.text
        );
        // Removed from Desk as the person's Remove does: off the closed
        // list, its conversation never adopted again, its folder kept.
        for (s, folder) in [(&notes, &plain), (&web, &clean)] {
            let cli = s.cli_session_id.clone().unwrap();
            eventually("it to be removed", async || {
                (d.store().get(s.id).await.unwrap().is_none()
                    && d.hidden_sessions()
                        .await
                        .unwrap()
                        .iter()
                        .any(|h| h.cli_session_id == cli))
                .then_some(())
            })
            .await;
            assert!(d.view(s.id).is_err(), "{} still shown", s.name);
            assert!(!d
                .closed_sessions()
                .await
                .unwrap()
                .iter()
                .any(|c| c.id == s.id));
            assert!(folder.is_dir(), "{}'s folder stays", s.name);
        }
        // Its history stays: Undo brings it back and reopens it.
        let undo = rows
            .iter()
            .find(
                |r| matches!(r.plan(), Some(UndoPlan::Reopen { session, .. }) if session == web.id),
            )
            .unwrap();
        crew.undo(undo.id).await.unwrap();
        eventually("web reopened", async || {
            (state(&d, web.id) != SessionState::Closed).then_some(())
        })
        .await;
        let web_cli = web.cli_session_id.clone().unwrap();
        eventually("web back in Desk", async || {
            (d.store().get(web.id).await.unwrap().is_some()
                && !d
                    .hidden_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .any(|h| h.cli_session_id == web_cli))
            .then_some(())
        })
        .await;
        assert_eq!(d.view(web.id).unwrap().name, web.name);
        // Reopened, it is the person's: never closed as finished again.
        assert!(d.store().close_undone(web.id).await.unwrap());
        assert!(!d.store().close_undone(notes.id).await.unwrap());

        // Off: what finishes stays.
        write_config(
            &overseer,
            &format!("{ACT}[oversight.work]\nclose_finished = false\n"),
        );
        let left = finished(&d, &crew, &base, &plain, "left", &boss, How::Started).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(state(&d, left.id), SessionState::Done);
    })
    .await;
}

/// Act fully, its closer off: only the closes it is asked for.
const FULL: &str =
    "[oversight]\nenabled = true\nlevel = \"full\"\n[oversight.work]\nclose_finished = false\n";

#[tokio::test(flavor = "multi_thread")]
async fn asked_to_close_what_is_finished_a_boss_closes_and_removes_its_own_and_never_what_holds_work(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", FULL, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let clean = base.join("acme-web");
        repo(&clean, "git@github.com:acme/acme-web.git");
        let dirty = base.join("acme-api");
        repo(&dirty, "git@github.com:acme/acme-api.git");
        let web = finished(&d, &crew, &base, &clean, "web", &boss, How::Started).await;
        let api = finished(&d, &crew, &base, &dirty, "api", &boss, How::Started).await;
        std::fs::write(dirty.join("half-done.rs"), "fn main() {}").unwrap();
        // The person's own, never taken on.
        let theirs = new_session(&d, &clean, "theirs").await;
        // Just finished: it rests before any close of the boss's.
        let r = overseer
            .tools
            .get(super::super::closing::TOOL)
            .unwrap()
            .execute(json!({ "session_id": web.id.to_string(), "reason": "Finished." }))
            .await
            .unwrap();
        assert!(!r.success, "{r:?}");
        assert!(d.view(web.id).is_ok());
        *crew.close_settle.lock() = chrono::Duration::zero();

        let close = overseer
            .tools
            .get(super::super::closing::TOOL)
            .unwrap();
        let ask = |s: &SessionView| {
            json!({ "session_id": s.id.to_string(), "reason": "The person asked to close the finished sessions." })
        };
        let r = close.execute(ask(&web)).await.unwrap();
        assert!(r.success, "{r:?}");
        let cli = web.cli_session_id.clone().unwrap();
        eventually("web removed", async || {
            (d.store().get(web.id).await.unwrap().is_none()
                && d.hidden_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .any(|h| h.cli_session_id == cli))
            .then_some(())
        })
        .await;
        assert!(d.view(web.id).is_err());
        assert!(clean.is_dir());
        // Work in its folder a close would leave behind: it stays, and why.
        let r = close.execute(ask(&api)).await.unwrap();
        assert!(!r.success, "{r:?}");
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains("1 uncommitted file")),
            "{r:?}"
        );
        assert_eq!(state(&d, api.id), SessionState::Done);
        // Not its own: the person's to close, with one click.
        let r = close.execute(ask(&theirs)).await.unwrap();
        assert!(r.output["suggested"].is_string(), "{r:?}");
        assert_ne!(state(&d, theirs.id), SessionState::Closed);

        // One line in its update; Undo brings it back and resumes it.
        let rows: Vec<_> = d
            .store()
            .decisions_since("desk", since, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(update::is_close)
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(matches!(
            rows[0].plan(),
            Some(UndoPlan::Reopen { removed: Some(_), .. })
        ));
        assert_eq!(rows[0].undo, Undo::Reverse);
        assert_eq!(
            update::closed_line(&rows).unwrap().text,
            format!("Closed and removed 1 finished session: {}.", web.label())
        );
        crew.undo(rows[0].id).await.unwrap();
        eventually("web back and reopened", async || {
            (d.view(web.id)
                .is_ok_and(|v| v.state != SessionState::Closed && v.name == web.name)
                && !d
                    .hidden_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .any(|h| h.cli_session_id == cli))
            .then_some(())
        })
        .await;
        assert!(d.store().close_undone(web.id).await.unwrap());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_to_close_a_boss_ends_what_it_let_go_as_done_and_never_what_it_no_longer_runs_or_the_person_is_in(
) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", FULL, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let clean = base.join("acme-web");
        repo(&clean, "git@github.com:acme/acme-web.git");
        let by_boss = By::manager("desk", &boss.name, "Its work is done.");
        let release = overseer.tools.get("crew.release").unwrap();
        let mut done = Vec::new();
        for (name, how) in [("started", How::Started), ("handed", How::Handed)] {
            let s = finished(&d, &crew, &base, &clean, name, &boss, how).await;
            let r = release
                .execute(json!({ "session_id": s.id.to_string(), "reason": "Finished.", "done": true }))
                .await
                .unwrap();
            assert!(r.success, "{r:?}");
            done.push(s);
        }
        let by_desk = finished(&d, &crew, &base, &clean, "desk", &boss, How::Started).await;
        let r = release
            .execute(json!({ "session_id": by_desk.id.to_string(), "reason": "Yours now." }))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        let theirs = finished(&d, &crew, &base, &clean, "theirs", &boss, How::Started).await;
        d.release(theirs.id, &By::you()).await.unwrap();
        let typing = finished(&d, &crew, &base, &clean, "typing", &boss, How::Started).await;
        let url = hook_url(&base, typing.id).await;
        hook(
            &url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "one more thing"}),
        )
        .await;
        hook(
            &url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done that too."}),
        )
        .await;
        let typing = eventually("its turn to end again", async || {
            d.view(typing.id)
                .ok()
                .filter(|v| v.state == SessionState::Done && v.prompts > typing.prompts)
        })
        .await;
        d.release_done(typing.id, &by_boss).await.unwrap();
        *crew.close_settle.lock() = chrono::Duration::zero();
        assert!(d.charges().iter().all(|c| c.boss != "desk"), "none live");

        let close = overseer.tools.get(super::super::closing::TOOL).unwrap();
        let ask = |s: &SessionView| {
            json!({ "session_id": s.id.to_string(), "reason": "The person asked to close the finished sessions." })
        };
        let r = close.execute(ask(&by_desk)).await.unwrap();
        assert!(r.success && r.output["suggested"].is_string(), "{r:?}");
        let r = close.execute(ask(&theirs)).await.unwrap();
        assert!(!r.success, "{r:?}");
        assert!(
            r.error.as_deref().is_some_and(|e| e.contains("took theirs back")),
            "{r:?}"
        );
        for s in [&by_desk, &theirs] {
            assert_ne!(state(&d, s.id), SessionState::Closed);
        }
        let r = close.execute(ask(&typing)).await.unwrap();
        assert!(!r.success, "{r:?}");
        assert!(
            r.error.as_deref().is_some_and(|e| e.contains("in it now")),
            "{r:?}"
        );
        assert_ne!(state(&d, typing.id), SessionState::Closed);
        for s in &done {
            let r = close.execute(ask(s)).await.unwrap();
            assert!(r.success, "{r:?}");
            eventually("it is closed and removed", async || {
                d.view(s.id).is_err().then_some(())
            })
            .await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_never_closes_a_session_its_boss_let_go() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let let_go = finished(&d, &crew, &base, &plain, "let-go", &boss, How::Started).await;
        let running = finished(&d, &crew, &base, &plain, "running", &boss, How::Started).await;
        d.release_done(let_go.id, &By::manager("desk", &boss.name, "Done."))
            .await
            .unwrap();
        *crew.close_settle.lock() = chrono::Duration::zero();
        crew.look_at_finished_sessions().await;
        eventually("the one it still runs closed", async || {
            crew.look_at_finished_sessions().await;
            (state(&d, running.id) == SessionState::Closed).then_some(())
        })
        .await;
        assert_eq!(state(&d, let_go.id), SessionState::Done);
    })
    .await;
}

/// At Act fully a boss closes a session whose request it decides itself is
/// still waiting on its model: the request is cancelled as the boss's own
/// decision, and the session is closed.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_boss_cancels_the_request_it_decides_and_closes_the_session() {
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, ResponseTemplate};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let unbound = format!("{UNBOUND}[oversight.work]\nclose_finished = false\n");
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", &unbound, &[]).await;
        crew.read_spent_today(&crew.overseers()).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        // Its model takes its time over the request.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(super::super::decide::MARK))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .with_priority(1)
            .mount(&llm)
            .await;
        let web = base.join("acme-web");
        repo(&web, "git@github.com:acme/acme-web.git");
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let s = finished(&d, &crew, &base, &web, "web", &boss, How::Started).await;
        let since = chrono::Utc::now();
        let waiting = asked(&hook_url(&base, s.id).await, "cargo build --release");
        let v = eventually("its request to wait on the boss", async || {
            d.view(s.id).ok().filter(|v| v.pending.is_some())
        })
        .await;

        let r = overseer
            .tools
            .get(super::super::closing::TOOL)
            .unwrap()
            .execute(json!({ "session_id": s.id.to_string(), "reason": "Its ticket is done." }))
            .await
            .unwrap();
        assert!(r.success, "{r:?}");
        assert_eq!(behavior(&waiting.await.unwrap()), "deny");
        eventually("it closed", async || {
            d.view(s.id)
                .map_or(true, |v| v.state == SessionState::Closed)
                .then_some(())
        })
        .await;
        let cancelled = format!("cancelled {}'s request to close it", v.label());
        let decided = d.store().decisions_since("desk", since, 50).await.unwrap();
        let x = decided
            .iter()
            .find(|x| x.what == cancelled)
            .unwrap_or_else(|| panic!("{cancelled}: {decided:?}"));
        assert_eq!(x.session, Some(s.id));
        assert_eq!(
            x.need_ref.as_deref(),
            v.pending.as_ref().map(|p| p.id.to_string()).as_deref()
        );
    })
    .await;
}

/// A session started to review a ticket's pull request carries none of
/// its work: handed the ticket, it never supersedes the session whose work
/// it reviews, while a newer session handed it does.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_session_on_its_ticket_never_supersedes_the_session_it_reviews() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let work = new_session(&d, dir.path(), "web").await;
        let review = new_session(&d, dir.path(), "web-review").await;
        let newer = new_session(&d, dir.path(), "web-again").await;
        d.store()
            .pr_review_link(
                review.id,
                "desk",
                &workforce_desk::plan::ReviewOf {
                    pr: workforce_desk::plan::PrRef::new("acme", "web", 7),
                    head_sha: "1".repeat(40),
                    for_session: Some(work.id),
                },
            )
            .await
            .unwrap();
        let board = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap()
            .id;
        let ticket = d
            .create_ticket(
                NewTicket {
                    board,
                    title: "The date picker".into(),
                    body: String::new(),
                    state: Some(workforce_desk::board::TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap()
            .ticket
            .id;
        let you = By::you();
        let give = |s: uuid::Uuid| d.assign_ticket(ticket, Some(AssignTo::Session(s)), &you);
        give(work.id).await.unwrap();
        assert!(!crew.superseded(work.id).await, "its own ticket");
        give(review.id).await.unwrap();
        assert!(
            !crew.superseded(work.id).await,
            "a review carries none of its work"
        );
        give(newer.id).await.unwrap();
        assert!(crew.superseded(work.id).await, "a newer session carries it");
    })
    .await;
}

/// `acme/web#n`.
fn web(n: i64) -> PrRef {
    PrRef::new("acme", "web", n)
}

/// `acme/web#n` as GitHub says it: at `head`, open, merged or closed.
fn seen(crew: &CrewHub, n: i64, head: &str, open: bool, merged: bool) {
    crew.pull_seen(
        "acme/web",
        n.unsigned_abs(),
        Pull {
            number: n.unsigned_abs(),
            open,
            merged,
            head: Some(head.to_string()),
            ..Default::default()
        },
    );
}

/// `s` was started to review `acme/web#n` at `head`.
async fn reviews(d: &Desk, s: &SessionView, n: i64, head: &str) {
    d.store()
        .pr_review_link(
            s.id,
            "desk",
            &ReviewOf {
                pr: web(n),
                head_sha: head.to_string(),
                for_session: None,
            },
        )
        .await
        .unwrap();
}

/// `s` was started to fix or merge `acme/web#n`.
async fn works_on(d: &Desk, s: &SessionView, n: i64) {
    d.store()
        .session_pull_link(s.id, "desk", &web(n))
        .await
        .unwrap();
}

/// The person typed into `s`, and its turn ended again.
async fn typed_into(d: &Desk, base: &Path, s: &SessionView) {
    let url = hook_url(base, s.id).await;
    hook(
        &url,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "one more thing"}),
    )
    .await;
    hook(
        &url,
        json!({"hook_event_name": "Stop", "last_assistant_message": "Done that too."}),
    )
    .await;
    eventually("its turn to end again", async || {
        d.view(s.id)
            .ok()
            .filter(|v| v.state == SessionState::Done && v.prompts > s.prompts)
    })
    .await;
}

/// Why each session the boss closed since `since` was closed, by session.
async fn closed_why(d: &Desk, since: chrono::DateTime<chrono::Utc>) -> Vec<(uuid::Uuid, String)> {
    let mut why: Vec<_> = d
        .store()
        .decisions_since("desk", since, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(update::is_close)
        .filter_map(|r| Some((r.session?, r.why)))
        .collect();
    why.sort();
    why
}

/// A review the boss started is finished once the pull request it reviews
/// merged, was closed, or moved past the head it read, its verdict never
/// recorded (DW-834): the sweep closes it and Desk is done with its review.
/// One whose pull request is still open at that head stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_the_boss_started_closes_once_its_pull_request_merged_closed_or_moved_past_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let plain = base.join("reviews");
        std::fs::create_dir_all(&plain).unwrap();
        let head = |c: char| c.to_string().repeat(40);
        let mut reviewed = Vec::new();
        for (n, read, now, open, merged) in [
            (7, '1', '1', false, true),
            (8, '2', '2', false, false),
            (9, '3', '4', true, false),
            (10, '5', '5', true, false),
        ] {
            let name = format!("review-web-{n}");
            let s = finished(&d, &crew, &base, &plain, &name, &boss, How::Started).await;
            reviews(&d, &s, n, &head(read)).await;
            seen(&crew, n, &head(now), open, merged);
            reviewed.push(s);
        }
        let [merged, closed, moved, open] = &reviewed[..] else {
            unreachable!()
        };

        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("the three whose work is done closed", async || {
            [merged, closed, moved]
                .iter()
                .all(|s| state(&d, s.id) == SessionState::Closed)
                .then_some(())
        })
        .await;
        let mut want = vec![
            (merged.id, "Its PR #7 merged.".to_string()),
            (closed.id, "Its PR #8 was closed.".to_string()),
            (
                moved.id,
                "Its PR #9 moved past the head it reviewed.".to_string(),
            ),
        ];
        want.sort();
        eventually("each close kept with its why", async || {
            (closed_why(&d, since).await == want).then_some(())
        })
        .await;
        for s in [merged, closed, moved] {
            let link = d.store().pr_review_of(s.id).await.unwrap().unwrap();
            assert!(link.settled, "Desk is done with {}'s review", s.name);
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_ne!(
            state(&d, open.id),
            SessionState::Closed,
            "its pull request still open at the head it read"
        );
    })
    .await;
}

/// A session the boss started to fix or merge a pull request is finished
/// once that merged (DW-834), whatever its account names: closed by the
/// sweep, its commits counted pushed when the merged head is its HEAD.
/// One with uncommitted files or commits on no remote stays open and is
/// said once; so does one the person typed into, one whose pull request
/// is still open, and one with another pull request of its own still open.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_or_merge_session_closes_once_its_pull_request_merged_and_never_what_holds_work() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let committed = |name: &str| {
            let dir = base.join(name);
            repo(&dir, "git@github.com:acme/web.git");
            std::fs::write(dir.join("fix.ts"), "export const fix = 1;\n").unwrap();
            git(&dir, &["add", "fix.ts"]);
            git(&dir, &["commit", "-q", "-m", "The fix"]);
            dir
        };
        let (squashed, unpushed) = (committed("web-squashed"), committed("web-unpushed"));
        let dirty = base.join("web-dirty");
        repo(&dirty, "git@github.com:acme/web.git");

        let merge = finished(
            &d,
            &crew,
            &base,
            &plain,
            "merge-web-11",
            &boss,
            How::Started,
        )
        .await;
        works_on(&d, &merge, 11).await;
        seen(&crew, 11, &"a".repeat(40), false, true);
        let fix = finished(
            &d,
            &crew,
            &base,
            &squashed,
            "fix-web-12",
            &boss,
            How::Started,
        )
        .await;
        works_on(&d, &fix, 12).await;
        seen(&crew, 12, &super::ships::head_of(&squashed), false, true);
        let ahead = finished(
            &d,
            &crew,
            &base,
            &unpushed,
            "fix-web-13",
            &boss,
            How::Started,
        )
        .await;
        works_on(&d, &ahead, 13).await;
        seen(&crew, 13, &"b".repeat(40), false, true);
        let held = finished(&d, &crew, &base, &dirty, "fix-web-14", &boss, How::Started).await;
        std::fs::write(dirty.join("half-done.ts"), "export {};\n").unwrap();
        works_on(&d, &held, 14).await;
        seen(&crew, 14, &"c".repeat(40), false, true);
        let typed = finished(&d, &crew, &base, &plain, "fix-web-15", &boss, How::Started).await;
        works_on(&d, &typed, 15).await;
        seen(&crew, 15, &"d".repeat(40), false, true);
        typed_into(&d, &base, &typed).await;
        let open = finished(&d, &crew, &base, &plain, "fix-web-16", &boss, How::Started).await;
        works_on(&d, &open, 16).await;
        seen(&crew, 16, &"e".repeat(40), true, false);
        super::plan_watch::names_pr(&d, open.id, 17).await;
        seen(&crew, 17, &"f".repeat(40), false, true);
        let another = base.join("web-another");
        repo(&another, "git@github.com:acme/web.git");
        let opened = finished(
            &d,
            &crew,
            &base,
            &another,
            "fix-web-18",
            &boss,
            How::Started,
        )
        .await;
        works_on(&d, &opened, 18).await;
        seen(&crew, 18, &"1".repeat(40), false, true);
        super::plan_watch::names_pr(&d, opened.id, 19).await;
        seen(&crew, 19, &"2".repeat(40), true, false);

        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("the merge and the fix closed", async || {
            (state(&d, merge.id) == SessionState::Closed
                && state(&d, fix.id) == SessionState::Closed)
                .then_some(())
        })
        .await;
        let mut want = vec![
            (merge.id, "Its PR #11 merged.".to_string()),
            (fix.id, "Its PR #12 merged.".to_string()),
        ];
        want.sort();
        eventually("each close kept with its why", async || {
            (closed_why(&d, since).await == want).then_some(())
        })
        .await;
        let kept = eventually("its updates to say what it kept open", async || {
            let kept: Vec<(String, Option<String>)> = said(&overseer, &d)
                .await
                .into_iter()
                .filter(|l| l.kind == ClosedKind::KeptOpen)
                .flat_map(|l| l.sessions)
                .map(|s| (s.session_id, s.why))
                .collect();
            (kept.len() == 2).then_some(kept)
        })
        .await;
        for (s, why) in [
            (&ahead, "1 commit not pushed"),
            (&held, "1 uncommitted file"),
        ] {
            assert!(
                kept.contains(&(s.id.to_string(), Some(why.into()))),
                "{}: {kept:?}",
                s.name
            );
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        for (s, why) in [
            (&ahead, "commits on no remote"),
            (&held, "uncommitted work"),
            (&typed, "the person in it"),
            (&open, "its pull request still open"),
            (&opened, "another pull request it opened still open"),
        ] {
            assert_ne!(state(&d, s.id), SessionState::Closed, "{} ({why})", s.name);
        }
        assert_eq!(closed_why(&d, since).await.len(), 2, "nothing else closed");
    })
    .await;
}

/// At Act fully, a session the boss started that still asks the person
/// something once its pull request merged has that cleared as moot, then
/// is closed (DW-834); one whose pull request is still open keeps asking,
/// and a promise its boss made about one is never cleared.
#[tokio::test(flavor = "multi_thread")]
async fn at_act_fully_a_moot_question_of_its_own_session_is_cleared_and_the_session_closed() {
    use workforce_desk::open_item::{NewItem, OpenKind, OpenState};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", UNBOUND, &[]).await;
        crew.read_spent_today(&crew.overseers()).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        eventually("Desk to know it is unbound", async || {
            d.boss_unbound("desk").then_some(())
        })
        .await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let mut asking = Vec::new();
        for (n, open, promised) in [(21, false, false), (22, true, false), (23, false, true)] {
            let name = format!("merge-web-{n}");
            let s = finished(&d, &crew, &base, &plain, &name, &boss, How::Started).await;
            works_on(&d, &s, n).await;
            seen(&crew, n, &"a".repeat(40), open, !open);
            let item = match promised {
                true => NewItem::promise("desk", s.id, "I'll say once it deploys.", "deployed"),
                false => NewItem::ask(
                    "desk",
                    OpenKind::Ask,
                    Some(s.id),
                    &format!("Merge #{n} now?"),
                ),
            };
            let item = d.store().item_open(&item).await.unwrap().item().id;
            asking.push((s, item));
        }
        let [(moot, moot_item), (live, live_item), (owed, owed_item)] = &asking[..] else {
            unreachable!()
        };

        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually(
            "its moot question cleared and the session closed",
            async || (state(&d, moot.id) == SessionState::Closed).then_some(()),
        )
        .await;
        let cleared = d.store().open_item(*moot_item).await.unwrap().unwrap();
        assert_eq!(cleared.state, OpenState::Closed);
        assert_eq!(
            cleared.closed_by,
            Some(workforce_desk::open_item::ClosedBy::Boss)
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let still = d.store().open_item(*live_item).await.unwrap().unwrap();
        assert_ne!(still.state, OpenState::Closed, "its work isn't done");
        assert_ne!(state(&d, live.id), SessionState::Closed);
        let kept = d.store().open_item(*owed_item).await.unwrap().unwrap();
        assert_ne!(kept.state, OpenState::Closed, "a promise is never moot");
        assert_ne!(state(&d, owed.id), SessionState::Closed);
    })
    .await;
}

/// What a boss left finished before the hub started is closed by its
/// first sweep once Desk knows whose sessions are whose (DW-834).
#[tokio::test(flavor = "multi_thread")]
async fn the_finished_sessions_left_open_before_the_hub_started_are_closed_as_it_starts() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = desk(pool, &base).await;
        let plain = base.join("reviews");
        std::fs::create_dir_all(&plain).unwrap();
        let boss = Party::manager("desk", "Desk");
        let left = new_session(&d, &plain, "review-web-31").await;
        let url = hook_url(&base, left.id).await;
        hook(
            &url,
            json!({"hook_event_name": "SessionStart", "session_id": "cc-left"}),
        )
        .await;
        d.take_on(left.id, &boss, How::Started, &Default::default(), &By::you())
            .await
            .unwrap();
        hook(
            &url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "REVIEW: clean 1111111111111111111111111111111111111111"}),
        )
        .await;
        eventually("its turn to end", async || {
            d.view(left.id)
                .ok()
                .filter(|v| v.state == SessionState::Done)
        })
        .await;
        reviews(&d, &left, 31, &"1".repeat(40)).await;

        let (_overseer, crew, d, _llm) = overseeing_on(&base, d, "ok", ACT, &[], FAST).await;
        seen(&crew, 31, &"1".repeat(40), false, true);
        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("the review left open closed", async || {
            (state(&d, left.id) == SessionState::Closed).then_some(())
        })
        .await;
    })
    .await;
}

/// A worktree of `main` (a repository of `acme/web`) as Desk makes one for
/// a review of `acme/web#n` at its HEAD, detached there: its path and head.
fn review_worktree(main: &Path, n: i64) -> (std::path::PathBuf, String) {
    let head = super::ships::head_of(main);
    let at = main.join(".worktrees").join(workforce_desk::worktree::slug(
        &workforce_desk::plan::review_worktree(&web(n), &head),
    ));
    git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            at.to_str().unwrap(),
            &head,
        ],
    );
    (at, head)
}

/// `s`'s boss recorded its verdict at `head`, as `crew.record_review` does.
async fn recorded(d: &Desk, s: &SessionView, n: i64, head: &str) {
    d.store()
        .pr_review_put(&workforce_desk::plan::PrReview {
            boss: "desk".into(),
            pr: web(n),
            head_sha: head.to_string(),
            clean: true,
            by_session: s.id,
            at: chrono::Utc::now(),
        })
        .await
        .unwrap();
}

/// A review the boss started closes once its verdict is recorded (by the
/// boss itself, with `crew.record_review`) or its pull request moved past
/// the head it read, the report its reviewer wrote in its worktree filed in
/// the repository's git folder and kept, the worktree gone (DW-860: every
/// reviewer writes one, and it held every review open). A tracked file
/// changed there still keeps it open, and so does a review whose pull
/// request is still open at its head with no verdict.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_closes_once_its_verdict_is_recorded_or_its_pr_moved_on_its_report_filed() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let main = base.join("web");
        repo(&main, "git@github.com:acme/web.git");
        let mut made = Vec::new();
        for n in [41, 42, 43, 44] {
            let (at, head) = review_worktree(&main, n);
            let name = format!("review-web-{n}");
            let s = finished(&d, &crew, &base, &at, &name, &boss, How::Started).await;
            reviews(&d, &s, n, &head).await;
            made.push((s, at, head));
        }
        let [(verdict, verdict_at, head), (moved, moved_at, _), (dirty, dirty_at, _), (open, _, _)] =
            &made[..]
        else {
            unreachable!()
        };
        // Each reviewer wrote its report where it read.
        for (n, at) in [(41, verdict_at), (42, moved_at)] {
            std::fs::write(at.join(format!("REVIEW-{n}.md")), "Looks good.\n").unwrap();
        }
        recorded(&d, verdict, 41, head).await;
        seen(&crew, 41, head, true, false);
        seen(&crew, 42, &"9".repeat(40), true, false);
        std::fs::write(dirty_at.join("package.json"), "{}\n").unwrap();
        seen(&crew, 43, head, false, true);
        seen(&crew, 44, head, true, false);

        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("the recorded and the moved review closed", async || {
            [verdict, moved]
                .iter()
                .all(|s| state(&d, s.id) == SessionState::Closed)
                .then_some(())
        })
        .await;
        let mut want = vec![
            (verdict.id, "Its review is done.".to_string()),
            (
                moved.id,
                "Its PR #42 moved past the head it reviewed.".to_string(),
            ),
        ];
        want.sort();
        eventually("each close kept with its why", async || {
            (closed_why(&d, since).await == want).then_some(())
        })
        .await;
        let filed = main.join(".git").join(super::super::workspace::FILED);
        for (n, at) in [(41, verdict_at), (42, moved_at)] {
            eventually("its worktree gone", async || (!at.exists()).then_some(())).await;
            let report = filed
                .join(at.file_name().unwrap())
                .join(format!("REVIEW-{n}.md"));
            assert_eq!(
                std::fs::read_to_string(&report).unwrap(),
                "Looks good.\n",
                "its report kept"
            );
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_ne!(state(&d, dirty.id), SessionState::Closed, "a tracked file changed");
        assert!(dirty_at.join("package.json").exists());
        assert_ne!(
            state(&d, open.id),
            SessionState::Closed,
            "open at its head, no verdict"
        );
        assert_eq!(closed_why(&d, since).await.len(), 2, "nothing else closed");
        // Why each stays is said once in the hub's log.
        let dirty_v = d.view(dirty.id).unwrap();
        assert!(
            crew.kept_said(dirty_v.id, "its folder holds work (1 uncommitted file)"),
            "said already"
        );
        let open_v = d.view(open.id).unwrap();
        assert!(crew.kept_said(
            open_v.id,
            "no verdict of its review is recorded, and its PR #44 is still open at the head it read"
        ));
    })
    .await;
}

/// Asked to close a review it started, a boss closes it once it recorded
/// its verdict itself or the pull request moved past the head it read
/// (DW-860: both were refused as "not recorded yet"); one still open at
/// its head with no verdict stays.
#[tokio::test(flavor = "multi_thread")]
async fn asked_to_close_a_review_a_boss_closes_one_it_recorded_or_whose_pr_moved_on() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", FULL, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let main = base.join("web");
        repo(&main, "git@github.com:acme/web.git");
        let mut made = Vec::new();
        for n in [51, 52, 53] {
            let (at, head) = review_worktree(&main, n);
            let name = format!("review-web-{n}");
            let s = finished(&d, &crew, &base, &at, &name, &boss, How::Started).await;
            reviews(&d, &s, n, &head).await;
            made.push((s, head));
        }
        let [(verdict, head), (moved, _), (waiting, _)] = &made[..] else {
            unreachable!()
        };
        recorded(&d, verdict, 51, head).await;
        seen(&crew, 51, head, true, false);
        seen(&crew, 52, &"8".repeat(40), true, false);
        seen(&crew, 53, head, true, false);
        *crew.close_settle.lock() = chrono::Duration::zero();

        let close = overseer
            .tools
            .get(super::super::closing::TOOL)
            .unwrap();
        let ask = |s: &SessionView| {
            json!({ "session_id": s.id.to_string(), "reason": "Its review is done." })
        };
        for s in [verdict, moved] {
            let r = close.execute(ask(s)).await.unwrap();
            assert!(r.success, "{}: {r:?}", s.name);
            assert_eq!(state(&d, s.id), SessionState::Closed);
            let link = d.store().pr_review_of(s.id).await.unwrap().unwrap();
            assert!(link.settled, "Desk is done with {}'s review", s.name);
        }
        let r = close.execute(ask(waiting)).await.unwrap();
        assert!(!r.success, "{r:?}");
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains("isn't recorded yet")),
            "{r:?}"
        );
        assert_eq!(state(&d, waiting.id), SessionState::Done);
    })
    .await;
}

/// A session its boss judged done closes even when the hub started again
/// before it had rested (DW-860: the word was kept only in memory, and the
/// nightly update lost it); one the person typed into since stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_judged_done_closes_after_a_restart_and_never_one_the_person_typed_into() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let done = finished(&d, &crew, &base, &plain, "task-done", &boss, How::Started).await;
        let typed = finished(&d, &crew, &base, &plain, "task-typed", &boss, How::Started).await;
        // The hub starts again: what it held in memory is gone, and what
        // the person typed in it before then isn't known, so it rests the
        // hands-off while first.
        crew.forget_said_done(chrono::Duration::hours(2));
        typed_into(&d, &base, &typed).await;

        *crew.close_settle.lock() = chrono::Duration::zero();
        let resting = d.view(done.id).unwrap();
        eventually("why it rests said", async || {
            (crew.kept_said(
                resting.id,
                "its boss said its work is done before the hub started again; it rests 2 hours first, as what the person typed in it before then isn't known",
            ))
            .then_some(())
        })
        .await;
        assert_ne!(state(&d, done.id), SessionState::Closed, "not before it rested");
        // Rested.
        crew.forget_said_done(chrono::Duration::zero());
        eventually("the one judged done closed", async || {
            (state(&d, done.id) == SessionState::Closed).then_some(())
        })
        .await;
        eventually("its close kept with its why", async || {
            (closed_why(&d, since).await
                == vec![(
                    done.id,
                    "It finished its work: the release is out.".to_string(),
                )])
            .then_some(())
        })
        .await;
        eventually("forgotten once closed", async || {
            d.store()
                .said_done_of(done.id)
                .await
                .unwrap()
                .is_none()
                .then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_ne!(
            state(&d, typed.id),
            SessionState::Closed,
            "the person typed into it"
        );
        let typed_v = d.view(typed.id).unwrap();
        assert!(crew.kept_said(
            typed_v.id,
            "the person typed into it or held it in the last 2 hours"
        ));
    })
    .await;
}

/// A pull request a session's account names that GitHub has nothing of
/// for the person (a number named in another repository than its
/// folder's) keeps its finished session open, as one that couldn't be read
/// does: Desk can't tell how the real one stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_github_has_nothing_of_keeps_a_finished_session_open() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let web = base.join("web");
        repo(&web, "git@github.com:acme/web.git");
        let elsewhere =
            finished(&d, &crew, &base, &web, "fix-elsewhere", &boss, How::Started).await;
        super::plan_watch::names_pr(&d, elsewhere.id, 21).await;
        crew.pull_missing("acme/web", 21);

        *crew.close_settle.lock() = chrono::Duration::zero();
        let v = d.view(elsewhere.id).unwrap();
        eventually("why it stays said", async || {
            crew.kept_said(v.id, "GitHub couldn't say how its PR acme/web#21 stands")
                .then_some(())
        })
        .await;
        assert_ne!(state(&d, elsewhere.id), SessionState::Closed);
    })
    .await;
}

/// `s`'s account names a pull request as `id` too, merged onto the one
/// kept, as its next writing would be.
async fn names_as(d: &Desk, s: uuid::Uuid, id: &str) {
    let written = Written {
        done: vec![(
            format!("Opened {id}"),
            vec![Ref {
                kind: RefKind::Pr,
                id: id.to_string(),
                url: None,
            }],
        )],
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

/// VEL-215: a session stays open while a pull request its account names may
/// be open: one Desk can't read or can't place in a repository, whatever
/// else merged, and one past the fifth. A bare number only its folder
/// places is such a one, unless Desk's link or its branch confirms it. Why
/// is said, naming it. Closed by the sweep or asked of its boss alike; one
/// with everything merged, seven of them, still closes.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_desk_cant_read_or_place_keeps_a_session_open_however_many_it_names() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let web = base.join("web");
        repo(&web, "git@github.com:acme/web.git");
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let sha = "a".repeat(40);

        // One merged, one in another repository GitHub has nothing of.
        let unread = finished(&d, &crew, &base, &web, "unread", &boss, How::Started).await;
        names_as(&d, unread.id, "acme/web#30").await;
        seen(&crew, 30, &sha, false, true);
        names_as(&d, unread.id, "acme/api#31").await;
        crew.pull_missing("acme/api", 31);

        // The same, of one started to merge a pull request that merged.
        let merging = finished(&d, &crew, &base, &web, "merge-web-40", &boss, How::Started).await;
        works_on(&d, &merging, 40).await;
        seen(&crew, 40, &sha, false, true);
        // Its own by number alone: Desk's link confirms it.
        names_as(&d, merging.id, "#40").await;
        names_as(&d, merging.id, "acme/api#41").await;
        crew.pull_missing("acme/api", 41);

        // Five merged, and a sixth still open.
        let six = finished(&d, &crew, &base, &web, "six", &boss, How::Started).await;
        for n in 101..=106 {
            names_as(&d, six.id, &format!("acme/web#{n}")).await;
            seen(&crew, n, &sha, n == 106, n != 106);
        }

        // A bare number, in a folder that is no repository.
        let nowhere = finished(&d, &crew, &base, &plain, "nowhere", &boss, How::Started).await;
        names_as(&d, nowhere.id, "#938").await;

        // A bare number that is another repository's: the folder's has none.
        let bare = finished(&d, &crew, &base, &web, "bare", &boss, How::Started).await;
        names_as(&d, bare.id, "acme/web#50").await;
        seen(&crew, 50, &sha, false, true);
        names_as(&d, bare.id, "#745").await;
        crew.pull_missing("acme/web", 745);

        // A bare number the folder's repository has merged: it may be
        // another repository's, which is open.
        let guess = finished(&d, &crew, &base, &web, "guess", &boss, How::Started).await;
        names_as(&d, guess.id, "#60").await;
        seen(&crew, 60, &sha, false, true);

        // One merged from `main` (a promotion, say): being on `main` says
        // nothing of whose number it is.
        let trunk = finished(&d, &crew, &base, &web, "trunk", &boss, How::Started).await;
        names_as(&d, trunk.id, "#63").await;
        crew.pull_seen(
            "acme/web",
            63,
            Pull {
                number: 63,
                merged: true,
                head: Some(super::ships::head_of(&web)),
                branch: Some("main".into()),
                ..Default::default()
            },
        );

        // A bare number confirmed by the branch the folder is on.
        let branched = base.join("web-branched");
        repo(&branched, "git@github.com:acme/web.git");
        git(&branched, &["checkout", "-q", "-b", "fix-62"]);
        let own = finished(
            &d,
            &crew,
            &base,
            &branched,
            "own-branch",
            &boss,
            How::Started,
        )
        .await;
        names_as(&d, own.id, "#62").await;
        crew.pull_seen(
            "acme/web",
            62,
            Pull {
                number: 62,
                merged: true,
                head: Some(sha.clone()),
                branch: Some("fix-62".into()),
                ..Default::default()
            },
        );

        // Every one of seven merged.
        let all = finished(&d, &crew, &base, &web, "all-merged", &boss, How::Started).await;
        for n in 201..=207 {
            names_as(&d, all.id, &format!("acme/web#{n}")).await;
            seen(&crew, n, &sha, false, true);
        }

        *crew.close_settle.lock() = chrono::Duration::zero();
        let kept = [
            (&unread, "GitHub couldn't say how its PR acme/api#31 stands"),
            (
                &merging,
                "GitHub couldn't say how its PR acme/api#41 stands",
            ),
            (&six, "its PR #106 is still open"),
            (
                &nowhere,
                "Desk can't tell which repository the PR it names as \"#938\" is in",
            ),
            (&bare, "GitHub couldn't say how its PR acme/web#745 stands"),
            (
                &guess,
                "it names a PR by number alone, and nothing confirms that is acme/web#60",
            ),
            (
                &trunk,
                "it names a PR by number alone, and nothing confirms that is acme/web#63",
            ),
        ];
        for (s, why) in kept {
            let v = d.view(s.id).unwrap();
            eventually(why, async || crew.kept_said(v.id, why).then_some(())).await;
        }
        eventually("those with everything merged closed", async || {
            [&all, &own]
                .iter()
                .all(|s| state(&d, s.id) == SessionState::Closed)
                .then_some(())
        })
        .await;
        let mut want = vec![
            (all.id, "Its PR #201 merged.".to_string()),
            (own.id, "Its PR #62 merged.".to_string()),
        ];
        want.sort();
        eventually("each close kept with its why", async || {
            (closed_why(&d, since).await == want).then_some(())
        })
        .await;
        for (s, why) in kept {
            assert_ne!(state(&d, s.id), SessionState::Closed, "{}: {why}", s.name);
            let v = d.view(s.id).unwrap();
            let held = crew.close_held(&v, "desk").await;
            assert!(
                held.as_deref()
                    .is_some_and(|h| h.starts_with("It stays open")
                        || h.starts_with("Its PR #106 is still open")),
                "{}: {held:?}",
                s.name
            );
        }
        assert_eq!(closed_why(&d, since).await.len(), 2, "nothing else closed");
    })
    .await;
}

/// VEL-215: whatever its account names, a session stays open over a pull
/// request it was seen to open, and over a branch it committed on and pushed
/// that GitHub can't be asked about. A bare number made in another worktree
/// of its repository is confirmed there.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_session_opened_keeps_it_open_though_its_account_says_nothing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let sha = "a".repeat(40);
        let web = base.join("web");
        repo(&web, "git@github.com:acme/web.git");

        let opened = finished(&d, &crew, &base, &web, "opened", &boss, How::Started).await;
        d.store()
            .opened_pull_put(opened.id, &PrRef::new("acme", "web", 70))
            .await
            .unwrap();
        seen(&crew, 70, &sha, true, false);

        let pushed = base.join("web-pushed");
        repo(&pushed, "git@github.com:acme/web.git");
        let branch = finished(&d, &crew, &base, &pushed, "branch", &boss, How::Started).await;
        git(&pushed, &["checkout", "-q", "-b", "fix-71"]);
        git(&pushed, &["commit", "-q", "--allow-empty", "-m", "Fix"]);
        git(
            &pushed,
            &["update-ref", "refs/remotes/origin/fix-71", "HEAD"],
        );
        // Its upstream is another branch, and it was pushed without `-u`.
        git(
            &pushed,
            &["update-ref", "refs/remotes/origin/release", "HEAD~1"],
        );
        git(
            &pushed,
            &["branch", "-q", "--set-upstream-to=origin/release"],
        );

        let main = base.join("web-main");
        repo(&main, "git@github.com:acme/web.git");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "fix-64", "../web-two"],
        );
        let two = base.join("web-two");
        git(&two, &["commit", "-q", "--allow-empty", "-m", "Fix"]);
        let head = super::ships::head_of(&two);
        git(&two, &["checkout", "-q", "--detach", "HEAD~1"]);
        let second = finished(&d, &crew, &base, &main, "second", &boss, How::Started).await;
        names_as(&d, second.id, "#64").await;
        crew.pull_seen(
            "acme/web",
            64,
            Pull {
                number: 64,
                merged: true,
                head: Some(head),
                branch: Some("fix-64".into()),
                ..Default::default()
            },
        );

        *crew.close_settle.lock() = chrono::Duration::zero();
        let kept = [
            (&opened, "its PR #70 is still open"),
            (
                &branch,
                "GitHub couldn't say whether its branch release has a PR open; GitHub \
                 couldn't say whether its branch fix-71 has a PR open",
            ),
        ];
        for (s, why) in kept {
            eventually(why, async || crew.kept_said(s.id, why).then_some(())).await;
        }
        eventually(
            "the one confirmed by its other worktree closed",
            async || (state(&d, second.id) == SessionState::Closed).then_some(()),
        )
        .await;
        for (s, why) in kept {
            assert_ne!(state(&d, s.id), SessionState::Closed, "{why}");
        }
    })
    .await;
}

/// A session the boss started whose ticket a newer session carries now is
/// finished (DW-860): the sweep closes it, over its open pull request only
/// once the newer one is kept as carrying that one (VEL-215). One whose
/// ticket is still its own stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_a_newer_one_took_its_ticket_from_closes() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        let boss = Party::manager("desk", &super::super::name_of(&overseer));
        let since = chrono::Utc::now();
        let plain = base.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let old = finished(&d, &crew, &base, &plain, "fix-web-61", &boss, How::Started).await;
        works_on(&d, &old, 61).await;
        seen(&crew, 61, &"6".repeat(40), true, false);
        let own = finished(&d, &crew, &base, &plain, "fix-web-62", &boss, How::Started).await;
        works_on(&d, &own, 62).await;
        seen(&crew, 62, &"7".repeat(40), true, false);
        let newer = new_session(&d, &plain, "fix-web-61-again").await;
        let board = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap()
            .id;
        let you = By::you();
        let mut tickets = Vec::new();
        for title in ["The date picker", "The time picker"] {
            let t = d
                .create_ticket(
                    NewTicket {
                        board,
                        title: title.into(),
                        body: String::new(),
                        state: Some(workforce_desk::board::TicketState::Doing),
                        needs: vec![],
                    },
                    &you,
                )
                .await
                .unwrap()
                .ticket
                .id;
            tickets.push(t);
        }
        d.assign_ticket(tickets[0], Some(AssignTo::Session(old.id)), &you)
            .await
            .unwrap();
        d.assign_ticket(tickets[1], Some(AssignTo::Session(own.id)), &you)
            .await
            .unwrap();
        d.assign_ticket(tickets[0], Some(AssignTo::Session(newer.id)), &you)
            .await
            .unwrap();

        *crew.close_settle.lock() = chrono::Duration::zero();
        eventually("held while only it has the pull request", async || {
            crew.kept_said(old.id, "its PR #61 is still open")
                .then_some(())
        })
        .await;
        let pr = PrRef::new("acme", "web", 61);
        d.store().opened_pull_put(newer.id, &pr).await.unwrap();
        eventually("the superseded one closed", async || {
            (state(&d, old.id) == SessionState::Closed).then_some(())
        })
        .await;
        eventually("its close kept with its why", async || {
            (closed_why(&d, since).await
                == vec![(old.id, "A newer session has its ticket.".to_string())])
            .then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_ne!(
            state(&d, own.id),
            SessionState::Closed,
            "its ticket is its own"
        );
        let own_v = d.view(own.id).unwrap();
        assert!(crew.kept_said(own_v.id, "its ticket is still open"));
    })
    .await;
}
