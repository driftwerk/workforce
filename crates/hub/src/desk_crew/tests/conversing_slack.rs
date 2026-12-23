//! A boss that runs as one conversation has it in its person's Slack DM
//! too, once they ask for Slack (DW-868 §9.4): one thread, opened once,
//! where what the boss tells them and its cards are posted, their words are
//! the conversation's notices, kept once, and its cards are answered with
//! only what goes to the boss.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use uuid::Uuid;
use workforce_common::channels::desk::DeskMark;
use workforce_common::session::SessionAttachment;
use workforce_desk::open_item::{NewItem, OpenKind, OpenState};
use workforce_postgres::PostgresPool;
use workforce_skills::adapters::image_view::ConversationFiles;

use super::conversing::{conversing, with_stores};
use super::*;
use crate::boss::slack::{self, Answered, Change, Heard, Post, Pressed};
use crate::boss::store::Conversation;
use crate::boss::{BossKey, BossStore};
use crate::serve::testing::SentToSlack;

const WORKSPACE: &str = "T1";
/// The person's Slack account: theirs is their name where no identity
/// store links one.
const SLACK_USER: &str = PERSON;
const DM: &str = "D-person-1";

/// Files attached in Slack, fetched as they are after `takes`, those
/// `missed` not at all, counting how often they are.
#[derive(Default)]
struct Files {
    files: Vec<SessionAttachment>,
    missed: Vec<String>,
    takes: Duration,
    fetched: Arc<std::sync::atomic::AtomicUsize>,
}

impl slack::Attached for Files {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.missed.is_empty()
    }

    fn fetch(&self) -> BoxFuture<'static, slack::Fetched> {
        let fetched = slack::Fetched {
            files: self.files.clone(),
            missed: self.missed.clone(),
        };
        let (takes, count) = (self.takes, Arc::clone(&self.fetched));
        Box::pin(async move {
            tokio::time::sleep(takes).await;
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fetched
        })
    }
}

static NO_FILES: LazyLock<Files> = LazyLock::new(Files::default);

/// A boss whose person has it in Slack when `also_to` names `slack`,
/// running its conversation on its Desk DM, with a Slack that keeps what
/// it is sent.
struct Slacked {
    overseer: Arc<AgentService>,
    crew: Arc<CrewHub>,
    d: Desk,
    store: Arc<dyn BossStore>,
    c: Conversation,
    slack: Arc<SentToSlack>,
    raw: PostgresPool,
}

/// Its oversight as `runtime`, its reports posted right away, so what the
/// boss tells the person is always posted.
fn oversight(runtime: &str, also_to: &str) -> String {
    format!(
        "{}updates = {{ also_to = [{also_to}], progress = \"right_away\" }}\n",
        conversing("act", "nudge = true").replace("\"conversation\"", runtime)
    )
}

impl Slacked {
    async fn new(dir: &Path, pool: PostgresPool, store: Arc<dyn BossStore>, toml: &str) -> Self {
        let (overseer, crew, d, _llm) =
            overseeing_conversing(dir, pool.clone(), toml, Arc::clone(&store)).await;
        let slack = SentToSlack::in_workspace(&overseer, WORKSPACE).await;
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let c = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(c.id).await.unwrap();
        Self {
            overseer,
            crew,
            d,
            store,
            c,
            slack,
            raw: pool,
        }
    }

    /// `tool` called with `input` in the conversation's running turn.
    async fn call(&self, tool: &str, input: Value) -> Result<Value, String> {
        let t = self.overseer.tools.get(tool).unwrap();
        let r = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(self.c.id.to_string(), t.execute(input))
            .await
            .unwrap();
        match r.success {
            true => Ok(r.output),
            false => Err(r.error.unwrap_or_default()),
        }
    }

    async fn tell(&self, text: &str) -> String {
        self.call("crew.tell_person", json!({ "text": text }))
            .await
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The thread's ts, opened.
    async fn thread(&self) -> String {
        self.store
            .slack_thread(self.c.id)
            .await
            .unwrap()
            .and_then(|t| t.ts)
            .expect("the thread is open")
    }

    async fn heard(
        &self,
        thread: &str,
        ts: &str,
        user: &str,
        change: Change<'_>,
    ) -> Option<Result<(), String>> {
        slack::heard(
            &self.overseer,
            Heard {
                workspace: WORKSPACE,
                channel: DM,
                thread,
                ts,
                user,
                change,
            },
        )
        .await
    }

    async fn press(&self, thread: Option<&str>, user: &str, value: &str) -> Answered {
        slack::pressed(
            &self.overseer,
            Pressed {
                workspace: WORKSPACE,
                channel: DM,
                thread,
                user,
                value: Some(value),
            },
        )
        .await
    }

    /// The texts of the conversation's `kind` notices from `source`, in
    /// every state (the boss may have taken them already), oldest first.
    async fn notices(&self, kind: &str, source: &str) -> Vec<String> {
        self.raw
            .get()
            .await
            .unwrap()
            .query(
                "SELECT text FROM boss.inbox \
                 WHERE conversation = $1 AND kind = $2 AND source = $3 ORDER BY seq",
                &[&self.c.id, &kind, &source],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// The person's notices from Slack.
    async fn persons(&self) -> Vec<String> {
        self.notices("person", "slack").await
    }

    /// The files on the DM's row Desk knows as `id`, once it is kept.
    fn row_files(&self, id: &str) -> Option<Vec<SessionAttachment>> {
        self.overseer
            .sessions
            .get(&self.c.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.external_id.as_deref() == Some(id))
            .map(|m| m.attachments.unwrap_or_default())
    }

    /// The DM's rows Desk knows as `id`.
    fn rows(&self, id: &str) -> Vec<Option<DeskMark>> {
        self.overseer
            .sessions
            .get(&self.c.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .into_iter()
            .filter(|m| m.external_id.as_deref() == Some(id))
            .map(|m| m.desk)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_tells_the_person_in_one_slack_thread_it_opens_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;

        let told = s.tell("Ticket 3 is merged <!channel>.").await;
        assert_eq!(
            told,
            "Told the person. It is in your Slack thread with them too."
        );
        let ts = s.thread().await;
        let sent = s.slack.sent();
        assert_eq!(sent.len(), 2, "{sent:?}");
        let (dm, root, first) = &sent[0];
        assert_eq!((dm.as_str(), root), (DM, &None));
        assert!(first.starts_with("*Desk · Desk*"), "{first}");
        let (_, thread, text) = &sent[1];
        assert_eq!(thread.as_deref(), Some(ts.as_str()));
        assert!(text.starts_with("Ticket 3 is merged &lt;!"), "{text}");
        assert!(!text.contains("<!channel"), "{text}");

        s.tell("Ticket 4 started.").await;
        let sent = s.slack.sent();
        assert_eq!(sent.len(), 3, "no second thread: {sent:?}");
        assert_eq!(sent[2].1.as_deref(), Some(ts.as_str()));

        s.slack.refuse(true);
        assert_eq!(
            s.tell("Ticket 5 is blocked.").await,
            "Told the person. It isn't in your Slack thread with them: the agent can't open a Slack DM with the person."
        );
        let dm = s
            .overseer
            .sessions
            .get(&s.c.id.to_string())
            .unwrap()
            .unwrap();
        assert!(
            dm.messages
                .iter()
                .any(|m| m.content.contains("Ticket 5 is blocked.")),
            "told in Desk all the same"
        );

        s.slack.refuse(false);
        s.tell("Ticket 5 is unblocked.").await;
        let sent = s.slack.sent();
        assert_eq!(sent.len(), 4, "the same thread, not a new one: {sent:?}");
        assert_eq!(sent[3].1.as_deref(), Some(ts.as_str()));
        assert_eq!(s.thread().await, ts);
    })
    .await;
}

/// Files the person sends in the boss's Slack thread reach it with their
/// words, kept by reference on their row and opened by `view_attachment`,
/// fetched apart from Slack's events yet given in the order the person
/// wrote, with what couldn't be fetched said, and fetched once however
/// often Slack sends them.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_slack_files_reach_the_boss_in_order_with_their_words() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;
        let attached = Files {
            files: vec![
                SessionAttachment::from_bytes("shot.png", "image/png", b"\x89PNG"),
                SessionAttachment::from_bytes("figures.csv", "text/csv", b"a,b\n1,2"),
            ],
            missed: vec!["The user attached `clip.mov`, but it was not downloaded.".into()],
            takes: Duration::from_millis(300),
            ..Files::default()
        };
        let with_files = Change::Wrote {
            text: "see attached",
            files: &attached,
        };
        let then = Change::Wrote {
            text: "what's wrong in it?",
            files: &*NO_FILES,
        };

        assert_eq!(
            s.heard(&thread, "9.3", SLACK_USER, with_files).await,
            Some(Ok(()))
        );
        assert_eq!(
            s.heard(&thread, "9.4", SLACK_USER, then).await,
            Some(Ok(()))
        );
        let said = eventually("both given", async || {
            Some(s.persons().await).filter(|said| said.len() == 2)
        })
        .await;
        assert!(said[0].contains("see attached"), "{said:?}");
        let (shot, figures) = (
            said[0].find(r#""shot.png" (image/png, id ""#),
            said[0].find(r#""figures.csv" (text/csv, id ""#),
        );
        assert!(
            shot.zip(figures)
                .is_some_and(|(shot, figures)| shot < figures),
            "named in order, with the ids view_attachment opens them by: {said:?}"
        );
        assert!(
            said[0].contains("`clip.mov`, but it was not downloaded"),
            "what wasn't fetched is said with the message: {said:?}"
        );
        assert!(
            said[1].contains("what's wrong in it?"),
            "in the order written: {said:?}"
        );

        let id = format!("{WORKSPACE}:{DM}:9.3");
        let kept = s.row_files(&id).expect("shown in the DM");
        assert_eq!(
            kept.iter()
                .map(|f| (
                    f.filename.as_str(),
                    f.artifact_id.is_some(),
                    f.data.is_empty()
                ))
                .collect::<Vec<_>>(),
            [("shot.png", true, true), ("figures.csv", true, true)],
            "kept by reference"
        );
        let mark = s.rows(&id).remove(0).unwrap();
        assert_eq!(
            mark.files
                .iter()
                .map(|f| f.filename.as_str())
                .collect::<Vec<_>>(),
            ["shot.png", "figures.csv"],
            "shown on it in Desk"
        );
        let files =
            crate::desk_attachments::SessionFiles::new("desk", Arc::clone(&s.overseer.sessions))
                .files(&s.c.id.to_string())
                .await
                .unwrap();
        assert_eq!(
            files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["shot.png", "figures.csv"],
            "the boss opens them"
        );

        assert_eq!(
            s.heard(&thread, "9.3", SLACK_USER, with_files).await,
            Some(Ok(()))
        );
        let after = Change::Wrote {
            text: "any news?",
            files: &*NO_FILES,
        };
        assert_eq!(
            s.heard(&thread, "9.5", SLACK_USER, after).await,
            Some(Ok(()))
        );
        let said = eventually("given after it", async || {
            Some(s.persons().await).filter(|said| said.iter().any(|n| n.contains("any news?")))
        })
        .await;
        assert_eq!(said.len(), 3, "sent again, given once: {said:?}");
        assert_eq!(
            attached.fetched.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "fetched once"
        );
        assert_eq!(s.rows(&id).len(), 1, "shown once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_persons_slack_words_edits_and_deletes_are_each_one_notice() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;
        let wrote = Change::Wrote {
            text: "Matt owns that fix, don't build your own.",
            files: &*NO_FILES,
        };

        for _ in 0..2 {
            assert_eq!(
                s.heard(&thread, "9.1", SLACK_USER, wrote).await,
                Some(Ok(()))
            );
        }
        let said = s.persons().await;
        assert_eq!(said.len(), 1, "kept once: {said:?}");
        assert!(said[0].contains("Matt owns that fix"), "{said:?}");
        assert!(said[0].contains("in Slack"), "{said:?}");
        let id = format!("{WORKSPACE}:{DM}:9.1");
        assert_eq!(s.rows(&id).len(), 1, "shown in the DM once");

        assert_eq!(
            s.heard(&thread, "9.2", "U0EVE", wrote).await,
            None,
            "anyone else's is the DM's"
        );
        assert_eq!(
            s.heard("8.8", "9.2", SLACK_USER, wrote).await,
            None,
            "another thread is the DM's"
        );
        let edited = Change::Edited {
            text: "Sam owns that fix, don't build your own.",
            at: "9.5",
        };
        for _ in 0..2 {
            assert_eq!(
                s.heard(&thread, "9.1", SLACK_USER, edited).await,
                Some(Ok(()))
            );
        }
        let said = s.persons().await;
        assert_eq!(
            said.len(),
            2,
            "an edit is their newer words, once: {said:?}"
        );
        assert!(said[1].contains("Sam owns that fix"), "{said:?}");
        for (text, at) in [
            ("Matt owns that fix, don't build your own.", "9.6"),
            ("Sam owns that fix, don't build your own.", "9.7"),
        ] {
            let edited = Change::Edited { text, at };
            assert_eq!(
                s.heard(&thread, "9.1", SLACK_USER, edited).await,
                Some(Ok(()))
            );
        }
        let said = s.persons().await;
        assert_eq!(
            said.len(),
            4,
            "each edit is new, even back to words said before: {said:?}"
        );
        assert!(said[3].contains("Sam owns that fix"), "{said:?}");
        let marks: Vec<bool> = s
            .overseer
            .sessions
            .get(&s.c.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .iter()
            .filter(|m| {
                m.external_id
                    .as_deref()
                    .is_some_and(|x| x.starts_with(&format!("{id}:edited:")))
            })
            .map(|m| m.desk.as_ref().is_some_and(|d| d.edited && d.noticed))
            .collect();
        assert_eq!(marks, [true; 3], "each shown once, as an edit");

        for _ in 0..2 {
            assert_eq!(
                s.heard(&thread, "9.1", SLACK_USER, Change::Deleted).await,
                Some(Ok(()))
            );
        }
        let said = s.persons().await;
        assert_eq!(said.len(), 5, "a delete is said once: {said:?}");
        assert!(said[4].contains("deleted a message"), "{said:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_is_answered_from_slack_only_with_what_goes_to_the_boss() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;

        let asked = s
            .call(
                "crew.ask_person",
                json!({ "text": "Merge PR 10 with CI red?", "options": ["Yes", "No"] }),
            )
            .await
            .unwrap();
        assert!(
            asked["said"]
                .as_str()
                .unwrap()
                .ends_with("It is in your Slack thread with them too."),
            "{asked}"
        );
        assert_eq!(asked["card_shown"], true, "{asked}");
        let thread = s.thread().await;
        let blocks = s.slack.blocks().last().cloned().flatten().unwrap();
        let buttons = blocks.iter().find(|b| b["type"] == "actions").unwrap()["elements"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(buttons.len(), 2, "{blocks:?}");
        let no = buttons[1]["value"].as_str().unwrap().to_string();
        assert!(buttons[1]["action_id"]
            .as_str()
            .unwrap()
            .starts_with(slack::CARD_ACTION));
        let item: Uuid = no.split(':').next().unwrap().parse().unwrap();
        assert_eq!(no, format!("{item}:{}", slack::answer_key("No")));

        assert!(
            matches!(
                s.press(
                    Some(&thread),
                    SLACK_USER,
                    &format!("{item}:{}", slack::answer_key("Maybe"))
                )
                .await,
                Answered::Refused(_)
            ),
            "an answer the card doesn't offer now is never given"
        );

        assert!(matches!(
            s.press(Some(&thread), "U0EVE", &no).await,
            Answered::Refused(_)
        ));
        assert!(matches!(
            s.press(None, SLACK_USER, &no).await,
            Answered::Refused(_)
        ));
        let answered = s.press(Some(&thread), SLACK_USER, &no).await;
        let Answered::Given(card) = answered else {
            panic!("{answered:?}");
        };
        assert!(card.ends_with("You answered: No"), "{card}");
        let closed = s.d.store().open_item(item).await.unwrap().unwrap();
        assert_eq!(closed.state, OpenState::Closed);
        let told = s.notices("person_elsewhere", "desk").await;
        assert!(
            told.iter().any(|t| t.contains("No")),
            "the boss is told as from Desk's buttons: {told:?}"
        );
        assert!(matches!(
            s.press(Some(&thread), SLACK_USER, &no).await,
            Answered::Refused(_)
        ));

        let key = format!("boss-limit:{}:plan", s.c.id);
        assert_eq!(crate::boss::limit::card_of(&key), Some(s.c.id));
        let mut new = NewItem::ask("desk", OpenKind::Ask, None, "Go on past your plan limit?");
        new.dedupe_key = key;
        new.options = vec![crate::boss::limit::GO_ON.to_string()];
        let go_on = s.d.store().item_open(&new).await.unwrap().item().clone();
        assert_eq!(
            slack::post(&s.crew, &s.c, Post::Card(&go_on)).await,
            Some(Ok(()))
        );
        let blocks = s.slack.blocks().last().cloned().flatten().unwrap();
        assert!(!blocks.iter().any(|b| b["type"] == "actions"), "{blocks:?}");
        assert!(blocks
            .iter()
            .any(|b| b.to_string().contains("Answer it in Desk.")));
        assert!(matches!(
            s.press(
                Some(&thread),
                SLACK_USER,
                &format!(
                    "{}:{}",
                    go_on.id,
                    slack::answer_key(crate::boss::limit::GO_ON)
                )
            )
            .await,
            Answered::Refused(_)
        ));
        assert_eq!(
            s.d.store()
                .open_item(go_on.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            OpenState::Open,
            "what the hub applies is answered in Desk alone"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_slack_holds_up_neither_desk_nor_the_boss_for_long() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        let in_desk = |text: &'static str| {
            let dm = s
                .overseer
                .sessions
                .get(&s.c.id.to_string())
                .unwrap()
                .unwrap();
            dm.messages.iter().any(|m| m.content.contains(text))
        };

        s.slack.hang(true);
        let started = std::time::Instant::now();
        assert_eq!(
            s.tell("Ticket 3 is merged.").await,
            "Told the person. It isn't in your Slack thread with them: Slack didn't take the thread's first message."
        );
        assert!(in_desk("Ticket 3 is merged."), "told in Desk all the same");
        let opening = s.store.slack_thread(s.c.id).await.unwrap().unwrap();
        assert_eq!(
            opening.ts, None,
            "a first message Slack may yet have taken is left to lapse, not sent again at once"
        );
        assert_eq!(
            s.tell("Ticket 4 started.").await,
            "Told the person. It isn't in your Slack thread with them: its thread is still being opened."
        );
        assert!(in_desk("Ticket 4 started."));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_slack_post_in_an_open_thread_is_given_up_on() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;

        s.slack.hang(true);
        let started = std::time::Instant::now();
        assert_eq!(
            s.tell("Ticket 4 started.").await,
            "Told the person. It isn't in your Slack thread with them: Slack didn't take it."
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(s.thread().await, thread, "still the conversation's");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_is_let_go_once_when_its_person_no_longer_has_the_boss_in_slack() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;

        write_config(&s.overseer, &oversight("\"conversation\"", "\"desk\""));
        let wrote = Change::Wrote {
            text: "How is it going?",
            files: &*NO_FILES,
        };
        for _ in 0..2 {
            assert_eq!(s.heard(&thread, "9.1", SLACK_USER, wrote).await, None);
        }
        let told: Vec<_> = s
            .slack
            .sent()
            .into_iter()
            .filter(|(_, t, text)| {
                t.as_deref() == Some(thread.as_str())
                    && text.contains("no longer our Desk conversation")
            })
            .collect();
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert_eq!(s.store.slack_thread(s.c.id).await.unwrap(), None);
        assert!(s.persons().await.is_empty());

        let before = s.slack.sent().len();
        assert_eq!(s.tell("Ticket 4 started.").await, "Told the person.");
        assert_eq!(s.slack.sent().len(), before, "nothing more in Slack");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_held_for_the_roundup_is_posted_neither_in_desk_nor_in_slack_and_held_once() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        let merged = json!({ "text": "Ticket 3 is merged.", "kind": "finished" });
        for _ in 0..2 {
            let told = s.call("crew.tell_person", merged.clone()).await.unwrap();
            assert!(
                told["unsent"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("Held for the") && t.contains("send it again")),
                "{told}"
            );
        }
        assert!(s.slack.sent().is_empty(), "{:?}", s.slack.sent());
        let dm = s
            .overseer
            .sessions
            .get(&s.c.id.to_string())
            .unwrap()
            .unwrap();
        assert!(!dm
            .messages
            .iter()
            .any(|m| m.content.contains("Ticket 3 is merged.")));
        let held = s.store.held(s.c.id).await.unwrap();
        assert_eq!(held.len(), 1, "said twice, held once: {held:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_classic_boss_posts_nothing_to_slack() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"classic\"", "\"slack\""),
        )
        .await;
        assert_eq!(
            slack::post(&s.crew, &s.c, Post::Text("Ticket 3 is merged.")).await,
            None
        );
        assert!(s.slack.sent().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_boss_its_person_has_only_in_desk_posts_nothing_to_slack() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(dir.path(), pool, store, &conversing("act", "nudge = true")).await;
        assert_eq!(s.tell("Ticket 3 is merged.").await, "Told the person.");
        assert!(s.slack.sent().is_empty());
        assert_eq!(s.store.slack_thread(s.c.id).await.unwrap(), None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_persons_go_on_in_slack_lifts_a_limits_pause_as_in_the_dm() {
    use crate::boss::store::PauseWhy;

    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        crate::boss::limit::desk::install(&s.crew, Arc::clone(&s.store));
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;

        s.store.pause(s.c.id, PauseWhy::Limit, None).await.unwrap();
        let go_on = Change::Wrote {
            text: "Go on.",
            files: &*NO_FILES,
        };
        assert_eq!(
            s.heard(&thread, "9.1", SLACK_USER, go_on).await,
            Some(Ok(()))
        );
        let pause = s.store.conversation(s.c.id).await.unwrap().unwrap().pause;
        assert!(pause.is_none(), "lifted: {pause:?}");
        assert_eq!(s.thread().await, thread, "still the conversation's");
    })
    .await;
}

/// A channel has a Slack thread of its own, opened naming its work, where
/// what it tells the person goes and what they write there reaches it.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_tells_the_person_in_a_slack_thread_of_its_own() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let main_thread = s.thread().await;
        s.call(
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export", "ticket": "DW-1" }),
        )
        .await
        .unwrap();
        let goal = s.store.items(s.c.id, false).await.unwrap()[0].clone();
        let bosses = s.crew.bosses().unwrap();
        let channel =
            crate::boss::channels::open(bosses, s.overseer.sessions.as_ref(), &s.c, &goal)
                .await
                .unwrap();

        assert_eq!(
            slack::post(&s.crew, &channel, Post::Text("The export is half done.")).await,
            Some(Ok(()))
        );
        let ts = s
            .store
            .slack_thread(channel.id)
            .await
            .unwrap()
            .and_then(|t| t.ts)
            .expect("its own thread");
        assert_ne!(ts, main_thread);
        let sent = s.slack.sent();
        let first = &sent[sent.len() - 2];
        assert_eq!(first.1, None, "a thread of its own: {sent:?}");
        assert!(
            first.2.starts_with("*Billing export · Desk* · DW-1"),
            "{}",
            first.2
        );
        assert_eq!(sent[sent.len() - 1].1.as_deref(), Some(ts.as_str()));

        let before = s.store.now().await.unwrap();
        let wrote = Change::Wrote {
            text: "Semicolons for DE.",
            files: &*NO_FILES,
        };
        let heard = slack::heard(
            &s.overseer,
            Heard {
                workspace: WORKSPACE,
                channel: DM,
                thread: &ts,
                ts: "9.2",
                user: SLACK_USER,
                change: wrote,
            },
        )
        .await;
        assert_eq!(heard, Some(Ok(())));
        let given = s.store.person_words(channel.id, before).await.unwrap();
        assert!(
            given
                .iter()
                .any(|n| n.notice.text.contains("Semicolons for DE.")),
            "{given:?}"
        );
        // Their words wake the channel: its round takes them before the
        // turn both lines are told in begins, so no round begins between.
        eventually("the channel took their words", async || {
            s.store
                .pending(channel.id, 1)
                .await
                .unwrap()
                .is_empty()
                .then_some(())
        })
        .await;

        s.store.begin_turn(channel.id).await.unwrap();
        let tell = s.overseer.tools.get("crew.tell_person").unwrap();
        let input = json!({ "text": "The export is stuck.", "kind": "problem" });
        for _ in 0..2 {
            let r = workforce_agent::runner::CURRENT_SESSION_ID
                .scope(channel.id.to_string(), tell.execute(input.clone()))
                .await
                .unwrap();
            assert!(r.success, "{:?}", r.error);
        }
        let in_main: Vec<_> = s
            .slack
            .sent()
            .into_iter()
            .filter(|(_, thread, text)| {
                thread.as_deref() == Some(main_thread.as_str())
                    && text.contains("The export is stuck.")
            })
            .collect();
        assert_eq!(
            in_main.len(),
            1,
            "main's thread has its line once: {in_main:?}"
        );
        assert!(
            in_main[0].2.starts_with("#Billing export · "),
            "{in_main:?}"
        );
    })
    .await;
}
