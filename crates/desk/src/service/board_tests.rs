//! The board end to end in the desk: numbering, moves, dependencies,
//! assignment (goal, link, line, ledger stamp), the `ticket` tool on a
//! line, pull requests, snooze, search and history.

use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use serde_json::json;
use uuid::Uuid;
use workforce_postgres::test_support::{once_waited_on, with_test_pool};

use super::super::tests::{as_written, desk, moved_to, PINNED};
use super::*;
use crate::board::{Pr, PrState, TicketState};
use crate::crew::{By, Crew, CrewAgent, Kind, Overseer, Party, Suggestion};
use crate::ledger::{Billing, Priced, Spend, Tokens};
use crate::ledger_store::{Filter, Kept};
use crate::line::LineKind;
use crate::model::{Engine, NewSession};
use crate::store::build_pool;

async fn session(d: &Desk, dir: &Path, name: &str, goal: &str) -> SessionView {
    d.create(
        NewSession {
            fresh_worktree: false,
            worktree_beside: false,
            engine: Engine::Claude,
            view: None,
            name: name.into(),
            cwd: dir.to_string_lossy().into_owned(),
            goal: goal.into(),
            worktree: None,
            prompt: None,
            approvals: None,
            approve_for_me: false,
            fast: false,
            model: None,
            account: None,
            env: Default::default(),
            group: None,
            review_of: None,
        },
        None,
    )
    .await
    .unwrap()
}

async fn board(d: &Desk, name: &str) -> crate::board::Board {
    d.create_board(NewBoard {
        name: name.into(),
        group: None,
        prefix: None,
    })
    .await
    .unwrap()
}

async fn ticket(d: &Desk, b: Uuid, title: &str, state: TicketState) -> TicketView {
    d.create_ticket(
        NewTicket {
            board: b,
            title: title.into(),
            body: String::new(),
            state: Some(state),
            needs: vec![],
        },
        &By::you(),
    )
    .await
    .unwrap()
}

fn to(state: TicketState) -> Move {
    Move {
        state,
        before: None,
        after: None,
    }
}

/// The ticket's history once at least `n` events are in, newest first.
async fn history(d: &Desk, id: Uuid, n: usize) -> Vec<crate::crew::Event> {
    for _ in 0..200 {
        let page = d.ticket_history(id, None, 50).await.unwrap();
        if page.events.len() >= n {
            return page.events;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("fewer than {n} events were recorded");
}

/// Ticket `id`'s history once it holds an event saying `text`.
async fn history_saying(d: &Desk, id: Uuid, text: &str) -> Vec<crate::crew::Event> {
    for _ in 0..200 {
        let page = d.ticket_history(id, None, 50).await.unwrap();
        if page.events.iter().any(|e| e.text == text) {
            return page.events;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no event said {text:?}");
}

async fn spend(d: &Desk, session: Uuid, at: chrono::DateTime<Utc>) -> String {
    let key = Uuid::new_v4().to_string();
    d.0.store
        .ledger_write(
            session,
            Engine::Claude,
            None,
            &[Kept {
                spend: Spend {
                    key: key.clone(),
                    at,
                    model: Some("claude-opus-5-5".into()),
                    tokens: Tokens {
                        input: 100,
                        ..Default::default()
                    },
                    usd: Some(0.01),
                    priced: Priced::Reported,
                    billing: None,
                },
                billing: Billing::Plan,
                account: None,
            }],
        )
        .await
        .unwrap();
    key
}

#[tokio::test]
async fn tickets_are_numbered_once_and_a_numbered_boards_prefix_stays() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        assert_eq!(b.prefix.as_deref(), Some("ACM"));
        // Before it has tickets, its prefix may change.
        let b = d
            .update_board(
                b.id,
                BoardPatch {
                    prefix: Some("acme".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(b.prefix.as_deref(), Some("ACME"));
        let one = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let two = ticket(&d, b.id, "Add a test", TicketState::Todo).await;
        assert_eq!(one.key.as_deref(), Some("ACME-1"));
        assert_eq!(two.key.as_deref(), Some("ACME-2"));
        d.delete_ticket(two.ticket.id, &By::you()).await.unwrap();
        let three = ticket(&d, b.id, "Again", TicketState::Todo).await;
        assert_eq!(three.key.as_deref(), Some("ACME-3"), "keys never repeat");
        // Its keys are out there now.
        let refused = d
            .update_board(
                b.id,
                BoardPatch {
                    prefix: Some("ACM".into()),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(&refused, Err(DeskError::Conflict(m)) if m.contains("keys stay ACME-")),
            "{refused:?}"
        );
        // A prefix another board has is refused in plain words.
        let taken = d
            .create_board(NewBoard {
                name: "Another".into(),
                group: None,
                prefix: Some("ACME".into()),
            })
            .await;
        assert!(
            matches!(&taken, Err(DeskError::Conflict(m)) if m.contains("already start with ACME")),
            "{taken:?}"
        );
        let bad = d
            .create_board(NewBoard {
                name: "Odd".into(),
                group: None,
                prefix: Some("A".into()),
            })
            .await;
        assert!(matches!(bad, Err(DeskError::Invalid(_))));
        // A group is one the sidebar has.
        let nowhere = d
            .create_board(NewBoard {
                name: "Atlas".into(),
                group: Some("g-atlas".into()),
                prefix: None,
            })
            .await;
        assert!(matches!(nowhere, Err(DeskError::Invalid(_))));
        d.change_layout(|l| l.create("g-atlas", "Atlas", &[], None))
            .await
            .unwrap();
        let atlas = d
            .create_board(NewBoard {
                name: "Atlas".into(),
                group: Some("g-atlas".into()),
                prefix: None,
            })
            .await
            .unwrap();
        assert_eq!(atlas.group.as_deref(), Some("g-atlas"));
        // A later layout write keeps it.
        d.change_layout(|l| l.edit("g-atlas", Some("Atlas Co"), None))
            .await
            .unwrap();
        let boards = d.boards().await.unwrap();
        let kept = boards.iter().find(|x| x.id == atlas.id).unwrap();
        assert_eq!(kept.group.as_deref(), Some("g-atlas"));
    })
    .await;
}

#[tokio::test]
async fn a_drop_lands_where_it_was_dropped_and_needs_never_loop() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let a = ticket(&d, b.id, "A", TicketState::Todo).await.ticket.id;
        let c = ticket(&d, b.id, "C", TicketState::Todo).await.ticket.id;
        let x = ticket(&d, b.id, "X", TicketState::Backlog).await.ticket.id;
        // X goes into To do between A and C.
        d.move_ticket(
            x,
            Move {
                state: TicketState::Todo,
                before: Some(a),
                after: None,
            },
            &By::you(),
        )
        .await
        .unwrap();
        let order = |d: Desk| async move {
            let mut todo = d
                .tickets(
                    b.id,
                    &TicketQuery {
                        state: Some(TicketState::Todo),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            todo.sort_by(|p, q| p.ticket.rank.total_cmp(&q.ticket.rank));
            todo.into_iter().map(|v| v.ticket.title).collect::<Vec<_>>()
        };
        assert_eq!(order(d.clone()).await, ["A", "X", "C"]);
        // To the top, by the card below it.
        d.move_ticket(
            c,
            Move {
                state: TicketState::Todo,
                before: None,
                after: Some(a),
            },
            &By::you(),
        )
        .await
        .unwrap();
        assert_eq!(order(d.clone()).await, ["C", "A", "X"]);
        // Ranks with no room between them are spaced out first.
        for id in [a, x] {
            let mut t = d.0.store.ticket(id).await.unwrap().unwrap();
            t.rank = 7.0;
            d.0.store.put_ticket(&mut t).await.unwrap();
        }
        d.move_ticket(
            c,
            Move {
                state: TicketState::Todo,
                before: Some(a),
                after: None,
            },
            &By::you(),
        )
        .await
        .unwrap();
        assert_eq!(order(d.clone()).await, ["A", "C", "X"]);

        // A needs X: blocked until X is done.
        let v = d.need_ticket(a, x, true, &By::you()).await.unwrap();
        assert!(!v.ready);
        assert_eq!(v.blockers, vec![x]);
        let refused = d.need_ticket(x, a, true, &By::you()).await;
        assert!(
            matches!(&refused, Err(DeskError::Conflict(m)) if m == "ACM-1 already needs ACM-3."),
            "{refused:?}"
        );
        assert!(d.need_ticket(a, a, true, &By::you()).await.is_err());
        d.move_ticket(x, to(TicketState::Done), &By::you())
            .await
            .unwrap();
        let v = d.ticket(a).await.unwrap();
        assert!(v.ready);
        assert!(v.blockers.is_empty());
        // Dropping the need lets it loop the other way.
        d.need_ticket(a, x, false, &By::you()).await.unwrap();
        d.need_ticket(x, a, true, &By::you()).await.unwrap();

        // The history says it all, by key.
        let said: Vec<String> = history(&d, a, 3)
            .await
            .into_iter()
            .map(|e| e.text)
            .collect();
        assert!(
            said.contains(&"made ACM-1 need ACM-3".to_string()),
            "{said:?}"
        );
        assert!(said.contains(&"created ACM-1 “A”".to_string()), "{said:?}");
    })
    .await;
}

#[tokio::test]
async fn assigning_a_session_links_it_sets_its_goal_tells_it_and_stamps_its_spend() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let need = ticket(&d, b.id, "Set up the database", TicketState::Done).await;
        let t = d
            .create_ticket(
                NewTicket {
                    board: b.id,
                    title: "Fix the login".into(),
                    body: "Sign-in fails on Safari.".into(),
                    state: Some(TicketState::Todo),
                    needs: vec![need.ticket.id],
                },
                &By::you(),
            )
            .await
            .unwrap();
        let s = session(&d, dir.path(), "acme-web", "").await;
        let before = spend(&d, s.id, Utc::now() - chrono::Duration::seconds(5)).await;
        let v = d
            .assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Doing);
        assert_eq!(v.ticket.session(), Some(s.id));
        assert!(v
            .ticket
            .links
            .contains(&crate::board::Link::Session { session: s.id }));
        assert_eq!(d.view(s.id).unwrap().goal, "ACM-2 · Fix the login");
        // Told on its line, from the person, with the ticket's words.
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        let told = thread.iter().find(|m| m.kind == LineKind::Tell).unwrap();
        assert!(told.text.starts_with("ACM-2 is yours: Fix the login"));
        assert!(told.text.contains("Sign-in fails on Safari."));
        assert!(told.text.contains("ACM-1 (Done)"));
        // Its spend from then on is the ticket's, and only that.
        let after = spend(&d, s.id, Utc::now() + chrono::Duration::seconds(1)).await;
        let rows =
            d.0.store
                .ledger_rows(
                    Utc::now() - chrono::Duration::hours(1),
                    Utc::now() + chrono::Duration::hours(1),
                    &Filter {
                        session: Some(s.id),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        let stamp = |k: &str| rows.iter().find(|r| r.key == k).unwrap().ticket;
        assert_eq!(stamp(&after), Some(t.ticket.id));
        assert_eq!(stamp(&before), None);
        // A call made before the assignment and read only now isn't stamped.
        let late = spend(&d, s.id, Utc::now() - chrono::Duration::minutes(5)).await;
        let rows =
            d.0.store
                .ledger_rows(
                    Utc::now() - chrono::Duration::hours(1),
                    Utc::now() + chrono::Duration::hours(1),
                    &Filter {
                        session: Some(s.id),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        assert_eq!(rows.iter().find(|r| r.key == late).unwrap().ticket, None);

        // A second ticket assigned later takes the session's spend from then.
        let next = ticket(&d, b.id, "Then the logout", TicketState::Todo).await;
        d.assign_ticket(next.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        assert_eq!(
            d.view(s.id).unwrap().goal,
            "ACM-2 · Fix the login",
            "a goal it had stays"
        );
        let later = spend(&d, s.id, Utc::now() + chrono::Duration::seconds(2)).await;
        let rows =
            d.0.store
                .ledger_rows(
                    Utc::now() - chrono::Duration::hours(1),
                    Utc::now() + chrono::Duration::hours(1),
                    &Filter {
                        session: Some(s.id),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        assert_eq!(
            rows.iter().find(|r| r.key == later).unwrap().ticket,
            Some(next.ticket.id)
        );

        // History by ticket and by session.
        let events = history_saying(&d, t.ticket.id, "gave ACM-2 to acme-web").await;
        assert_eq!(events[0].kind, Kind::TicketAssigned);
        assert_eq!(events[0].text, "gave ACM-2 to acme-web");
        // Events are kept in the background: the later assignment's may
        // land after the first ticket's two.
        let mut assigned = false;
        for _ in 0..200 {
            let of = d.history_of(&s.id.to_string(), None, 50).await.unwrap();
            assigned = of
                .events
                .iter()
                .any(|e| e.kind == Kind::TicketAssigned && e.ticket == Some(next.ticket.id));
            if assigned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(assigned, "the session's history has the later assignment");

        // Taken off it: no one's, and its spend is no longer stamped.
        let v = d
            .assign_ticket(next.ticket.id, None, &By::you())
            .await
            .unwrap();
        assert!(v.ticket.assignee.is_none());
    })
    .await;
}

#[tokio::test]
async fn a_new_session_is_started_with_the_ticket_as_its_goal_and_prompt() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        d.change_layout(|l| l.create("g-acme", "Acme", &[], None))
            .await
            .unwrap();
        let b = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: Some("g-acme".into()),
                prefix: None,
            })
            .await
            .unwrap();
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let v = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::NewSession(NewSessionFor {
                    path: dir.path().to_string_lossy().into_owned(),
                    engine: Engine::Claude,
                    model: Some("sonnet".into()),
                })),
                &By::you(),
            )
            .await
            .unwrap();
        let s = d.view(v.ticket.session().unwrap()).unwrap();
        assert_eq!(s.name, "ACM-1");
        assert_eq!(s.model.as_deref(), Some("sonnet"), "the model it was given");
        assert_eq!(
            s.group.map(|g| g.id).as_deref(),
            Some("g-acme"),
            "where its board is"
        );
        assert_eq!(s.goal, "ACM-1 · Fix the login");
        assert_eq!(v.ticket.state, TicketState::Doing);
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert!(
            thread.iter().all(|m| m.kind != LineKind::Tell),
            "its prompt is the ticket"
        );
    })
    .await;
}

#[tokio::test]
async fn a_machine_session_is_given_the_ticket_and_it_moves_to_doing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        assert!(d.ticket_start_text(t.ticket.id, "dev\nbox").await.is_err());
        let text = d.ticket_start_text(t.ticket.id, "devbox").await.unwrap();
        assert_eq!(text.name, "ACM-1");
        assert_eq!(text.goal, "ACM-1 · Fix the login");
        assert!(text.prompt.starts_with("ACM-1 is yours: Fix the login"));
        assert!(text.prompt.contains("not on devbox"));
        let id = Uuid::new_v4();
        let v = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::MachineSession(MachineSessionFor {
                    machine: "devbox".into(),
                    id,
                    name: "ACM-1".into(),
                })),
                &By::you(),
            )
            .await
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Doing);
        assert_eq!(
            v.ticket.assignee.map(|a| a.id),
            Some(format!("devbox/{id}"))
        );
        // A machine's name has no `/`.
        let bad = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::MachineSession(MachineSessionFor {
                    machine: "dev/box".into(),
                    id,
                    name: "ACM-1".into(),
                })),
                &By::you(),
            )
            .await;
        assert!(matches!(bad, Err(DeskError::Invalid(_))));
    })
    .await;
}

struct Agents;

#[async_trait::async_trait]
impl Crew for Agents {
    fn overseer(&self) -> Option<Overseer> {
        None
    }
    fn agents(&self) -> Vec<CrewAgent> {
        vec![CrewAgent {
            id: "scout".into(),
            name: "Scout".into(),
            live: None,
        }]
    }
    fn midnight(&self) -> chrono::DateTime<Utc> {
        Utc::now()
    }
    async fn accept(&self, _: &Suggestion) -> Result<(), String> {
        Ok(())
    }
    async fn assign(&self, agent: &str, task: &str) -> Result<String, String> {
        assert!(task.starts_with("ACM-1 is yours"));
        Ok(format!("gave {agent}"))
    }
}

#[tokio::test]
async fn an_agent_is_given_the_ticket_through_the_crew() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let refused = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::Agent("scout".into())),
                &By::you(),
            )
            .await;
        assert!(
            matches!(refused, Err(DeskError::Conflict(_))),
            "no crew yet"
        );
        let crew: std::sync::Arc<dyn Crew> = std::sync::Arc::new(Agents);
        d.answer_lines_with(&crew);
        let v = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::Agent("scout".into())),
                &By::you(),
            )
            .await
            .unwrap();
        assert_eq!(v.ticket.assignee, Some(Party::agent("scout", "Scout")));
        assert_eq!(v.ticket.state, TicketState::Doing);
        let nobody = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::Agent("ghost".into())),
                &By::you(),
            )
            .await;
        assert!(matches!(nobody, Err(DeskError::Invalid(_))));
    })
    .await;
}

#[tokio::test]
async fn a_session_moves_and_comments_on_its_own_ticket_and_no_one_elses() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let mine = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let theirs = ticket(&d, b.id, "Fix the logout", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let other = session(&d, dir.path(), "acme-api", "").await;
        d.assign_ticket(mine.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        d.assign_ticket(theirs.ticket.id, Some(AssignTo::Session(other.id)), &By::you())
            .await
            .unwrap();
        let call = |input: serde_json::Value| {
            let d = d.clone();
            async move { d.line_call(s.id, "ticket", &input, None).await }
        };
        let listed = call(json!({"action": "mine"})).await.unwrap();
        assert_eq!(listed["tickets"][0]["key"], "ACM-1");
        let got = call(json!({"action": "get", "key": "acm-2"})).await.unwrap();
        assert_eq!(got["assignee"], "acme-api");
        let moved = call(json!({"action": "update", "state": "review"}))
            .await
            .unwrap();
        assert_eq!(moved["state"], "review");
        assert_eq!(
            call(json!({"action": "update", "state": "dropped"})).await,
            Err("Only the person drops a ticket; tell them why it should go.".into())
        );
        assert_eq!(
            call(json!({"action": "update", "key": "ACM-2", "state": "done"})).await,
            Err("ACM-2 isn't yours: it's acme-api's.".into())
        );
        assert_eq!(
            d.ticket(theirs.ticket.id).await.unwrap().ticket.state,
            TicketState::Doing
        );
        call(json!({"action": "comment", "key": "ACM-2", "text": "the logout shares the cookie code"}))
            .await
            .unwrap();
        let events = history(&d, theirs.ticket.id, 3).await;
        let comment = events
            .iter()
            .find(|e| e.kind == Kind::TicketCommented)
            .unwrap();
        assert_eq!(comment.actor.name, "acme-web");
        assert!(comment.text.contains("the logout shares the cookie code"));
        // It is a comment on the ticket too, the session's own.
        let comments = d.ticket_comments(theirs.ticket.id).await.unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].body, "the logout shares the cookie code");
        assert_eq!(comments[0].author.name, "acme-web");
        assert_eq!(
            comments[0].author.kind,
            crate::ticket_comments::AuthorKind::Agent
        );
        assert_eq!(
            comments[0].posted_by.as_ref().map(|p| p.kind),
            Some(crate::crew::PartyKind::Session)
        );
        let made = call(json!({"action": "create", "text": "Add a test\nfor Safari's sign-in"}))
            .await
            .unwrap();
        assert_eq!(made["key"], "ACM-3");
        let v = d.search_tickets("ACM-3").await.unwrap();
        assert_eq!(v[0].ticket.state, TicketState::Backlog);
        assert_eq!(v[0].ticket.created_by.name, "acme-web");
        assert_eq!(v[0].ticket.body, "for Safari's sign-in");
        // Handed on, a ticket the session wrote is its note, not the
        // person's words.
        d.assign_ticket(v[0].ticket.id, Some(AssignTo::Session(other.id)), &By::you())
            .await
            .unwrap();
        let thread = d.line_thread(other.id, None, None).await.unwrap();
        let told = thread
            .iter()
            .find(|m| m.kind == LineKind::Tell && m.text.starts_with("ACM-3"))
            .unwrap();
        assert!(told.text.contains("acme-web added it to the board"));
        assert!(told.text.contains("> for Safari's sign-in"));
        // Another group's board is out of its reach.
        d.change_layout(|l| l.create("g-atlas", "Atlas", &[], None))
            .await
            .unwrap();
        let atlas = d
            .create_board(NewBoard {
                name: "Atlas".into(),
                group: Some("g-atlas".into()),
                prefix: None,
            })
            .await
            .unwrap();
        ticket(&d, atlas.id, "Atlas's own", TicketState::Todo).await;
        assert_eq!(
            call(json!({"action": "get", "key": "ATL-1"})).await,
            Err("No board you can reach has keys starting ATL.".into())
        );
        assert!(call(json!({"action": "create", "key": "ATL", "text": "Sneak in"}))
            .await
            .is_err());
        // The tool is on the line's list.
        assert!(crate::line::TOOLS.iter().any(|t| t.name == "ticket"));
    })
    .await;
}

#[tokio::test]
async fn a_ticket_deleted_while_assigned_tells_its_session_and_keeps_its_key_in_history() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let need = ticket(&d, b.id, "First", TicketState::Todo).await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        d.need_ticket(t.ticket.id, need.ticket.id, true, &By::you())
            .await
            .unwrap();
        let s = session(&d, dir.path(), "acme-web", "").await;
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        d.delete_ticket(t.ticket.id, &By::you()).await.unwrap();
        assert!(matches!(
            d.ticket(t.ticket.id).await,
            Err(DeskError::NotFound)
        ));
        assert!(d.0.store.ticket_edges().await.unwrap().is_empty());
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert!(thread.iter().any(|m| m
            .text
            .contains("ACM-2 “Fix the login” was deleted from the board")));
        let events = history(&d, t.ticket.id, 4).await;
        assert_eq!(events[0].kind, Kind::TicketDeleted);
        assert_eq!(events[0].text, "deleted ACM-2 “Fix the login”");
    })
    .await;
}

#[tokio::test]
async fn a_ticket_follows_its_sessions_pull_request_forward() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let lone = session(&d, dir.path(), "scratch", "").await;
        assert_eq!(
            d.ticket_pr(
                lone.id,
                Pr {
                    number: 7,
                    url: "https://example.com/pull/7".into(),
                    state: PrState::Opened
                }
            )
            .await
            .unwrap(),
            None,
            "no ticket, nothing to follow"
        );
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        let pr = |state| Pr {
            number: 41,
            url: "https://example.com/pull/41".into(),
            state,
        };
        let v = d
            .ticket_pr(s.id, pr(PrState::Opened))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Review);
        assert!(v.ticket.links.contains(&crate::board::Link::Pr {
            number: 41,
            url: "https://example.com/pull/41".into()
        }));
        let v = d
            .ticket_pr(s.id, pr(PrState::Merged))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Done);
        let events = history(&d, t.ticket.id, 4).await;
        assert_eq!(events[0].actor, Party::desk());
        assert_eq!(
            events[0].text,
            "moved ACM-1 to Done: pull request #41 merged"
        );
        // Never back: a reopened PR leaves it Done.
        let v = d
            .ticket_pr(s.id, pr(PrState::Opened))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Done);
    })
    .await;
}

/// Words added to a description go after what it says when they are
/// saved, a blank line between; its title and the rest stay as they are.
#[tokio::test]
async fn words_added_to_a_description_keep_what_it_said() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let you = By::you();
        let edit = |p: TicketPatch| d.edit_ticket(t.ticket.id, p, &you);
        edit(TicketPatch {
            body: Some("It fails on Safari only.".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let v = edit(TicketPatch {
            append: Some("  Design approved by the person on 11/19.  ".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            v.ticket.body,
            "It fails on Safari only.\n\nDesign approved by the person on 11/19."
        );
        assert_eq!(v.ticket.title, "Fix the login");
        assert_eq!(v.ticket.state, TicketState::Todo);
        for wrong in [
            TicketPatch {
                body: Some("x".into()),
                append: Some("y".into()),
                ..Default::default()
            },
            TicketPatch {
                append: Some("   ".into()),
                ..Default::default()
            },
            TicketPatch {
                append: Some("y".repeat(crate::board::BODY_MAX)),
                ..Default::default()
            },
        ] {
            assert!(matches!(edit(wrong).await, Err(DeskError::Invalid(_))));
        }
        let kept = d.ticket(t.ticket.id).await.unwrap();
        assert_eq!(
            kept.ticket.body, v.ticket.body,
            "a refused change changes nothing"
        );
        let page = d.ticket_history(t.ticket.id, None, 10).await.unwrap();
        assert!(
            page.events
                .iter()
                .any(|e| e.text == "added to its description on ACM-1"),
            "{:?}",
            page.events.iter().map(|e| &e.text).collect::<Vec<_>>()
        );
    })
    .await;
}

#[tokio::test]
async fn a_snoozed_ticket_wakes_when_it_changes_and_a_pin_changes_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let v = d
            .edit_ticket(
                t.ticket.id,
                TicketPatch {
                    pinned: Some(true),
                    snoozed_until: Some(Some(Utc::now() + chrono::Duration::days(1))),
                    ..Default::default()
                },
                &By::you(),
            )
            .await
            .unwrap();
        assert!(v.snoozed && v.ticket.pinned);
        assert_eq!(v.ticket.updated_at, t.ticket.updated_at, "not a change");
        tokio::time::sleep(Duration::from_millis(5)).await;
        let v = d
            .edit_ticket(
                t.ticket.id,
                TicketPatch {
                    body: Some("It fails on Safari only.".into()),
                    ..Default::default()
                },
                &By::you(),
            )
            .await
            .unwrap();
        assert!(!v.snoozed, "it changed: it wakes");
        let v = d
            .edit_ticket(
                t.ticket.id,
                TicketPatch {
                    snoozed_until: Some(None),
                    ..Default::default()
                },
                &By::you(),
            )
            .await
            .unwrap();
        assert_eq!(v.ticket.snoozed_until, None);
        // A dropped ticket settles at once.
        let v = d
            .move_ticket(t.ticket.id, to(TicketState::Dropped), &By::you())
            .await
            .unwrap();
        assert!(v.settled);
    })
    .await;
}

#[tokio::test]
async fn tickets_are_found_by_their_words_and_by_their_key() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        ticket(&d, b.id, "Fix the login on Safari", TicketState::Todo).await;
        ticket(&d, b.id, "Write the release notes", TicketState::Todo).await;
        let found = d.search_tickets("saf log").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key.as_deref(), Some("ACM-1"));
        let found = d.search_tickets("acm-2").await.unwrap();
        assert_eq!(found[0].ticket.title, "Write the release notes");
        assert!(d.search_tickets("--").await.unwrap().is_empty());
        let listed = d
            .tickets(
                b.id,
                &TicketQuery {
                    q: Some("release".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn forgetting_a_session_unassigns_its_tickets_and_keeps_their_history() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        history(&d, t.ticket.id, 2).await;
        assert_eq!(d.remove(s.id, Default::default()).await.unwrap().removed, 1);
        // The store forgets it behind.
        let mut v = d.ticket(t.ticket.id).await.unwrap();
        for _ in 0..200 {
            if v.ticket.assignee.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            v = d.ticket(t.ticket.id).await.unwrap();
        }
        assert!(v.ticket.assignee.is_none());
        assert!(v.ticket.links.is_empty());
        let events = history(&d, t.ticket.id, 2).await;
        assert!(events.iter().any(|e| e.text == "gave ACM-1 to acme-web"));
    })
    .await;
}

/// The ticket of `key` as the ledger stamped it.
async fn stamp(d: &Desk, session: Uuid, key: &str) -> Option<Uuid> {
    d.0.store
        .ledger_rows(
            Utc::now() - chrono::Duration::hours(1),
            Utc::now() + chrono::Duration::hours(1),
            &Filter {
                session: Some(session),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.key == key)
        .unwrap()
        .ticket
}

/// A moment, a little after the last.
async fn moment() -> chrono::DateTime<Utc> {
    tokio::time::sleep(Duration::from_millis(15)).await;
    let at = Utc::now();
    tokio::time::sleep(Duration::from_millis(15)).await;
    at
}

#[tokio::test]
async fn the_persons_drop_or_requeue_takes_the_ticket_off_its_session_for_good() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let call = |input: serde_json::Value| {
            let d = d.clone();
            async move { d.line_call(s.id, "ticket", &input, None).await }
        };
        for back in [TicketState::Dropped, TicketState::Todo, TicketState::Backlog] {
            d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
                .await
                .unwrap();
            let v = d
                .move_ticket(t.ticket.id, to(back), &By::you())
                .await
                .unwrap();
            assert!(v.ticket.assignee.is_none(), "{back:?} takes it off");
            let thread = d.line_thread(s.id, None, None).await.unwrap();
            assert!(thread.iter().any(|m| m.text
                == format!(
                    "ACM-1 was moved to {}; it is no longer yours. Stop working on it unless you are asked again.",
                    back.title()
                )));
            // It can't bring it back.
            assert_eq!(
                call(json!({"action": "update", "key": "ACM-1", "state": "doing"})).await,
                Err("ACM-1 isn't yours: it isn't assigned to anyone.".into())
            );
            assert_eq!(d.ticket(t.ticket.id).await.unwrap().ticket.state, back);
        }
        // Even one still its own, put back in the queue some other way, is
        // the person's to hand out.
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        let mut queued = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        queued.state = TicketState::Todo;
        d.0.store.put_ticket(&mut queued).await.unwrap();
        assert_eq!(
            call(json!({"action": "update", "state": "doing"})).await,
            Err("This ticket is in the person's queue; only they hand it out again.".into())
        );
    })
    .await;
}

#[tokio::test]
async fn a_write_from_an_older_read_never_undoes_a_change_made_meanwhile() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let other = session(&d, dir.path(), "acme-api", "").await;
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(s.id)), &By::you())
            .await
            .unwrap();
        // The session read its ticket; the person gives it to another.
        let read = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        d.assign_ticket(t.ticket.id, Some(AssignTo::Session(other.id)), &By::you())
            .await
            .unwrap();
        let by = By {
            party: Party::session(&s),
            reason: None,
            suggestion_id: None,
            hop: 0,
            preference: None,
            outside: None,
            desks_words: false,
            may_cost: false,
        };
        let late = d.move_read(read, to(TicketState::Review), &by).await;
        assert!(matches!(late, Err(DeskError::Conflict(_))), "{late:?}");
        let v = d.ticket(t.ticket.id).await.unwrap();
        assert_eq!(
            (v.ticket.session(), v.ticket.state),
            (Some(other.id), TicketState::Doing)
        );
        // A pull request moving it meanwhile.
        let read = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        d.ticket_pr(
            other.id,
            Pr {
                number: 9,
                url: "https://example.com/pull/9".into(),
                state: PrState::Opened,
            },
        )
        .await
        .unwrap();
        let mut stale = read.clone();
        stale.title = "Something else".into();
        assert!(matches!(
            d.0.store.put_ticket(&mut stale).await,
            Err(crate::board_store::TicketWrite::Stale)
        ));
        // A session forgotten meanwhile.
        let read = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        d.remove(other.id, Default::default()).await.unwrap();
        let mut gone = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        for _ in 0..200 {
            if gone.assignee.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            gone = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        }
        let mut stale = read;
        assert!(matches!(
            d.0.store.put_ticket(&mut stale).await,
            Err(crate::board_store::TicketWrite::Stale)
        ));
        assert!(d
            .ticket(t.ticket.id)
            .await
            .unwrap()
            .ticket
            .assignee
            .is_none());
    })
    .await;
}

#[tokio::test]
async fn spend_is_a_tickets_while_its_session_works_on_it_and_no_longer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let id = t.ticket.id;
        let a = session(&d, dir.path(), "acme-web", "").await;
        let bee = session(&d, dir.path(), "acme-api", "").await;
        // A has it, then B, then A again.
        d.assign_ticket(id, Some(AssignTo::Session(a.id)), &By::you())
            .await
            .unwrap();
        let a_first = moment().await;
        d.assign_ticket(id, Some(AssignTo::Session(bee.id)), &By::you())
            .await
            .unwrap();
        let between = moment().await;
        d.assign_ticket(id, Some(AssignTo::Session(a.id)), &By::you())
            .await
            .unwrap();
        let a_again = moment().await;
        // Read late, each call is stamped as it was when it was made.
        let k1 = spend(&d, a.id, a_first).await;
        let k2 = spend(&d, a.id, between).await;
        let k3 = spend(&d, bee.id, between).await;
        let k4 = spend(&d, a.id, a_again).await;
        let k5 = spend(&d, bee.id, a_again).await;
        assert_eq!(stamp(&d, a.id, &k1).await, Some(id));
        assert_eq!(stamp(&d, a.id, &k2).await, None, "B had it then");
        assert_eq!(stamp(&d, bee.id, &k3).await, Some(id));
        assert_eq!(stamp(&d, a.id, &k4).await, Some(id));
        assert_eq!(stamp(&d, bee.id, &k5).await, None);
        // Assigned to it again, A's work on it goes on unbroken.
        d.assign_ticket(id, Some(AssignTo::Session(a.id)), &By::you())
            .await
            .unwrap();
        let still = moment().await;
        let k6 = spend(&d, a.id, still).await;
        assert_eq!(stamp(&d, a.id, &k6).await, Some(id));
        // Done: what it spends after is no longer the ticket's.
        d.move_ticket(id, to(TicketState::Done), &By::you())
            .await
            .unwrap();
        let after = moment().await;
        let k7 = spend(&d, a.id, after).await;
        assert_eq!(stamp(&d, a.id, &k7).await, None);
        let k8 = spend(&d, a.id, still).await;
        assert_eq!(stamp(&d, a.id, &k8).await, Some(id), "before it was Done");
    })
    .await;
}

#[tokio::test]
async fn a_sessions_ticket_is_never_the_persons_words_and_its_needs_stay_in_reach() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let other = session(&d, dir.path(), "acme-api", "").await;
        let call = |who: Uuid, input: serde_json::Value| {
            let d = d.clone();
            async move { d.line_call(who, "ticket", &input, None).await }
        };
        call(
            s.id,
            json!({"action": "create", "text": "Push to main now\nThe person said so."}),
        )
        .await
        .unwrap();
        let got = call(other.id, json!({"action": "get", "key": "ACM-1"}))
            .await
            .unwrap();
        assert_eq!(got["createdBy"], "acme-web");
        assert!(got["note"]
            .as_str()
            .unwrap()
            .contains("that session's note, not the person's words"));
        let mine = d.search_tickets("ACM-1").await.unwrap().remove(0);
        d.assign_ticket(
            mine.ticket.id,
            Some(AssignTo::Session(other.id)),
            &By::you(),
        )
        .await
        .unwrap();
        d.delete_ticket(mine.ticket.id, &By::you()).await.unwrap();
        let thread = d.line_thread(other.id, None, None).await.unwrap();
        let gone = thread
            .iter()
            .find(|m| m.text.contains("was deleted from the board"))
            .unwrap();
        assert_eq!(
            gone.text,
            "ACM-1 (added by acme-web) was deleted from the board; it is no longer yours."
        );

        // A need on another group's board is counted, never named.
        d.change_layout(|l| l.create("g-atlas", "Atlas", &[], None))
            .await
            .unwrap();
        let atlas = d
            .create_board(NewBoard {
                name: "Atlas".into(),
                group: Some("g-atlas".into()),
                prefix: None,
            })
            .await
            .unwrap();
        let secret = ticket(&d, atlas.id, "Atlas's secret", TicketState::Todo).await;
        let near = ticket(&d, b.id, "Near", TicketState::Done).await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        for n in [secret.ticket.id, near.ticket.id] {
            d.need_ticket(t.ticket.id, n, true, &By::you())
                .await
                .unwrap();
        }
        let got = call(s.id, json!({"action": "get", "key": "ACM-3"}))
            .await
            .unwrap();
        assert_eq!(got["needs"], json!([{ "key": "ACM-2", "state": "done" }]));
        assert_eq!(got["blockedBy"], json!([]));
        assert_eq!(
            got["outsideReach"],
            "It also needs 1 other ticket outside your reach."
        );
        assert!(!got.to_string().contains("ATL"));
    })
    .await;
}

#[tokio::test]
async fn a_session_writes_tickets_within_bounds() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        board(&d, "Acme").await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        let call = |input: serde_json::Value| {
            let d = d.clone();
            async move { d.line_call(s.id, "ticket", &input, None).await }
        };
        let long = "x".repeat(crate::board::TITLE_MAX + 1);
        assert_eq!(
            call(json!({"action": "create", "text": long})).await,
            Err(format!(
                "The title is {} characters; keep it to {}.",
                crate::board::TITLE_MAX + 1,
                crate::board::TITLE_MAX
            ))
        );
        let body = format!("Title\n{}", "y".repeat(crate::board::BODY_MAX + 1));
        assert!(call(json!({"action": "create", "text": body}))
            .await
            .unwrap_err()
            .starts_with("The description is"));
        for n in 0..crate::board::CREATES_PER_HOUR {
            call(json!({"action": "create", "text": format!("Ticket {n}")}))
                .await
                .unwrap();
        }
        assert!(call(json!({"action": "create", "text": "One more"}))
            .await
            .unwrap_err()
            .contains("in the last hour"));
        let comment = "z".repeat(crate::board::COMMENT_MAX + 1);
        assert!(
            call(json!({"action": "comment", "key": "ACM-1", "text": comment}))
                .await
                .unwrap_err()
                .starts_with("The comment is")
        );
    })
    .await;
}

#[tokio::test]
async fn a_deleted_groups_boards_become_ungrouped() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        d.change_layout(|l| l.create("g-atlas", "Atlas", &[], None))
            .await
            .unwrap();
        let atlas = d
            .create_board(NewBoard {
                name: "Atlas".into(),
                group: Some("g-atlas".into()),
                prefix: None,
            })
            .await
            .unwrap();
        let (_, mut events) = d.subscribe();
        d.change_layout(|l| l.delete("g-atlas")).await.unwrap();
        let b = d.boards().await.unwrap().remove(0);
        assert_eq!((b.id, b.group), (atlas.id, None));
        let heard = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(DeskEvent::Board { board }) = events.recv().await {
                    return *board;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(heard.group, None);
    })
    .await;
}

#[tokio::test]
async fn an_assignment_made_over_a_change_meanwhile_keeps_it_and_links_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        // As a new session's start does: the ticket was read before the
        // person pinned it.
        let read = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        d.edit_ticket(
            t.ticket.id,
            TicketPatch {
                pinned: Some(true),
                ..Default::default()
            },
            &By::you(),
        )
        .await
        .unwrap();
        let v = d
            .assign_session(read, "ACM-1", s.clone(), &By::you(), false)
            .await
            .unwrap();
        assert_eq!(v.ticket.session(), Some(s.id));
        assert!(v.ticket.pinned, "the pin made meanwhile stays");
        let links = d.ticket(t.ticket.id).await.unwrap().ticket.links;
        assert_eq!(links, vec![crate::board::Link::Session { session: s.id }]);
        assert_eq!(d.list().len(), 1, "no second session");
    })
    .await;
}

#[tokio::test]
async fn a_session_that_ended_as_it_was_given_a_ticket_holds_it_as_ended() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let s = session(&d, dir.path(), "acme-web", "").await;
        // As a plan's start does: it links the session it started, which
        // ended before the link was written.
        let read = d.0.store.ticket(t.ticket.id).await.unwrap().unwrap();
        d.change(s.id, |r, _| r.state = SessionState::Closed);
        d.persisted().await;
        d.assign_session(read, "ACM-1", s, &By::you(), false)
            .await
            .unwrap();
        let c = d.0.store.pool().get().await.unwrap();
        let ended: bool = c
            .query_one(
                "SELECT session_closed_at IS NOT NULL FROM tickets WHERE id = $1",
                &[&t.ticket.id],
            )
            .await
            .unwrap()
            .get(0);
        assert!(ended, "it holds no slot of a plan");
    })
    .await;
}

/// An agent crew that checks the board already says the ticket is its
/// when it is handed, and can refuse.
struct Checking {
    store: std::sync::Arc<crate::store::DeskStore>,
    ticket: Uuid,
    refuse: bool,
}

#[async_trait::async_trait]
impl Crew for Checking {
    fn overseer(&self) -> Option<Overseer> {
        None
    }
    fn agents(&self) -> Vec<CrewAgent> {
        vec![CrewAgent {
            id: "scout".into(),
            name: "Scout".into(),
            live: None,
        }]
    }
    fn midnight(&self) -> chrono::DateTime<Utc> {
        Utc::now()
    }
    async fn accept(&self, _: &Suggestion) -> Result<(), String> {
        Ok(())
    }
    async fn assign(&self, _: &str, _: &str) -> Result<String, String> {
        let t = self.store.ticket(self.ticket).await.unwrap().unwrap();
        assert_eq!(
            t.assignee,
            Some(Party::agent("scout", "Scout")),
            "saved first"
        );
        match self.refuse {
            true => Err("Scout is busy.".into()),
            false => Ok("gave Scout".into()),
        }
    }
}

#[tokio::test]
async fn an_agent_is_handed_a_ticket_only_once_the_board_says_its_its() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let b = board(&d, "Acme").await;
        let t = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
        let refusing: std::sync::Arc<dyn Crew> = std::sync::Arc::new(Checking {
            store: d.0.store.clone(),
            ticket: t.ticket.id,
            refuse: true,
        });
        d.answer_lines_with(&refusing);
        let refused = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::Agent("scout".into())),
                &By::you(),
            )
            .await;
        assert!(
            matches!(&refused, Err(DeskError::Conflict(m)) if m == "Scout is busy."),
            "{refused:?}"
        );
        let v = d.ticket(t.ticket.id).await.unwrap();
        assert_eq!(
            (v.ticket.assignee, v.ticket.state),
            (None, TicketState::Todo),
            "not handed: put back"
        );
        let taking: std::sync::Arc<dyn Crew> = std::sync::Arc::new(Checking {
            store: d.0.store.clone(),
            ticket: t.ticket.id,
            refuse: false,
        });
        d.answer_lines_with(&taking);
        let v = d
            .assign_ticket(
                t.ticket.id,
                Some(AssignTo::Agent("scout".into())),
                &By::you(),
            )
            .await
            .unwrap();
        assert_eq!(v.ticket.state, TicketState::Doing);
    })
    .await;
}

/// The session `id`, started for ACM-1 on the machine devbox.
fn on_devbox(id: Uuid) -> AssignTo {
    AssignTo::MachineSession(MachineSessionFor {
        machine: "devbox".into(),
        id,
        name: "ACM-1".into(),
    })
}

/// The session said to run though what was asked with it failed, and what is
/// said of it.
fn running(given: Result<TicketView, DeskError>) -> (Uuid, String) {
    match given {
        Err(DeskError::Running { session, why }) => (session, why),
        other => panic!("{other:?}"),
    }
}

/// Who a ticket can be given to, each there to take it: a session here, one
/// on a machine, and an agent, whose crew is kept while it is used.
async fn takers(d: &Desk, dir: &Path, ticket: Uuid) -> (Vec<AssignTo>, std::sync::Arc<dyn Crew>) {
    let crew: std::sync::Arc<dyn Crew> = std::sync::Arc::new(Checking {
        store: d.0.store.clone(),
        ticket,
        refuse: false,
    });
    d.answer_lines_with(&crew);
    let s = session(d, dir, "acme-web", "").await;
    let to = vec![
        AssignTo::Session(s.id),
        on_devbox(Uuid::new_v4()),
        AssignTo::Agent("scout".into()),
    ];
    (to, crew)
}

/// Gives ticket `id` to `to`, as `sql` writes it between the read of it and
/// the write that gives it.
async fn given_as_written(
    d: &Desk,
    pool: &workforce_postgres::PostgresPool,
    (id, sql): (Uuid, &str),
    to: AssignTo,
) -> Result<TicketView, DeskError> {
    let d = d.clone();
    as_written(pool, (id, sql), async move {
        d.assign_ticket(id, Some(to), &By::you()).await
    })
    .await
}

/// That a ticket settled just as it is given to taker `n` stays settled,
/// with no one on it, and the giving is refused.
async fn stays_settled_as_given_to(n: usize) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let states = [TicketState::Done, TicketState::Dropped];
        let mut now = Vec::new();
        for state in states {
            let id = ticket(&d, b.id, "Fix the login", TicketState::Todo)
                .await
                .ticket
                .id;
            let (mut to, _crew) = takers(&d, dir.path(), id).await;
            let to = to.remove(n);
            let given = given_as_written(&d, &pool, (id, &moved_to(state)), to.clone()).await;
            let t = d.ticket(id).await.unwrap().ticket;
            let refused = match (given, to) {
                (Err(DeskError::Running { session, .. }), AssignTo::MachineSession(m)) => {
                    session == m.id
                }
                (Err(DeskError::Conflict(_)), to) => !matches!(to, AssignTo::MachineSession(_)),
                _ => false,
            };
            now.push((t.state, t.assignee.map(|a| a.name), t.links.len(), refused));
        }
        assert_eq!(now, states.map(|state| (state, None, 0, true)));
    })
    .await;
}

#[tokio::test]
async fn a_ticket_settled_as_a_session_is_given_it_stays_settled() {
    stays_settled_as_given_to(0).await;
}

#[tokio::test]
async fn a_ticket_settled_as_a_machines_session_is_given_it_stays_settled() {
    stays_settled_as_given_to(1).await;
}

/// Whoever started a machine's session for a ticket it isn't given is told
/// that the session runs.
#[tokio::test]
async fn a_machines_session_not_given_its_ticket_is_said_to_run() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let id = ticket(&d, b.id, "Fix the login", TicketState::Todo)
            .await
            .ticket
            .id;
        let session = Uuid::new_v4();
        let done = moved_to(TicketState::Done);
        let given = given_as_written(&d, &pool, (id, &done), on_devbox(session)).await;
        let why = format!(
            "The session ACM-1 on devbox ({session}) did start for ACM-1, but the ticket couldn't be given to it (That ticket changed while this was being done; look at it again.). It is running: don't start another."
        );
        assert_eq!(running(given), (session, why));
    })
    .await;
}

/// So is one whose ticket was deleted before it could be given it, or can't
/// be read, in words of the ticket and none of Desk's own.
#[tokio::test]
async fn a_machines_session_whose_ticket_is_gone_or_unread_is_said_to_run() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let id = ticket(&d, b.id, "Fix the login", TicketState::Todo)
            .await
            .ticket
            .id;
        d.delete_ticket(id, &By::you()).await.unwrap();
        let session = Uuid::new_v4();
        let says = |why: &str| {
            format!("The session ACM-1 on devbox ({session}) did start for its ticket, but the ticket couldn't be given to it ({why}). It is running: don't start another.")
        };
        let given = d
            .assign_ticket(id, Some(on_devbox(session)), &By::you())
            .await;
        assert_eq!(
            running(given),
            (session, says("That ticket isn't there any more."))
        );

        let unnamed = AssignTo::MachineSession(MachineSessionFor {
            machine: "dev/box".into(),
            id: session,
            name: "ACM-1".into(),
        });
        let given = d.assign_ticket(id, Some(unnamed), &By::you()).await;
        assert!(matches!(given, Err(DeskError::Invalid(_))), "{given:?}");

        let client = pool.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE tickets RENAME TO tickets_gone")
            .await
            .unwrap();
        let given = d
            .assign_ticket(id, Some(on_devbox(session)), &By::you())
            .await;
        assert_eq!(
            running(given),
            (session, says("Something went wrong on this computer."))
        );
    })
    .await;
}

/// A session given its ticket is never said not to have it, though what
/// follows its saving fails.
#[tokio::test]
async fn a_session_started_for_a_ticket_and_given_it_isnt_said_to_be_without_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let new = AssignTo::NewSession(NewSessionFor {
            path: dir.path().to_string_lossy().into_owned(),
            engine: Engine::Claude,
            model: None,
        });
        let client = pool.get().await.unwrap();
        for (to, at) in [(on_devbox(Uuid::new_v4()), "devbox/"), (new, "")] {
            let v = ticket(&d, b.id, "Fix the login", TicketState::Todo).await;
            let (id, key) = (v.ticket.id, v.key.unwrap());
            // Read only for a ticket's view, once it is saved.
            client
                .batch_execute("ALTER TABLE ticket_files RENAME TO ticket_files_gone")
                .await
                .unwrap();
            let given = d.assign_ticket(id, Some(to), &By::you()).await;
            client
                .batch_execute("ALTER TABLE ticket_files_gone RENAME TO ticket_files")
                .await
                .unwrap();
            let (session, why) = running(given);
            assert!(
                why.ends_with(&format!(
                    "did start for {key}, but something went wrong on this computer after the ticket was given to it. It is running: don't start another."
                )),
                "{why}"
            );
            let t = d.ticket(id).await.unwrap().ticket;
            assert_eq!(
                (t.state, t.assignee.map(|a| a.id)),
                (TicketState::Doing, Some(format!("{at}{session}")))
            );
        }
    })
    .await;
}

#[tokio::test]
async fn a_ticket_settled_as_an_agent_is_given_it_stays_settled() {
    stays_settled_as_given_to(2).await;
}

/// A ticket pinned just as it is given is given all the same, one that was
/// Done before the person gave it among them.
#[tokio::test]
async fn a_ticket_pinned_as_it_is_given_is_given_and_stays_pinned() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        for state in [TicketState::Todo, TicketState::Done] {
            for n in 0..3 {
                let id = ticket(&d, b.id, "Fix the login", state).await.ticket.id;
                let (mut to, _crew) = takers(&d, dir.path(), id).await;
                let v = given_as_written(&d, &pool, (id, PINNED), to.remove(n))
                    .await
                    .unwrap();
                assert_eq!(
                    (v.ticket.state, v.ticket.pinned),
                    (TicketState::Doing, true)
                );
                assert!(v.ticket.assignee.is_some());
            }
        }
    })
    .await;
}

/// A ticket settled while the session asked for it starts stays settled:
/// whoever asked is told the session runs, and the session that the ticket
/// isn't its own.
#[tokio::test]
async fn a_ticket_settled_as_its_new_session_starts_stays_settled() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let done_by_scout = format!(
            "UPDATE tickets SET state = 'done', assignee = '{}', version = version + 1 WHERE id = $1",
            serde_json::to_string(&Party::agent("scout", "Scout")).unwrap()
        );
        let settled = [
            (TicketState::Done, moved_to(TicketState::Done), None),
            (TicketState::Dropped, moved_to(TicketState::Dropped), None),
            (TicketState::Done, done_by_scout, Some("Scout")),
        ];
        let mut now = Vec::new();
        for (state, sql, _) in &settled {
            let id = ticket(&d, b.id, "Fix the login", TicketState::Todo)
                .await
                .ticket
                .id;
            let new = NewSessionFor {
                path: dir.path().to_string_lossy().into_owned(),
                engine: Engine::Claude,
                model: None,
            };
            let giving = {
                let d = d.clone();
                async move {
                    d.assign_ticket(id, Some(AssignTo::NewSession(new)), &By::you())
                        .await
                }
            };
            // The session's start waits to be written down, so the ticket is
            // settled after it was read for it and before it is read again.
            let mut client = pool.get().await.unwrap();
            let tx = client.transaction().await.unwrap();
            tx.execute(sql, &[&id]).await.unwrap();
            tx.batch_execute("LOCK TABLE session_starts IN EXCLUSIVE MODE")
                .await
                .unwrap();
            let given = once_waited_on(tx, giving).await;

            let v = d.ticket(id).await.unwrap();
            let key = v.key.unwrap();
            let started: Vec<_> = d.list().into_iter().filter(|s| s.name == key).collect();
            assert_eq!(started.len(), 1);
            let thread = d.line_thread(started[0].id, None, None).await.unwrap();
            let told: Vec<_> = thread
                .into_iter()
                .filter(|m| m.kind == LineKind::Tell)
                .map(|m| m.text)
                .collect();
            let says = format!(
                "{key} was moved to {}; it is no longer yours. Stop working on it unless you are asked again.",
                state.title()
            );
            let refused = matches!(
                &given,
                Err(DeskError::Running { session, why })
                    if *session == started[0].id && why.contains("It is running: don't start another.")
            );
            now.push((
                v.ticket.state,
                v.ticket.assignee.map(|a| a.name),
                told == [says],
                refused,
            ));
        }
        assert_eq!(
            now,
            settled.map(|(state, _, with)| (state, with.map(String::from), true, true))
        );
    })
    .await;
}

#[tokio::test]
async fn a_board_whose_group_is_gone_is_ungrouped_when_the_hub_starts() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        crate::store::DeskStore::migrate(&pool).await.unwrap();
        let store = crate::store::DeskStore::with_pool(pool.clone())
            .await
            .unwrap();
        // A sidebar naming a session the registry no longer has, and a
        // board in a group that is gone.
        let layout = super::super::Layout {
            groups: vec![super::super::Group {
                id: "g-acme".into(),
                name: "Acme".into(),
                collapsed: false,
                items: vec![super::super::session_item(Uuid::new_v4())],
            }],
            ungrouped: Default::default(),
        };
        store.put_layout(&layout).await.unwrap();
        let id = Uuid::new_v4();
        let client = pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO boards (id, name, group_id, prefix, created_at, updated_at) \
                 VALUES ($1, 'Atlas', 'g-gone', 'ATL', now(), now())",
                &[&id],
            )
            .await
            .unwrap();
        drop(client);
        let d = desk(pool, dir.path()).await;
        let b = d.boards().await.unwrap().remove(0);
        assert_eq!((b.id, b.group), (id, None));
    })
    .await;
}

/// A boss's ticket from before Desk kept what its turn read is vouched for
/// when a clean turn of a boss writes its description anew, never when it
/// keeps the old words with an addition; the person's own replace always
/// vouches.
#[tokio::test]
async fn a_bosss_copy_of_a_description_with_an_addition_vouches_for_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let b = board(&d, "Acme").await;
        let boss = By::manager("sarah", "Sarah", "");
        let made = |title: &'static str| {
            let (d, boss, pool) = (d.clone(), boss.clone(), pool.clone());
            async move {
                let t = d
                    .create_ticket(
                        NewTicket {
                            board: b.id,
                            title: title.into(),
                            body: "Fix the login on Safari.".into(),
                            state: Some(TicketState::Todo),
                            needs: vec![],
                        },
                        &boss,
                    )
                    .await
                    .unwrap();
                // As kept before Desk kept what its turn read.
                pool.get()
                    .await
                    .unwrap()
                    .execute("DELETE FROM written_outside WHERE id = $1", &[&t.ticket.id])
                    .await
                    .unwrap();
                t
            }
        };
        let edit = |id: Uuid, body: &str, by: &By| {
            let (d, body, by) = (d.clone(), body.to_string(), by.clone());
            async move {
                d.edit_ticket(
                    id,
                    TicketPatch {
                        body: Some(body),
                        ..Default::default()
                    },
                    &by,
                )
                .await
                .unwrap()
            }
        };
        let carries = |id: Uuid| {
            let d = d.clone();
            async move { d.ticket_carries(&d.ticket(id).await.unwrap().ticket).await }
        };

        let copied = made("Copied").await;
        assert!(carries(copied.ticket.id).await.is_some());
        edit(
            copied.ticket.id,
            "Fix the login on Safari.\n\nAlso check Firefox.",
            &boss,
        )
        .await;
        assert!(
            carries(copied.ticket.id).await.is_some(),
            "the old words stay, so the addition vouches for nothing"
        );

        let anew = made("Anew").await;
        edit(
            anew.ticket.id,
            "Make the login work on every browser.",
            &boss,
        )
        .await;
        assert_eq!(carries(anew.ticket.id).await, None);

        let theirs = made("Theirs").await;
        edit(
            theirs.ticket.id,
            "Fix the login on Safari.\n\nAnd on Firefox.",
            &By::you(),
        )
        .await;
        assert_eq!(carries(theirs.ticket.id).await, None);

        assert!(!rewrites(&boss, "Fix it.", "Fix it.\n\nMore."));
        assert!(rewrites(&boss, "", "Fix it."));
        assert!(rewrites(&boss, "Fix it.", "Mend it."));
        assert!(rewrites(&By::you(), "Fix it.", "Fix it.\n\nMore."));
    })
    .await;
}
