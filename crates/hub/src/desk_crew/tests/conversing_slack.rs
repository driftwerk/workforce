//! A boss that runs as one conversation has it in its person's Slack DM
//! too, once they ask for Slack (DW-868 §9.4): one thread, opened once,
//! where what the boss tells them and its cards are posted, their words are
//! the conversation's notices, kept once, and its cards are answered with
//! only what goes to the boss.

use uuid::Uuid;
use workforce_common::channels::desk::DeskMark;
use workforce_common::channels::SharedFile;
use workforce_common::session::SessionAttachment;
use workforce_desk::open_item::{NewItem, OpenKind, OpenState};
use workforce_postgres::PostgresPool;
use workforce_skills::adapters::image_view::ConversationFiles;
use workforce_skills::adapters::slack::SlackAction;

use super::conversing::{conversing, with_stores};
use super::*;
use crate::boss::slack::{self, Answered, At, Change, Heard, Post, Pressed};
use crate::boss::store::{Conversation, NewSlackLine, SlackDone};
use crate::boss::{BossKey, BossStore};
use crate::serve::testing::SentToSlack;

const WORKSPACE: &str = "T1";
/// The person's Slack account: theirs is their name where no identity
/// store links one.
const SLACK_USER: &str = PERSON;
const DM: &str = "D-person-1";

/// A file attached in Slack, as Slack describes it.
fn shared(id: &str, name: &str) -> SharedFile {
    SharedFile {
        id: id.into(),
        name: name.into(),
        mimetype: "application/octet-stream".into(),
        size: 4,
        url: Some(format!("https://files.example.com/{id}")),
    }
}

fn png(name: &str) -> SessionAttachment {
    SessionAttachment::from_bytes(name, "image/png", b"\x89PNG")
}

/// A boss whose person has it in Slack when `also_to` names `slack`,
/// running its conversation on its Desk DM, with a Slack that keeps what
/// it is sent.
struct Slacked {
    overseer: Arc<AgentService>,
    crew: Arc<CrewHub>,
    d: Desk,
    store: Arc<dyn BossStore>,
    c: Conversation,
    /// The piece of work on its list what it tells the person is about.
    about: String,
    slack: Arc<SentToSlack>,
    raw: PostgresPool,
    /// Ends its crew's loops, the one that sweeps and runs turns included.
    stop: CancellationToken,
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
        let stop = CancellationToken::new();
        let d = desk(pool.clone(), dir).await;
        let (overseer, crew, d, _llm) =
            overseeing_conversing_on(dir, d, toml, Arc::clone(&store), stop.clone()).await;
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
        let now = chrono::Utc::now();
        let tickets = crate::boss::store::WorkItem {
            title: "Tickets".into(),
            state: crate::boss::store::ItemState::Done,
            ..crate::boss::work::blank(Uuid::new_v4(), c.id, now, now)
        };
        store.add_item(&tickets).await.unwrap();
        Self {
            overseer,
            crew,
            d,
            store,
            c,
            about: tickets.id.to_string(),
            slack,
            raw: pool,
            stop,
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

    /// Tells the person `text`, a problem with the work [`Self::about`]
    /// names, which goes as their settings say.
    async fn tell(&self, text: &str) -> String {
        let told = self
            .call(
                "crew.tell_person",
                json!({ "text": text, "kind": "problem", "about": self.about }),
            )
            .await
            .unwrap();
        assert_eq!(
            told[crate::boss::person::LANDED],
            crate::boss::person::DM,
            "reached them in the DM: {told}"
        );
        told["told"].as_str().unwrap().to_string()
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
                at: At {
                    workspace: WORKSPACE,
                    channel: DM,
                    thread,
                    user,
                },
                ts,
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
        assert!(
            text.starts_with("Tickets: Ticket 3 is merged &lt;!"),
            "{text}"
        );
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
        s.slack.give_file("F1", png("shot.png"));
        let figures = SessionAttachment::from_bytes("figures.csv", "text/csv", b"a,b\n1,2");
        s.slack.give_file("F2", figures);
        let attached = [
            shared("F1", "shot.png"),
            shared("F2", "figures.csv"),
            shared("F3", "clip.mov"),
        ];
        s.slack.hold_files(true);
        let with_files = Change::Wrote {
            text: "see attached",
            files: &attached,
        };
        let then = Change::Wrote {
            text: "what's wrong in it?",
            files: &[],
        };

        assert_eq!(
            s.heard(&thread, "9.3", SLACK_USER, with_files).await,
            Some(Ok(()))
        );
        assert_eq!(
            s.heard(&thread, "9.4", SLACK_USER, then).await,
            Some(Ok(()))
        );
        assert!(s.persons().await.is_empty(), "it waits behind the files");
        s.slack.hold_files(false);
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
            files: &[],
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
        assert_eq!(s.slack.fetches(), ["F1", "F2", "F3"], "fetched once");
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
            files: &[],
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
                s.heard(&thread, "9.1", SLACK_USER, Change::Deleted { at: "9.8" })
                    .await,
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
            files: &[],
        };
        for _ in 0..2 {
            assert_eq!(s.heard(&thread, "9.1", SLACK_USER, wrote).await, None);
        }
        let told = eventually("told", async || {
            let told: Vec<_> = s
                .slack
                .sent()
                .into_iter()
                .filter(|(_, t, text)| {
                    t.as_deref() == Some(thread.as_str())
                        && text.contains("no longer our Desk conversation")
                })
                .collect();
            (!told.is_empty()).then_some(told)
        })
        .await;
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert_eq!(s.store.slack_thread(s.c.id).await.unwrap(), None);
        assert!(s.persons().await.is_empty());

        let before = s.slack.sent().len();
        assert_eq!(s.tell("Ticket 4 started.").await, "Told the person.");
        assert_eq!(s.slack.sent().len(), before, "nothing more in Slack");
    })
    .await;
}

/// DW-1308: a word about a session whose work ended tells its outcome
/// once it is sent the person or kept to reach them, held for the roundup
/// as much as posted now; one that only holds them off tells none, though
/// it goes under the session's name.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_kept_for_the_roundup_tells_the_outcome_of_work_and_holding_words_none() {
    use crate::boss::closing::BossTurn;
    use crate::boss::store::{NewNotice, Notice, NoticeKind, NoticeState};
    use crate::boss::work::waits;
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        let session = new_session(&s.d, dir.path(), "acme-web")
            .await
            .id
            .to_string();
        let now = s.store.now().await.unwrap();
        let ask = crate::boss::work::blank(Uuid::new_v4(), s.c.id, now, now);
        let ask = s.store.add_item(&ask).await.unwrap();
        let waiting = waits::waiting_on(
            &session,
            now - chrono::Duration::seconds(1),
            now + chrono::Duration::hours(2),
        );
        assert!(s.store.rewait(&ask, &waiting).await.unwrap());
        let notice = NewNotice {
            conversation: s.c.id,
            kind: NoticeKind::TurnEnd,
            source: "desk".into(),
            about: Some(format!("session:{session}")),
            dedupe: format!("turn_end:{session}"),
            text: "acme-web finished its turn.".into(),
            at: chrono::Utc::now(),
            digest: None,
        };
        let given = [Notice {
            seq: 1,
            notice,
            recorded_at: now,
            state: NoticeState::Pending,
            given_turn: None,
            given_at: None,
            gives: 1,
            done_at: None,
            note: None,
            waited_at: None,
            wait_claimed_at: None,
            ended_well: None,
            phone: None,
        }];
        let turn = BossTurn::new(s.c.latest_turn(), &given);
        let released = waits::work_ended(s.store.as_ref(), &s.c, &given, turn.id(), waits::unlined)
            .await
            .unwrap();
        assert_eq!(released.len(), 1, "{released:?}");
        turn.work(|w| w.release(released));

        let tell = |text: &str, kind: &str| {
            let input = json!({ "text": text, "kind": kind, "about": session });
            let tool = s.overseer.tools.get("crew.tell_person").unwrap();
            let telling = workforce_agent::runner::CURRENT_SESSION_ID
                .scope(s.c.id.to_string(), async move { tool.execute(input).await });
            crate::boss::hands::within_boss_turn(Some(Arc::clone(&turn)), telling)
        };
        let store = &s.store;
        let told = |ask: Uuid| async move {
            let item = store.item(ask).await.unwrap().unwrap();
            item.work
                .iter()
                .all(|w| w.ended.is_some() && w.told.is_some())
        };
        let holding = tell("On it: checking the failed CI run now.", "problem")
            .await
            .unwrap();
        assert!(
            holding.success && holding.output.get("unsent").is_none(),
            "{holding:?}"
        );
        assert!(
            !told(ask.id).await,
            "only holding them off, though said under the session's name"
        );
        let held = tell("acme-web merged ticket 3.", "finished").await.unwrap();
        assert!(
            held.success
                && held.output["unsent"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("Held for the")),
            "{held:?}"
        );
        assert!(
            told(ask.id).await,
            "kept for the roundup, it reaches them: what its work came to is told"
        );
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
        let merged = json!({ "text": "Ticket 3 is merged.", "kind": "finished", "about": s.about });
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
            files: &[],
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

/// A channel an earlier build opened with a Slack thread of its own says
/// its last line there once it is retired, once however often it is
/// swept, and what the person writes there after reaches main, never the
/// retired channel.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_channel_closes_its_slack_thread_once_and_what_is_written_there_reaches_main() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, main_thread) = Slacked::quiet(dir.path(), pool, store).await;
        s.call(
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = s.store.items(s.c.id, false).await.unwrap()[0].clone();
        let bosses = s.crew.bosses().unwrap();
        let channel = crate::boss::channels::legacy(
            bosses,
            s.overseer.sessions.as_ref(),
            &s.c,
            Some(&goal),
            "row-billing",
        )
        .await;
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

        crate::boss::channels::retire(bosses, s.c.id).await.unwrap();
        for _ in 0..2 {
            slack::close_retired(&s.crew, bosses).await;
        }
        let closing: Vec<_> = s
            .slack
            .sent()
            .into_iter()
            .filter(|(_, thread, text)| {
                thread.as_deref() == Some(ts.as_str()) && text.contains(slack::CLOSING)
            })
            .collect();
        assert_eq!(closing.len(), 1, "said once: {closing:?}");

        let before = s.store.now().await.unwrap();
        let wrote = Change::Wrote {
            text: "Semicolons for DE.",
            files: &[],
        };
        assert_eq!(s.heard(&ts, "9.2", SLACK_USER, wrote).await, Some(Ok(())));
        let said = s.persons().await;
        assert!(
            said.iter().any(|n| n.contains("Semicolons for DE.")),
            "main hears it: {said:?}"
        );
        assert!(
            s.store
                .person_words(channel.id, before)
                .await
                .unwrap()
                .is_empty(),
            "the retired channel hears nothing"
        );
    })
    .await;
}

/// How something waiting in the conversation's Slack line stands.
#[derive(Debug, PartialEq)]
struct Waits {
    key: String,
    tries: i32,
    held: bool,
    unreached: bool,
}

/// What of a restart, a redeploy and a second hub the line outlives.
impl Slacked {
    /// A hub whose boss has its thread open, its loops stopped so nothing
    /// but the test gives what waits or takes what was given; and the thread.
    async fn quiet(dir: &Path, pool: PostgresPool, store: Arc<dyn BossStore>) -> (Self, String) {
        let s = Self::new(
            dir,
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        s.tell("Ticket 3 is merged.").await;
        let thread = s.thread().await;
        s.stop.cancel();
        (s, thread)
    }

    /// Another hub of the same install, started now, its loops stopped too.
    async fn another(&self, dir: &Path) -> Self {
        let other = Self::new(
            dir,
            self.raw.clone(),
            Arc::clone(&self.store),
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        other.stop.cancel();
        assert_eq!(other.c.id, self.c.id, "the same conversation");
        other
    }

    /// What this hub's sweep does with what waits, in the tasks returned.
    async fn sweeps(&self) -> Vec<tokio::task::JoinHandle<()>> {
        slack::sweep(
            &self.crew,
            self.crew.bosses().unwrap(),
            chrono::Duration::zero(),
        )
        .await
    }

    async fn sql(&self, sql: &str) -> u64 {
        let db = self.raw.get().await.unwrap();
        db.execute(sql, &[&self.c.id]).await.unwrap()
    }

    /// Ends whatever claim is held, as a hub that died leaves it to lapse.
    async fn lapse(&self) {
        let lapsed = "UPDATE boss.slack_line SET held_until = now() - interval '1 second' \
                      WHERE conversation = $1 AND held_until IS NOT NULL";
        assert_eq!(self.sql(lapsed).await, 1, "one claim held");
    }

    /// What waits, in the order it is given.
    async fn waits(&self) -> Vec<Waits> {
        self.raw
            .get()
            .await
            .unwrap()
            .query(
                "SELECT key, tries, held_until IS NOT NULL, unfetched_since IS NOT NULL \
                 FROM boss.slack_line WHERE conversation = $1 ORDER BY said_at, id",
                &[&self.c.id],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| Waits {
                key: r.get(0),
                tries: r.get(1),
                held: r.get(2),
                unreached: r.get(3),
            })
            .collect()
    }

    async fn wrote(&self, thread: &str, ts: &str, text: &str, files: &[SharedFile]) {
        let wrote = Change::Wrote { text, files };
        assert_eq!(
            self.heard(thread, ts, SLACK_USER, wrote).await,
            Some(Ok(()))
        );
    }

    async fn edited(&self, thread: &str, ts: &str, text: &str, at: &str) {
        let edited = Change::Edited { text, at };
        assert_eq!(
            self.heard(thread, ts, SLACK_USER, edited).await,
            Some(Ok(()))
        );
    }

    async fn deleted(&self, thread: &str, ts: &str, at: &str) {
        let deleted = Change::Deleted { at };
        assert_eq!(
            self.heard(thread, ts, SLACK_USER, deleted).await,
            Some(Ok(()))
        );
    }

    /// The person's notices once there are `n`, and nothing waits.
    async fn all_given(&self, n: usize) -> Vec<String> {
        eventually("all given", async || {
            let said = self.persons().await;
            (said.len() >= n && self.waits().await.is_empty()).then_some(said)
        })
        .await
    }

    /// The actions Slack's sockets give, dealt with by this hub's loops.
    fn dispatching(&self) -> Dispatching {
        let (actions, rx) = tokio::sync::mpsc::channel(16);
        let finish = CancellationToken::new();
        let surface: Arc<dyn workforce_common::channels::ChannelSurface> = self.slack.clone();
        let loops = crate::slack_manager::spawn_slack_dispatch_loop(
            rx,
            actions.clone(),
            Arc::clone(&self.crew.state.registry),
            HashMap::new(),
            vec![Arc::clone(&surface)],
            Vec::new(),
            HashMap::new(),
            HashMap::from([(WORKSPACE.to_string(), surface)]),
            None,
            workforce_common::sentinel_config::SentinelConfig {
                owner_slack_ids: vec![SLACK_USER.into()],
                ..Default::default()
            },
            HashMap::new(),
            self.crew.stopping().clone(),
            crate::access_gate::AccessGate::new(HashMap::new()),
            workforce_common::settings::DmRoutingConfig {
                default_agent: Some("desk".into()),
                ..Default::default()
            },
            Arc::new(crate::channel_coordinator::ChannelCoordinator::new(
                Vec::new(),
            )),
            None,
            None,
            None,
            HashMap::new(),
            finish.clone(),
        );
        Dispatching {
            actions,
            finish,
            loops,
        }
    }
}

/// A hub's Slack loops, and what feeds them.
struct Dispatching {
    actions: tokio::sync::mpsc::Sender<SlackAction>,
    finish: CancellationToken,
    loops: Vec<tokio::task::JoinHandle<()>>,
}

impl Dispatching {
    /// Ends the loops as the sockets closing does, what was sent dealt with.
    async fn finish(self) {
        self.finish.cancel();
        for ended in futures::future::join_all(self.loops).await {
            ended.unwrap();
        }
    }
}

fn typed(thread: Option<&str>, ts: &str, text: &str) -> SlackAction {
    SlackAction::ProcessMessage {
        workspace_id: WORKSPACE.into(),
        session_key: format!("slack:{WORKSPACE}:{DM}"),
        user: SLACK_USER.into(),
        text: text.into(),
        raw_text: text.into(),
        body: text.into(),
        shared: Vec::new(),
        channel: DM.into(),
        thread_ts: thread.map(str::to_string),
        message_ts: Some(ts.into()),
        is_dm: true,
        is_mentioned: true,
        system_prompt: None,
        channel_display_name: None,
        files: Vec::new(),
    }
}

fn changed(thread: &str, ts: &str, text: &str, at: &str) -> SlackAction {
    SlackAction::MessageChanged {
        workspace_id: WORKSPACE.into(),
        channel: DM.into(),
        user: SLACK_USER.into(),
        old_text: "as it was".into(),
        new_text: text.into(),
        message_ts: ts.into(),
        thread_ts: Some(thread.into()),
        edit_ts: Some(at.into()),
    }
}

fn removed(thread: &str, ts: &str, at: &str) -> SlackAction {
    SlackAction::MessageDeleted {
        workspace_id: WORKSPACE.into(),
        channel: DM.into(),
        deleted_ts: ts.into(),
        event_ts: Some(at.into()),
        user: Some(SLACK_USER.into()),
        thread_ts: Some(thread.into()),
    }
}

/// Asserts `said` is each of `parts`, in order, and nothing else.
fn in_order(said: &[String], parts: &[&str]) {
    assert_eq!(said.len(), parts.len(), "once each: {said:#?}");
    for (said, part) in said.iter().zip(parts) {
        assert!(said.contains(part), "{part:?} in {said:?}");
    }
}

/// A hub dies while it downloads a file, a message, an edit and a delete
/// waiting behind it: the hub started after it gives all four, in the order
/// the person did them, once each, whatever the dead one still tries.
#[tokio::test(flavor = "multi_thread")]
async fn what_waits_behind_a_download_outlives_the_hub_downloading_it() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        a.slack.hold_files(true);
        a.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        a.wrote(&thread, "9.2", "ignore the footer", &[]).await;
        a.edited(&thread, "9.1", "see the attached shot", "9.3")
            .await;
        a.deleted(&thread, "9.2", "9.4").await;
        eventually("the download begun", async || {
            (a.slack.fetches() == ["F1"]).then_some(())
        })
        .await;
        assert!(a.persons().await.is_empty(), "nothing goes ahead of it");
        assert_eq!(a.waits().await.len(), 4);

        let b = a.another(dir.path()).await;
        b.slack.give_file("F1", png("shot.png"));
        b.sweeps().await;
        assert!(b.slack.fetches().is_empty(), "while the claim holds");
        a.lapse().await;
        b.sweeps().await;
        let said = b.all_given(4).await;
        let order = [
            "see attached",
            "ignore the footer",
            "see the attached shot",
            "deleted a message",
        ];
        in_order(&said, &order);
        assert!(said[0].contains("shot.png"), "with its file: {said:?}");

        a.slack.hold_files(false);
        b.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        b.wrote(&thread, "9.5", "any news?", &[]).await;
        let said = b.all_given(5).await;
        in_order(&said[..4], &order);
        assert!(said[4].contains("any news?"), "{said:?}");
        assert_eq!(b.slack.fetches(), ["F1"], "sent again, not fetched again");
    })
    .await;
}

/// Two hubs hear parts of one conversation, as while one takes over from
/// another: the order is the person's, whichever hub heard what.
#[tokio::test(flavor = "multi_thread")]
async fn two_hubs_give_what_each_heard_in_the_persons_order() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        let b = a.another(dir.path()).await;
        a.slack.give_file("F1", png("shot.png"));
        a.slack.hold_files(true);
        a.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        b.deleted(&thread, "9.2", "9.4").await;
        a.edited(&thread, "9.2", "ignore the header", "9.3").await;
        b.wrote(&thread, "9.2", "ignore the footer", &[]).await;
        b.sweeps().await;
        assert!(b.persons().await.is_empty(), "nothing goes ahead of it");

        a.slack.hold_files(false);
        in_order(
            &a.all_given(4).await,
            &[
                "see attached",
                "ignore the footer",
                "ignore the header",
                "deleted a message",
            ],
        );
        assert!(b.slack.fetches().is_empty(), "fetched by one hub");
    })
    .await;
}

/// A hub told to stop lets go of what it is downloading, its try not
/// counted, and still keeps what Slack gives it, for another hub to give.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_hub_leaves_what_waits_to_another() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        a.slack.hold_files(true);
        a.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        eventually("the download begun", async || {
            (a.slack.fetches() == ["F1"]).then_some(())
        })
        .await;
        let dispatching = a.dispatching();
        a.crew.stopping().cancel();
        dispatching
            .actions
            .send(typed(Some(&thread), "9.2", "and the footer"))
            .await
            .unwrap();
        dispatching
            .actions
            .send(typed(None, "9.3", "an ordinary message"))
            .await
            .unwrap();
        dispatching.finish().await;
        let waits = eventually("let go", async || {
            Some(a.waits().await).filter(|w| w.iter().all(|w| !w.held))
        })
        .await;
        let left = |ts: &str| Waits {
            key: format!("{WORKSPACE}:{DM}:{ts}"),
            tries: 0,
            held: false,
            unreached: false,
        };
        assert_eq!(waits, [left("9.1"), left("9.2")]);
        a.sweeps().await;
        assert!(a.persons().await.is_empty());

        let b = a.another(dir.path()).await;
        b.slack.give_file("F1", png("shot.png"));
        b.sweeps().await;
        in_order(&b.all_given(2).await, &["see attached", "and the footer"]);
    })
    .await;
}

/// The loops that deal with Slack's events finish all they were sent when
/// the sockets close, as when another hub takes them over.
#[tokio::test(flavor = "multi_thread")]
async fn events_received_before_the_sockets_closed_are_all_given() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        let dispatching = s.dispatching();
        for action in [
            typed(Some(&thread), "9.1", "ignore the footer"),
            changed(&thread, "9.1", "ignore the header", "9.2"),
            removed(&thread, "9.1", "9.3"),
        ] {
            dispatching.actions.send(action).await.unwrap();
        }
        dispatching.finish().await;
        in_order(
            &s.all_given(3).await,
            &[
                "ignore the footer",
                "ignore the header",
                "deleted a message",
            ],
        );
    })
    .await;
}

/// While a boss's agent isn't live on a hub, as while it restarts, what
/// its person does is kept all the same, in no hub's memory: they are told
/// when it isn't coming back soon, and it is all given once it is live.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_done_while_the_agent_starts_waits_for_it() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool.clone(), Arc::clone(&store)).await;
        s.crew.stopping().cancel();
        s.wrote(&thread, "9.1", "ignore the footer", &[]).await;

        let elsewhere = tempfile::tempdir().unwrap();
        let (scout, _llm) = agent(elsewhere.path(), "scout", "ok").await;
        let stop = CancellationToken::new();
        stop.cancel();
        let crew = CrewHub::start(
            hub_with(
                std::slice::from_ref(&scout),
                Some(crate::boss::Bosses::local(Arc::clone(&store))),
            ),
            desk(pool, elsewhere.path()).await,
            FAST,
            stop,
        );
        let registry = Arc::clone(&crew.state.registry);
        registry.begin_loading(&AgentConfig {
            id: "desk".into(),
            ..Default::default()
        });
        let (overseer, _llm) = agent(dir.path(), "desk", "ok").await;
        write_config(&overseer, &oversight("\"conversation\"", "\"slack\""));
        let restarting = Slacked {
            slack: SentToSlack::in_workspace(&overseer, WORKSPACE).await,
            overseer: Arc::clone(&overseer),
            crew,
            ..s
        };
        for swept in restarting.sweeps().await {
            swept.await.unwrap();
        }
        let dispatching = restarting.dispatching();
        for action in [
            changed(&thread, "9.1", "ignore the header", "9.2"),
            removed(&thread, "9.1", "9.3"),
            typed(Some(&thread), "9.4", "start again"),
        ] {
            dispatching.actions.send(action).await.unwrap();
        }
        let waits = eventually("all kept", async || {
            Some(restarting.waits().await).filter(|w| w.len() == 4)
        })
        .await;
        assert!(waits.iter().all(|w| w.tries == 0), "left: {waits:?}");
        assert!(restarting.persons().await.is_empty());
        assert!(restarting.slack.sent().is_empty(), "it is starting");

        let config = AgentConfig {
            id: "desk".into(),
            ..Default::default()
        };
        // Not told while another hub, whose boss is live, is giving it.
        let (other, hold) = (Uuid::new_v4(), Duration::from_secs(60));
        let taken = restarting
            .store
            .take_line(restarting.c.id, other, hold)
            .await
            .unwrap()
            .unwrap();
        let long_ago = "UPDATE boss.slack_line SET taken_in_at = now() - interval '1 minute' \
                        WHERE conversation = $1";
        assert_eq!(restarting.sql(long_ago).await, 4);
        registry.load_failed(&config, "its folder is gone".into());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(restarting.slack.sent().is_empty(), "being given elsewhere");
        // Nor while it is new, however long the boss has been waited for:
        // another hub may be about to give it. Looked at every 5 seconds.
        let new = "UPDATE boss.slack_line SET taken_in_at = now() + interval '1 hour' \
                   WHERE conversation = $1";
        assert_eq!(restarting.sql(new).await, 4);
        let left = restarting.store.leave_line(taken.id, other, false).await;
        assert!(left.unwrap());
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(restarting.slack.sent().is_empty(), "not waiting for long");
        assert_eq!(restarting.sql(long_ago).await, 4);
        eventually("told it isn't back", async || {
            (!restarting.slack.sent().is_empty()).then_some(())
        })
        .await;
        let (_, on, text) = restarting.slack.sent().remove(0);
        assert_eq!(on.as_deref(), Some(thread.as_str()));
        assert!(text.contains("reaches it once it is back"), "{text}");

        registry.begin_loading(&config);
        dispatching
            .actions
            .send(typed(Some(&thread), "9.5", "and hurry"))
            .await
            .unwrap();
        eventually("kept too", async || {
            (restarting.waits().await.len() == 5).then_some(())
        })
        .await;
        registry.insert("desk", overseer);
        in_order(
            &restarting.all_given(5).await,
            &[
                "ignore the footer",
                "ignore the header",
                "deleted a message",
                "start again",
                "and hurry",
            ],
        );
        let sent = restarting.slack.sent();
        assert_eq!(sent.len(), 1, "told once: {sent:?}");

        // Gone again, though nothing was done while it was back.
        restarting.crew.state.registry.remove("desk").unwrap();
        restarting
            .crew
            .state
            .registry
            .load_failed(&config, "its folder is gone".into());
        dispatching
            .actions
            .send(typed(Some(&thread), "9.6", "still there?"))
            .await
            .unwrap();
        eventually("told of this time too", async || {
            (restarting.slack.sent().len() == 2).then_some(())
        })
        .await;
    })
    .await;
}

/// A file that can't be fetched after a restart, or whose fetching never
/// ends, leaves the boss the person's words, and a note that it is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_not_fetched_after_a_restart_is_said_with_the_words() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        a.crew.stopping().cancel();
        a.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        let b = a.another(dir.path()).await;
        b.sweeps().await;
        let said = b.all_given(1).await;
        assert!(said[0].contains("see attached"), "{said:?}");
        assert!(
            said[0].contains("`shot.png`, but it was not downloaded"),
            "{said:?}"
        );

        a.wrote(&thread, "9.2", "and this one", &[shared("F2", "log.txt")])
            .await;
        let thrice = "UPDATE boss.slack_line SET fetches = 3 WHERE conversation = $1";
        assert_eq!(b.sql(thrice).await, 1);
        b.sweeps().await;
        let said = b.all_given(2).await;
        assert!(said[1].contains("and this one"), "{said:?}");
        assert!(said[1].contains("after several tries"), "{said:?}");
        assert_eq!(b.slack.fetches(), ["F1"], "not tried a fourth time");
    })
    .await;
}

/// A hub whose Slack isn't up yet leaves a message with files as it was,
/// however long ago it was sent, and gives it whole once Slack is; only
/// when Slack stays away is it given without them.
#[tokio::test(flavor = "multi_thread")]
async fn files_wait_for_slack_to_come_up() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        a.crew.stopping().cancel();
        let b = a.another(dir.path()).await;
        let key = workforce_common::channels::SurfaceKey::workspace("slack", WORKSPACE);
        b.overseer.surface_registry.write().await.deregister(&key);
        a.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        let long_ago = "UPDATE boss.slack_line SET taken_in_at = now() - interval '1 day' \
                        WHERE conversation = $1";
        assert_eq!(b.sql(long_ago).await, 1);
        let left =
            async || Some(b.waits().await).filter(|w| w.iter().any(|w| w.unreached && !w.held));
        b.sweeps().await;
        let waits = eventually("left", &left).await;
        assert_eq!(waits[0].tries, 0, "not counted");
        assert!(b.persons().await.is_empty());

        let slack = SentToSlack::in_workspace(&b.overseer, WORKSPACE).await;
        slack.give_file("F1", png("shot.png"));
        b.sweeps().await;
        let said = b.all_given(1).await;
        assert!(said[0].contains("shot.png"), "{said:?}");
        assert!(!said[0].contains("not seen it"), "{said:?}");

        b.overseer.surface_registry.write().await.deregister(&key);
        a.wrote(&thread, "9.2", "and this one", &[shared("F2", "log.txt")])
            .await;
        b.sweeps().await;
        eventually("left", &left).await;
        let gone = "UPDATE boss.slack_line SET unfetched_since = now() - interval '11 minutes' \
                    WHERE conversation = $1";
        assert_eq!(b.sql(gone).await, 1);
        b.sweeps().await;
        let said = b.all_given(2).await;
        assert!(said[1].contains("and this one"), "{said:?}");
        assert!(said[1].contains("no Slack workspace could fetch it"));
    })
    .await;
}

/// A hub that died once the person's words were shown, before their boss
/// was told: the next tells it, with the files their row kept, what was
/// said of the others, and their Stop lifted, unless they pressed it since.
#[tokio::test(flavor = "multi_thread")]
async fn words_shown_but_not_given_when_a_hub_died_are_given_whole() {
    use crate::boss::store::PauseWhy;

    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        s.slack.give_file("F1", png("shot.png"));
        let files = [shared("F1", "shot.png"), shared("F2", "clip.mov")];
        s.wrote(&thread, "9.1", "see attached", &files).await;
        s.all_given(1).await;
        let fetched = s.slack.fetches();
        let paused = async || {
            let c = s.store.conversation(s.c.id).await.unwrap().unwrap();
            c.pause.map(|p| p.why)
        };

        let left = |ts: &str| {
            let id = format!("{WORKSPACE}:{DM}:{ts}");
            NewSlackLine {
                conversation: s.c.id,
                key: id.clone(),
                said_at: chrono::Utc::now(),
                workspace: WORKSPACE.into(),
                channel: DM.into(),
                thread: thread.clone(),
                done: SlackDone::Wrote {
                    id,
                    text: "see attached".into(),
                    files: files.to_vec(),
                },
            }
        };
        for pressed_since in [false, true] {
            // As the hub that died left it: the row and what was said of
            // the files kept, the notice not, and its claim lapsed.
            let untold = "DELETE FROM boss.inbox WHERE conversation = $1 AND source = 'slack'";
            assert_eq!(s.sql(untold).await, 1);
            if !pressed_since {
                s.store.pause(s.c.id, PauseWhy::Stop, None).await.unwrap();
            }
            assert!(s.store.put_line(&left("9.1")).await.unwrap());
            let (died, hold) = (Uuid::new_v4(), Duration::from_secs(60));
            let taken = s
                .store
                .take_line(s.c.id, died, hold)
                .await
                .unwrap()
                .unwrap();
            let missed = ["`clip.mov` was not downloaded.".to_string()];
            assert!(s
                .store
                .note_line(taken.id, died, &missed, None)
                .await
                .unwrap());
            if pressed_since {
                s.store.pause(s.c.id, PauseWhy::Stop, None).await.unwrap();
            }
            s.lapse().await;

            s.sweeps().await;
            let said = s.all_given(1).await;
            assert!(said[0].contains("see attached"), "{said:?}");
            assert!(said[0].contains(r#""shot.png""#), "{said:?}");
            assert!(said[0].contains("`clip.mov` was not"), "{said:?}");
            let stopped = pressed_since.then_some(PauseWhy::Stop);
            assert_eq!(paused().await, stopped);
        }

        // One that died before the row was kept left what it had fetched.
        let shot = crate::boss::person::kept(
            s.overseer.sessions.as_ref(),
            &s.c,
            &format!("{WORKSPACE}:{DM}:9.1"),
        )
        .unwrap();
        assert_eq!(shot.len(), 1, "{shot:?}");
        assert!(s.store.put_line(&left("9.2")).await.unwrap());
        let (died, hold) = (Uuid::new_v4(), Duration::from_secs(60));
        let taken = s
            .store
            .take_line(s.c.id, died, hold)
            .await
            .unwrap()
            .unwrap();
        assert!(s
            .store
            .note_line(taken.id, died, &[], Some(&shot))
            .await
            .unwrap());
        s.lapse().await;
        s.sweeps().await;
        let said = s.all_given(2).await;
        assert!(said[1].contains(r#""shot.png""#), "{said:?}");

        assert_eq!(s.slack.fetches(), fetched, "nothing fetched again");
        assert_eq!(s.rows(&format!("{WORKSPACE}:{DM}:9.1")).len(), 1);
    })
    .await;
}

/// What can never be given doesn't hold up what follows for good, nor does
/// it go unsaid: its person is told, and it waits until Slack took that.
#[tokio::test(flavor = "multi_thread")]
async fn what_cant_be_given_is_told_to_the_person_before_it_goes() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        let stopping = s.another(dir.path()).await;
        stopping.crew.stopping().cancel();
        stopping
            .wrote(&thread, "9.1", "ignore the footer", &[])
            .await;
        let failed = "UPDATE boss.slack_line SET tries = 6, \
                      taken_in_at = now() - interval '2 hours' WHERE conversation = $1";
        assert_eq!(s.sql(failed).await, 1);

        s.slack.refuse(true);
        s.sweeps().await;
        eventually("Slack refused it", async || {
            (s.slack.refused() == 1).then_some(())
        })
        .await;
        assert_eq!(s.waits().await.len(), 1, "it stays");
        s.slack.refuse(false);
        s.lapse().await;
        s.sweeps().await;
        assert!(s.all_given(0).await.is_empty(), "not given");
        assert_eq!(s.slack.refused(), 1);
        let told = s.slack.sent().pop().unwrap();
        assert_eq!(told.1.as_deref(), Some(thread.as_str()));
        assert!(told.2.contains("send it again"), "{told:?}");
        assert!(told.2.contains("ignore the footer"), "{told:?}");

        stopping.wrote(&thread, "9.2", "and the header", &[]).await;
        write_config(&s.overseer, &oversight("\"classic\"", "\"slack\""));
        s.sweeps().await;
        assert!(s.all_given(0).await.is_empty(), "no longer its boss's");
        let told = s.slack.sent().pop().unwrap();
        assert!(told.2.contains("no longer has this"), "{told:?}");
        assert!(told.2.contains("and the header"), "{told:?}");

        write_config(&s.overseer, &oversight("\"conversation\"", "\"slack\""));
        stopping.wrote(&thread, "9.3", "and the logo", &[]).await;
        let untold = "UPDATE boss.slack_line SET tries = 6, \
                      taken_in_at = now() - interval '2 days' WHERE conversation = $1";
        assert_eq!(s.sql(untold).await, 1);
        stopping.wrote(&thread, "9.4", "any news?", &[]).await;
        s.slack.refuse(true);
        s.sweeps().await;
        in_order(&s.all_given(1).await, &["any news?"]);
    })
    .await;
}

/// Its boss switched, and the line its person gets.
impl Slacked {
    /// Its boss switched to classic, in its config alone.
    fn goes_classic(&self) {
        write_config(&self.overseer, &oversight("\"classic\"", "\"slack\""));
        self.synced();
    }

    /// Its tools said to be set as its config has them now, as its crew's
    /// loops, which would, are stopped: its turns don't wait for them.
    fn synced(&self) {
        for (s, o) in self.crew.overseeing() {
            let id = s.agent_id.as_str().to_string();
            let set = (o.scope, o.level, o.runtime);
            self.crew.tooled.lock().insert(id, set);
        }
    }

    /// Its boss given another scope, in its config alone.
    async fn goes_to_acme(&self) {
        self.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        let there = oversight("\"conversation\"", "\"slack\"");
        write_config(&self.overseer, &format!("{there}group = \"acme\"\n"));
        self.synced();
    }

    /// Sweeps until the person has a line about `text` in Slack: one, and
    /// no turn is given it.
    async fn has_one_line(&self, text: &str) {
        let bosses = self.crew.bosses().unwrap().clone();
        let hands = crate::boss::hands::HubHands::new(&self.crew, bosses);
        let told = || {
            let sent = self.slack.sent();
            let told = sent
                .iter()
                .filter(|(_, _, said)| said.contains(text) && said.contains("reach"));
            told.count()
        };
        eventually("told", async || {
            crate::boss::runner::Hands::ready(&hands).await;
            (told() > 0).then_some(())
        })
        .await;
        crate::boss::runner::Hands::ready(&hands).await;
        assert_eq!(told(), 1, "recorded: {:?}", self.persons().await);
        let dm = self.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let read = dm.unwrap().messages.into_iter().find(|m| {
            m.role == workforce_common::session::MessageRole::User
                && m.is_replayed()
                && m.content.contains(text)
        });
        assert!(read.is_none(), "a turn was given it: {read:?}");
    }
}

/// A message claimed beside a switch to classic has one line.
#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_message_has_one_line_after_a_switch() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        let stopping = s.another(dir.path()).await;
        stopping.crew.stopping().cancel();
        stopping.wrote(&thread, "9.1", "and the header", &[]).await;
        assert_eq!(s.waits().await.len(), 1, "it waits");

        let mut client = s.raw.get().await.unwrap();
        let row = client.transaction().await.unwrap();
        let holder: i32 = row
            .query_one(
                "SELECT pg_backend_pid() FROM boss.conversations \
                 WHERE id = $1 FOR NO KEY UPDATE",
                &[&s.c.id],
            )
            .await
            .unwrap()
            .get(0);
        let giving = s.sweeps().await;
        assert_eq!(giving.len(), 1);
        eventually("the claim waiting on main's row", async || {
            s.raw
                .get()
                .await
                .unwrap()
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)))",
                    &[&holder],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
                .then_some(())
        })
        .await;
        s.goes_classic();
        row.commit().await.unwrap();
        for given in giving {
            given.await.unwrap();
        }
        s.has_one_line("and the header").await;
    })
    .await;
}

/// A message with files, beside a switch to classic, has one line.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_with_files_has_one_line_after_a_switch() {
    with_stores(|pool, store| async move {
        crate::desk_attachments::tests::store();
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        s.slack.give_file("F1", png("shot.png"));
        s.slack.hold_files(true);
        s.wrote(&thread, "9.1", "see attached", &[shared("F1", "shot.png")])
            .await;
        eventually("the download begun", async || {
            (s.slack.fetches() == ["F1"]).then_some(())
        })
        .await;
        s.goes_classic();
        s.slack.hold_files(false);
        eventually("nothing waits", async || {
            s.waits().await.is_empty().then_some(())
        })
        .await;
        s.has_one_line("see attached").await;
    })
    .await;
}

/// A message beside a scope change has one line, with files or without.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_has_one_line_after_a_scope_change() {
    for with_file in [false, true] {
        with_stores(|pool, store| async move {
            crate::desk_attachments::tests::store();
            let dir = tempfile::tempdir().unwrap();
            let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
            if with_file {
                s.slack.give_file("F1", png("shot.png"));
                s.slack.hold_files(true);
                let files = [shared("F1", "shot.png")];
                s.wrote(&thread, "9.1", "see attached", &files).await;
                eventually("the download begun", async || {
                    (s.slack.fetches() == ["F1"]).then_some(())
                })
                .await;
                s.goes_to_acme().await;
                s.slack.hold_files(false);
            } else {
                s.wrote(&thread, "9.1", "see attached", &[]).await;
                s.all_given(1).await;
                s.goes_to_acme().await;
            }
            eventually("nothing waits", async || {
                s.waits().await.is_empty().then_some(())
            })
            .await;
            s.has_one_line("see attached").await;
        })
        .await;
    }
}

/// A boss whose config can't be read as a hub starts isn't one that no
/// longer has the conversation: what waits stays until it can be.
#[tokio::test(flavor = "multi_thread")]
async fn what_waits_stays_while_its_boss_s_config_cant_be_read() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (a, thread) = Slacked::quiet(dir.path(), pool, store).await;
        a.crew.stopping().cancel();
        a.wrote(&thread, "9.1", "ignore the footer", &[]).await;
        let b = a.another(dir.path()).await;
        let config = workforce_common::config_files::WORKSPACE_CONFIG;
        std::fs::write(b.overseer.workspace.join(config), "[[").unwrap();
        b.crew.reads.forget_all();
        for swept in b.sweeps().await {
            swept.await.unwrap();
        }
        assert_eq!(b.waits().await.len(), 1, "it stays");
        assert!(b.slack.sent().is_empty(), "{:?}", b.slack.sent());

        write_config(&b.overseer, &oversight("\"conversation\"", "\"slack\""));
        b.sweeps().await;
        in_order(&b.all_given(1).await, &["ignore the footer"]);
    })
    .await;
}

/// An identity store that can't be read.
struct Unreadable;

impl workforce_identity::store::IdentityStore for Unreadable {
    fn create(&self, _: &workforce_identity::types::Identity) -> eyre::Result<()> {
        eyre::bail!("the store is down")
    }
    fn get_by_id(&self, _: Uuid) -> eyre::Result<Option<workforce_identity::types::Identity>> {
        eyre::bail!("the store is down")
    }
    fn get_by_email(&self, _: &str) -> eyre::Result<Option<workforce_identity::types::Identity>> {
        eyre::bail!("the store is down")
    }
    fn get_by_linked_id(
        &self,
        _: &str,
        _: &str,
    ) -> eyre::Result<Option<workforce_identity::types::Identity>> {
        eyre::bail!("the store is down")
    }
    fn update(&self, _: &workforce_identity::types::Identity) -> eyre::Result<()> {
        eyre::bail!("the store is down")
    }
    fn change_links(
        &self,
        _: uuid::Uuid,
        _: workforce_identity::store::LinksChange<'_>,
    ) -> eyre::Result<bool> {
        eyre::bail!("the store is down")
    }
    fn delete(&self, _: Uuid) -> eyre::Result<()> {
        eyre::bail!("the store is down")
    }
    fn list(
        &self,
        _: &workforce_identity::store::IdentityFilter,
    ) -> eyre::Result<Vec<workforce_identity::types::Identity>> {
        eyre::bail!("the store is down")
    }
    fn count_filtered(&self, _: &workforce_identity::store::IdentityFilter) -> eyre::Result<usize> {
        eyre::bail!("the store is down")
    }
}

/// Whose thread it is can't be read just now: the person is asked to say it
/// again, never taken for someone else, whose edit or delete is no boss's.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_done_while_its_person_cant_be_read_is_said_not_to_be_kept() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (s, thread) = Slacked::quiet(dir.path(), pool, store).await;
        let known = "UPDATE boss.conversations SET person = gen_random_uuid()::text WHERE id = $1";
        assert_eq!(s.sql(known).await, 1);
        s.overseer.set_identity_store(Arc::new(Unreadable));

        let deleted = Change::Deleted { at: "9.2" };
        let heard = s.heard(&thread, "9.1", SLACK_USER, deleted).await;
        assert!(matches!(heard, Some(Err(_))), "{heard:?}");
        let dispatching = s.dispatching();
        dispatching
            .actions
            .send(removed(&thread, "9.1", "9.2"))
            .await
            .unwrap();
        dispatching.finish().await;
        assert!(crate::shutdown::settled(Duration::from_secs(10)).await);
        let sent = s.slack.sent();
        assert!(
            sent.iter()
                .any(|(_, _, text)| text.contains("send it again")),
            "a stopping hub says so before it goes: {sent:?}"
        );
    })
    .await;
}

/// A turn given the person's words from Slack replies with its closing
/// words in their Slack thread too, once however often their words are
/// given after a lost turn: one row in their DM, one post in Slack, and
/// their ask closed by the reply, the second time too. A different answer
/// to their words given for the first time is posted as a reply of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_to_their_slack_words_is_posted_in_slack_once_after_a_lost_turn() {
    use crate::boss::closing::tests::result;
    use crate::boss::closing::BossTurn;
    use crate::boss::reply::{deliver, Teller};
    const ANSWER: &str = "Billing is done; auth is still open.";
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let s = Slacked::new(
            dir.path(),
            pool,
            store,
            &oversight("\"conversation\"", "\"slack\""),
        )
        .await;
        let key = "slack:1700000000.000100";
        let given = super::conversing::heard(&s.store, &s.c, key, "Which tickets are open?").await;
        let teller = Teller::Crew(Arc::downgrade(&s.crew));
        let left = result(ANSWER, &[]);

        let turn = BossTurn::new(s.c.latest_turn(), &given);
        let once = deliver(&teller, s.store.as_ref(), &s.c, &turn, &left).await;
        assert!(once.is_some(), "replied");
        let ask = crate::boss::work::asks::ask_id(s.c.id, key);
        let answered = s.store.item(ask).await.unwrap().unwrap();
        assert!(answered.replied_at.is_some(), "kept as its reply");
        assert_eq!(answered.state, crate::boss::store::ItemState::Done);
        s.store
            .save_item(&crate::boss::store::WorkItem {
                state: crate::boss::store::ItemState::Open,
                ..answered
            })
            .await
            .unwrap();
        let lost = BossTurn::new(format!("{}:again", s.c.latest_turn()), &given);
        assert_eq!(
            deliver(&teller, s.store.as_ref(), &s.c, &lost, &left).await,
            once,
            "their words given again after a lost turn"
        );

        let in_slack: Vec<_> = s
            .slack
            .sent()
            .into_iter()
            .filter(|(_, _, text)| text.contains("auth is still open"))
            .collect();
        assert_eq!(in_slack.len(), 1, "posted in Slack once: {in_slack:?}");
        assert_eq!(in_slack[0].1.as_deref(), Some(s.thread().await.as_str()));
        let dm = s
            .overseer
            .sessions
            .get(&s.c.id.to_string())
            .unwrap()
            .unwrap();
        let told: Vec<&str> = dm
            .messages
            .iter()
            .filter(|m| m.desk.as_ref().is_some_and(|mark| mark.told))
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(told, [ANSWER], "one row in their DM");
        let again = s.store.item(ask).await.unwrap().unwrap();
        assert_eq!(
            again.state,
            crate::boss::store::ItemState::Done,
            "the reply posted already closes it all the same"
        );

        const OTHER: &str = "Billing and auth are both done.";
        s.store
            .save_item(&crate::boss::store::WorkItem {
                state: crate::boss::store::ItemState::Open,
                ..again
            })
            .await
            .unwrap();
        let first: Vec<_> = given
            .iter()
            .map(|n| crate::boss::store::Notice {
                gives: 0,
                ..n.clone()
            })
            .collect();
        let other = BossTurn::new(format!("{}:other", s.c.latest_turn()), &first);
        let second = deliver(&teller, s.store.as_ref(), &s.c, &other, &result(OTHER, &[])).await;
        assert!(second.is_some() && second != once, "{second:?}");
        let posts = s.slack.sent();
        let posted = |words: &str| posts.iter().filter(|(_, _, t)| t.contains(words)).count();
        assert_eq!(
            (posted("auth is still open"), posted("both done")),
            (1, 1),
            "a different answer is a post of its own: {posts:?}"
        );
        let dm = s
            .overseer
            .sessions
            .get(&s.c.id.to_string())
            .unwrap()
            .unwrap();
        let told: Vec<&str> = dm
            .messages
            .iter()
            .filter(|m| m.desk.as_ref().is_some_and(|mark| mark.told))
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(told, [ANSWER, OTHER]);
    })
    .await;
}
