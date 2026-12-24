//! Whose words a session's conversation says each prompt is, as Desk gave
//! them.

use std::path::Path;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::sight::redactor_for_tests;
use super::tests::options;
use super::{AssignTo, Desk, Floor, NewBoard, NewSessionFor, NewTicket, Sender};
use crate::board::TicketState;
use crate::crew::{By, Party};
use crate::given::Giver;
use crate::line::{Send, Target, When};
use crate::model::{Engine, NewSession};
use crate::sight::transcript::Role;
use crate::store::{build_pool, DeskStore};

/// Desk in `dir` for the person whose home is `home`.
async fn desk_at_home(pool: PostgresPool, home: &Path, dir: &Path) -> Desk {
    DeskStore::migrate(&pool).await.unwrap();
    let mut opts = options(dir);
    opts.env
        .insert("HOME".into(), home.to_string_lossy().into_owned());
    let floor = Floor {
        redactor: Some(redactor_for_tests()),
        ..Floor::default()
    };
    Desk::start(
        DeskStore::from_pool(pool),
        opts,
        floor,
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

pub(super) fn asking(dir: &Path, name: &str, prompt: &str) -> NewSession {
    NewSession {
        fresh_worktree: false,
        worktree_beside: false,
        engine: Engine::Claude,
        view: None,
        name: name.into(),
        cwd: dir.to_string_lossy().into_owned(),
        goal: String::new(),
        worktree: None,
        prompt: Some(prompt.into()),
        approvals: None,
        approve_for_me: false,
        fast: false,
        model: None,
        account: None,
        env: Default::default(),
        group: None,
        review_of: None,
    }
}

/// Claude Code writes `prompt` in the transcript of session `id`.
fn went_in(home: &Path, id: Uuid, prompt: &str) {
    use std::io::Write;
    let project = home.join(".claude/projects/-given");
    std::fs::create_dir_all(&project).unwrap();
    let mut transcript = std::fs::File::options()
        .create(true)
        .append(true)
        .open(project.join(format!("{id}.jsonl")))
        .unwrap();
    let line = json!({"type": "user", "uuid": Uuid::new_v4(),
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {"role": "user", "content": prompt}});
    writeln!(transcript, "{line}").unwrap();
}

async fn told(d: &Desk, id: Uuid) -> Vec<(Role, String)> {
    let page = d.session_messages(id, None, 50).await.unwrap();
    page.messages
        .into_iter()
        .map(|m| (m.role, m.text))
        .collect()
}

#[tokio::test]
async fn a_prompt_a_session_starts_on_is_told_as_whoever_gave_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = desk_at_home(pool.clone(), home, home).await;
        let sarah = Party::manager("sarah", "Sarah");
        let by_sarah = || By::manager("sarah", "Sarah", "The build is red.");

        let mine = d
            .create_chosen(asking(home, "mine", "Fix the login"), false)
            .await
            .unwrap();
        went_in(home, mine.id, "Fix the login");

        let hers = d
            .create_for(
                asking(home, "hers", "Upgrade the picker"),
                &sarah,
                by_sarah(),
            )
            .await
            .unwrap();
        went_in(home, hers.id, "Upgrade the picker");
        d.restart(hers.id, Some("Rebase first.".into()), by_sarah())
            .await
            .unwrap();
        went_in(home, hers.id, "Rebase first.");
        went_in(home, hers.id, "And test it");

        let board = d
            .create_board(NewBoard {
                name: "Acme".into(),
                group: None,
                prefix: None,
            })
            .await
            .unwrap();
        let ticket = d
            .create_ticket(
                NewTicket {
                    board: board.id,
                    title: "Fix the footer".into(),
                    body: String::new(),
                    state: Some(TicketState::Todo),
                    needs: vec![],
                },
                &By::you(),
            )
            .await
            .unwrap();
        let assigned = d
            .assign_ticket(
                ticket.ticket.id,
                Some(AssignTo::NewSession(NewSessionFor {
                    path: home.to_string_lossy().into_owned(),
                    engine: Engine::Claude,
                    model: None,
                })),
                &By::you(),
            )
            .await
            .unwrap();
        let boards = assigned.ticket.session().unwrap();
        let handed = d.view(boards).unwrap().last_prompt.unwrap();
        went_in(home, boards, &handed);

        let board_says = "ACM-9 was deleted from the board; it is no longer yours.";
        d.tell_session(hers.id, board_says.into(), &by_sarah())
            .await;
        let copy = DeskStore::from_pool(pool.clone());
        let marks = copy.givers(hers.id).await.unwrap().marks;
        assert!(
            marks.values().any(|giver| *giver == Giver::Desk),
            "{marks:?}"
        );

        d.persisted().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let another = desk_at_home(pool, home, elsewhere.path()).await;
        for d in [&d, &another] {
            assert_eq!(
                told(d, mine.id).await,
                [(Role::Person, "Fix the login".to_string())]
            );
            assert_eq!(
                told(d, hers.id).await,
                [
                    (Role::Agent, "Upgrade the picker".to_string()),
                    (Role::Agent, "Rebase first.".to_string()),
                    (Role::Person, "And test it".to_string()),
                ]
            );
            assert_eq!(told(d, boards).await, [(Role::Desk, handed.clone())]);
        }
    })
    .await;
}

#[tokio::test]
async fn a_message_says_whose_words_it_holds_as_soon_as_it_is_sent() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = desk_at_home(pool.clone(), home, home).await;
        let copy = DeskStore::from_pool(pool);
        let s = d
            .create_chosen(asking(home, "mine", "Fix the login"), false)
            .await
            .unwrap();
        for words in [None, Some(Giver::Agent), Some(Giver::Desk)] {
            let sent = d
                .line_send(
                    Sender::Person.in_words_of(words),
                    Send::Tell {
                        to: Target::Session(s.id),
                        text: "Rebase first.".into(),
                        when: When::Queue,
                    },
                )
                .await
                .unwrap();
            let kept = copy.line_message(sent.id).await.unwrap().unwrap();
            assert_eq!(kept.words, words);
            let marks = copy.givers(s.id).await.unwrap().marks;
            assert_eq!(
                marks[&crate::line::mark(sent.id)],
                words.unwrap_or(Giver::Person)
            );
        }
    })
    .await;
}

#[tokio::test]
async fn who_started_a_session_tells_its_first_prompt_only_from_before_desk_kept_who_gave_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = desk_at_home(pool, home, home).await;
        let hers = d
            .create_for(
                asking(home, "hers", "Upgrade the picker"),
                &Party::manager("sarah", "Sarah"),
                By::manager("sarah", "Sarah", "The build is red."),
            )
            .await
            .unwrap();
        d.persisted().await;
        let starter = async || d.store().givers(hers.id).await.unwrap().starter;
        assert_eq!(starter().await, None);
        let client = d.store().pool().get().await.unwrap();
        client
            .execute(
                "UPDATE sessions SET prompts_kept = FALSE WHERE id = $1",
                &[&hers.id],
            )
            .await
            .unwrap();
        assert_eq!(starter().await, Some(Giver::Agent));
    })
    .await;
}

#[tokio::test]
async fn a_prompt_that_never_went_in_and_a_forgotten_sessions_arent_kept() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = desk_at_home(pool.clone(), home, home).await;
        let store = DeskStore::from_pool(pool);
        let s = d
            .create_chosen(asking(home, "mine", "Fix the login"), false)
            .await
            .unwrap();
        let kept = store.givers(s.id).await.unwrap().given;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].giver, Giver::Person);
        store.drop_given(kept[0].id).await.unwrap();
        assert!(store.givers(s.id).await.unwrap().given.is_empty());
        store.put_given(s.id, &kept[0]).await.unwrap();
        store.delete(s.id).await.unwrap();
        assert!(store.givers(s.id).await.unwrap().given.is_empty());
    })
    .await;
}
