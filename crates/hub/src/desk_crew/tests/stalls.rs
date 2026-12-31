//! No update says work is stuck with nobody on it (19 Nov, 14:51: "The
//! Workforce track 2 PRs (VEL-22) haven't started, because no answers to
//! the plan's open questions are recorded", when the person had answered
//! all eight at 11:57 and the boss held their answers as an order). Every
//! stalled item says who moves it; what the boss holds goes to the session
//! and is never said to be missing; what only the person can settle is an
//! item with its answer, reminded until it is answered.

use super::super::actions::{Action, Target};
use super::super::github_seen::Pull;
use super::super::updates::UpdateWriter;
use super::*;
use workforce_common::channels::desk::DeliveryKind;
use workforce_desk::account::{Account, Done};
use workforce_desk::crew::PartyKind;
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::open_item::{ClosedBy, NewItem, OpenItem, OpenKind, OpenState};
use workforce_desk::open_item_store::Opened;
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_write::{self as write, Mover, Said};

/// A minute is 100 ms; a waiting item is reminded after 1 s.
const ACT: &str = "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
                   wake = { waiting_remind_minutes = [10, 10, 10] }\n";

/// The writer of 19 Nov: says, of every session, that no answers are
/// recorded and nothing has changed.
struct NoAnswers;

#[async_trait::async_trait]
impl UpdateWriter for NoAnswers {
    async fn write(&self, _: &str, _: &str, _: &str, user: &str) -> eyre::Result<String> {
        let sessions: Vec<serde_json::Value> = user
            .lines()
            .filter_map(|l| l.strip_prefix("Session "))
            .filter_map(|l| l.split_whitespace().next())
            .map(|id| {
                json!({
                    "id": id,
                    "headline": "The Workforce track 2 PRs haven't started, because no answers to the plan's open questions are recorded.",
                    "text": "Nothing on track 2 has changed. I noted the block on the ticket.",
                })
            })
            .collect();
        Ok(json!({ "sessions": sessions }).to_string())
    }
}

/// A writer that is down: written plainly.
struct Down;

#[async_trait::async_trait]
impl UpdateWriter for Down {
    async fn write(&self, _: &str, _: &str, _: &str, _: &str) -> eyre::Result<String> {
        eyre::bail!("the model is down")
    }
}

/// Keeps `s`'s account: `done` just now, waiting on `waiting_on`.
async fn account(d: &Desk, s: uuid::Uuid, purpose: &str, done: &[&str], waiting_on: Option<&str>) {
    let mut a = Account::new(s, "", chrono::Utc::now());
    a.purpose = purpose.into();
    for text in done {
        a.done.push(Done {
            text: (*text).into(),
            refs: vec![],
            at: chrono::Utc::now(),
            restated: false,
        });
    }
    a.waiting_on = waiting_on.map(str::to_string);
    d.store().session_account_put(&a).await.unwrap();
}

/// The newest update posted, and its items.
async fn update(overseer: &AgentService, d: &Desk, nth: usize) -> MentionedUpdate {
    let posted = eventually("the update", async || {
        overseer
            .sessions
            .find(DESK_CHANNEL, PERSON)
            .unwrap()
            .map(|s| s.messages)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| {
                m.desk
                    .as_ref()
                    .and_then(|x| x.delivery)
                    .is_some_and(|k| k == DeliveryKind::Update)
            })
            .nth(nth)
    })
    .await;
    eventually("its extras", async || {
        d.store()
            .extras(std::slice::from_ref(&posted.id))
            .await
            .unwrap()
            .remove(&posted.id)
            .and_then(|e| e.update)
    })
    .await
}

/// The item of `u` about session `s`.
fn item_of(u: &MentionedUpdate, s: uuid::Uuid) -> Said {
    u.said
        .iter()
        .find(|i| {
            i.session
                .as_ref()
                .is_some_and(|l| l.session_id == s.to_string())
        })
        .cloned()
        .unwrap_or_else(|| panic!("no item about {s}: {:?}", u.said))
}

/// The text of the `nth` update posted: what the chat, a notification and
/// a check-in carry.
fn posted_text(overseer: &AgentService, nth: usize) -> String {
    overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.desk
                .as_ref()
                .and_then(|x| x.delivery)
                .is_some_and(|k| k == DeliveryKind::Update)
        })
        .nth(nth)
        .map(|m| m.content)
        .unwrap_or_default()
}

/// What the boss sent session `s` on its line.
async fn sent(d: &Desk, s: uuid::Uuid) -> Vec<String> {
    d.line_thread(s, None, Some(100))
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.from.kind == PartyKind::Manager && m.to_session() == Some(s))
        .map(|m| m.text)
        .collect()
}

/// The person answered in the DM, and the boss kept it as an order naming
/// the ticket, with no session linked. The session then says no answers
/// are recorded, and the writer says so too: the update instead says the
/// boss has the answers and is passing them on, and the session is sent
/// them, once, however often the update is written again.
#[tokio::test(flavor = "multi_thread")]
async fn held_answers_are_passed_on_and_never_said_to_be_missing() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(NoAnswers));
        crew.look_at_updates().await;
        let answers = "VEL-22's eight section 7 design questions (cutover window 60-90 min, bge-small-en-v1.5 at 384 dims): Kingsley, 19 Nov 11:57: \"ok yes to all to approve the design\".";
        d.store()
            .item_open(&NewItem::order("desk", answers, vec![], None))
            .await
            .unwrap();
        let s = new_session(&d, dir.path(), "VEL-22").await;
        account(
            &d,
            s.id,
            "Carry out the track 2 Workforce PRs, once the owner has answered the plan's section 7 questions",
            &[
                "Read the handoff and the plan; found no recorded answers to the section 7 questions.",
                "Commented on VEL-22 that it is blocked on the owner's answers.",
            ],
            None,
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        assert!(
            !write::says_missing(&item.headline) && !write::says_missing(&item.body),
            "never that what the boss holds is missing: {item:?}"
        );
        assert!(item.headline.starts_with("I have your answers for"), "{item:?}");
        assert!(
            matches!(&item.moves, Some(Mover::Boss { doing }) if doing.contains("passing them")),
            "{item:?}"
        );
        assert_eq!(write::breaches(&item), vec![], "{item:?}");
        let text = posted_text(&overseer, 0);
        assert!(!write::says_missing(&text), "the text sent says so too: {text}");
        assert!(text.contains("I have your answers for"), "{text}");
        let to_it = eventually("the answers sent to the session", async || {
            let s = sent(&d, s.id).await;
            (!s.is_empty()).then_some(s)
        })
        .await;
        assert_eq!(to_it.len(), 1, "{to_it:?}");
        assert!(to_it[0].contains("ok yes to all to approve the design"), "{to_it:?}");

        // Said again: not sent again.
        account(
            &d,
            s.id,
            "Carry out the track 2 Workforce PRs, once the owner has answered the plan's section 7 questions",
            &["Still no recorded answers to the section 7 questions; blocked."],
            None,
        )
        .await;
        // What the next update says of it (what the boss sent, within the
        // cadence) never says it is missing.
        let next = update(&overseer, &d, 1).await;
        for i in next.said.iter().filter(|i| {
            i.session
                .as_ref()
                .is_some_and(|l| l.session_id == s.id.to_string())
        }) {
            assert!(
                !write::says_missing(&i.headline) && !write::says_missing(&i.body),
                "{i:?}"
            );
            assert_eq!(write::breaches(i), vec![], "{i:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(sent(&d, s.id).await.len(), 1, "given once");
    })
    .await;
}

/// A blocked item with nobody on it, nothing held and nothing it waits on,
/// is never said so: the boss's full turn is handed it, and the item says
/// that.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_item_always_says_who_moves_it() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, dir.path(), "legacy-removal").await;
        account(
            &d,
            s.id,
            "Remove the legacy services from staging",
            &["Legacy removal is blocked until the partner API docs move to Cufflink."],
            None,
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        for i in &u.said {
            assert!(!write::unowned(i, &[]), "an item with nobody on it: {i:?}");
        }
        let item = item_of(&u, s.id);
        assert!(item.moves.is_some(), "{item:?}");
        assert!(!item.body.is_empty());
    })
    .await;
}

/// What only the person can settle is theirs as an item: "Yours: …" in the
/// update, the item's card answering straight to the session, reminded
/// (kept outside Needs you) until it is; their answer reaches the session
/// and closes it in one line.
#[tokio::test(flavor = "multi_thread")]
async fn a_stall_only_the_person_can_settle_is_their_item_until_answered() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        super::needs_follow::outside_needs_you(
            &crew,
            workforce_desk::needs_you::NeedsFrom::Sessions,
        )
        .await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, dir.path(), "cutover").await;
        account(
            &d,
            s.id,
            "Cut the search index over to the new store",
            &["Blocked: the cutover window needs the owner's decision."],
            Some("your decision on the cutover window"),
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        let Some(Mover::Person { question, item: id }) = item.moves.clone() else {
            panic!("the person's: {item:?}");
        };
        assert!(item.body.starts_with("Yours:"), "{item:?}");
        assert!(question.contains("cutover window"), "{question}");
        let open: OpenItem = d.store().open_item(id).await.unwrap().expect("its item");
        assert!(open.dedupe_key.starts_with("waiting:"), "{open:?}");
        assert_eq!(open.session, Some(s.id));
        // Reminded until it is answered.
        let reminded = eventually("a reminder", async || {
            let i = d.store().open_item(id).await.unwrap()?;
            (i.said_count > 1).then_some(i)
        })
        .await;
        assert_eq!(reminded.state, OpenState::Open);
        // Answered from its card: to the session, and closed in one line.
        crew.answer_wait(&open, "Take the 60 minute window tonight")
            .await
            .unwrap();
        let closed = d.store().open_item(id).await.unwrap().unwrap();
        assert_eq!(closed.state, OpenState::Closed);
        assert_eq!(
            closed.closed_why.as_deref(),
            Some("You answered: Take the 60 minute window tonight")
        );
        let thread = d.line_thread(s.id, None, Some(50)).await.unwrap();
        assert!(
            thread
                .iter()
                .any(|m| m.text.contains("Take the 60 minute window tonight")),
            "{thread:?}"
        );
    })
    .await;
}

/// An answer that can't go leaves its item open, and one given twice goes
/// once.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_cant_go_leaves_its_waiting_item_open() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let boss = overseer.agent_id.as_str();
        let mut new = NewItem::ask(boss, OpenKind::Ask, None, "Which window?");
        new.dedupe_key = "waiting:nobody".into();
        let Opened::New(open) = d.store().item_open(&new).await.unwrap() else {
            panic!("a new item");
        };
        let refused = crew.answer_wait(&open, "Tonight").await.unwrap_err();
        assert_eq!(refused, "Its session is gone.");
        let again = d.store().open_item(open.id).await.unwrap().unwrap();
        assert_eq!(again.state, OpenState::Open);
        assert_eq!(again.closed_why, None);

        d.store()
            .item_close(open.id, ClosedBy::Person, "You answered: Tonight")
            .await
            .unwrap();
        let refused = crew.answer_wait(&open, "Tomorrow").await.unwrap_err();
        assert_eq!(refused, "It is closed already.");
    })
    .await;
}

/// A boss closes an item with an answer: only a whole message the person
/// wrote it since, letter for letter, is theirs. Anything it words itself is
/// its own message to the session, and never kept as their answer. The
/// person's own answer from the card is theirs.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_boss_words_itself_never_passes_as_the_persons() {
    use super::holds::call;
    use super::plans::person_says;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let boss = overseer.agent_id.as_str();
        let opened = async |session: Option<uuid::Uuid>, text: &str| {
            let mut new = NewItem::ask(boss, OpenKind::Ask, session, text);
            if let Some(s) = session {
                new.dedupe_key = super::super::waiting::stall_key(s);
            }
            match d.store().item_open(&new).await.unwrap() {
                Opened::New(open) => open.id,
                Opened::Again(_) => panic!("a new item"),
            }
        };
        let close = async |id: uuid::Uuid, answer: &str| {
            let input = json!({ "item_id": id.to_string(), "answer": answer });
            let closed = call(&crew, "crew.close_item", input).await;
            assert!(closed.success, "{:?}", closed.error);
        };
        let kept = async |id: uuid::Uuid| {
            let item = d.store().open_item(id).await.unwrap().unwrap();
            assert_eq!(item.state, OpenState::Closed);
            (item.closed_by.unwrap(), item.closed_why.unwrap())
        };
        // Written before the item was opened: no answer to it.
        person_says(&overseer, "Use the later window tonight please");

        let theirs = "Tonight at ten, once the backup is done";
        for (answer, by) in [
            ("Use the later window tonight please", PartyKind::Manager),
            ("Tonight at ten", PartyKind::Manager),
            ("They want it tonight at ten", PartyKind::Manager),
            (theirs, PartyKind::You),
        ] {
            let s = new_session(&d, dir.path(), "cutover").await;
            let id = opened(Some(s.id), "Which window?").await;
            person_says(&overseer, theirs);
            close(id, answer).await;
            let thread = d.line_thread(s.id, None, Some(50)).await.unwrap();
            let sent = thread.iter().find(|m| m.text.contains(answer)).unwrap();
            assert_eq!(sent.from.kind, by, "{answer}");
            let (closed_by, why) = kept(id).await;
            let persons = by == PartyKind::You;
            assert_eq!(closed_by == ClosedBy::Person, persons, "{answer}: {why}");
        }

        // On no session: kept as the boss's reading, or as their answer.
        let id = opened(None, "Which region?").await;
        person_says(&overseer, "Frankfurt for this one, thanks");
        close(id, "Frankfurt").await;
        let (by, why) = kept(id).await;
        assert_eq!(by, ClosedBy::Boss, "{why}");
        assert!(!workforce_desk::open_item::settled_why(&why), "{why}");
        let id = opened(None, "Which region after that?").await;
        person_says(&overseer, "Frankfurt for that one too");
        close(id, "Frankfurt for that one too").await;
        let (by, why) = kept(id).await;
        assert_eq!(by, ClosedBy::Person, "{why}");

        // Their own answer from the card.
        let s = new_session(&d, dir.path(), "cutover").await;
        let id = opened(Some(s.id), "Which window?").await;
        crew.answer_item(id, "Tonight").await.unwrap();
        let thread = d.line_thread(s.id, None, Some(50)).await.unwrap();
        let sent = thread.iter().find(|m| m.text.contains("Tonight")).unwrap();
        assert_eq!((sent.from.kind, sent.words), (PartyKind::You, None));
    })
    .await;
}

/// A boss's own answer that can't go to the session leaves the item open: to
/// a question put to the person directly, which only they answer, and from a
/// boss that may not message sessions.
#[tokio::test(flavor = "multi_thread")]
async fn a_bosss_own_answer_that_may_not_go_leaves_the_question_open() {
    use super::holds::call;
    use workforce_desk::line::{Send, Target as LineTarget};
    let no_nudge = ACT.replace("nudge = true", "nudge = false");
    for (config, to_person) in [(ACT, true), (no_nudge.as_str(), false)] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", config, &[]).await;
            let s = new_session(&d, dir.path(), "cutover").await;
            let boss = overseer.agent_id.as_str();
            let mut new = NewItem::ask(boss, OpenKind::Ask, Some(s.id), "Which window?");
            new.dedupe_key = super::super::waiting::stall_key(s.id);
            if to_person {
                let ask = Send::Ask {
                    to: LineTarget::Person,
                    text: "Which window?".into(),
                    wait: Duration::ZERO,
                    chose: None,
                    parts: Default::default(),
                };
                let from = workforce_desk::LineSender::Session(s.id);
                let asked = d.line_send(from, ask).await.unwrap();
                new.line_message = Some(asked.id);
                new.dedupe_key = format!("asked:{}", asked.id);
            }
            let Opened::New(open) = d.store().item_open(&new).await.unwrap() else {
                panic!("a new item");
            };
            let own = "I'd take the late window";
            let input = json!({ "item_id": open.id.to_string(), "answer": own });
            let refused = call(&crew, "crew.close_item", input).await;
            assert!(!refused.success);
            let why = refused.error.unwrap();
            assert!(
                why.contains("Nor was it sent as yours") && why.contains("The item is still open"),
                "{why}"
            );
            let item = d.store().open_item(open.id).await.unwrap().unwrap();
            assert_eq!(item.state, OpenState::Open);
            let thread = d.line_thread(s.id, None, Some(50)).await.unwrap();
            assert!(!thread.iter().any(|m| m.text.contains(own)), "{thread:?}");
        })
        .await;
    }
}

/// A short "yes" answers what the boss said last where it was written: the
/// DM, or that one thread of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_yes_in_a_thread_goes_by_what_the_boss_said_last_in_that_thread() {
    use super::goals::says_in_thread;
    use super::holds::call;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let boss = overseer.agent_id.as_str();
        let thread = || workforce_core::desk::dm_thread_channel(&uuid::Uuid::new_v4().to_string());
        let dm = || DESK_CHANNEL.to_string();
        // Where the boss speaks once more after their "yes".
        for (n, (wrote_in, then_in, theirs)) in [
            (thread(), Some(dm()), true),
            (thread(), Some(thread()), true),
            (dm(), Some(thread()), true),
            (thread(), None, false),
            (dm(), None, false),
        ]
        .into_iter()
        .enumerate()
        {
            let new = NewItem::ask(boss, OpenKind::Ask, None, &format!("Upgrade tier {n}?"));
            let Opened::New(open) = d.store().item_open(&new).await.unwrap() else {
                panic!("a new item");
            };
            says_in_thread(&overseer, &wrote_in, "Shall I upgrade it?", false);
            says_in_thread(&overseer, &wrote_in, "yes", true);
            let then_in = then_in.unwrap_or_else(|| wrote_in.clone());
            says_in_thread(&overseer, &then_in, "The nightly build is green.", false);
            let input = json!({ "item_id": open.id.to_string(), "answer": "yes" });
            let closed = call(&crew, "crew.close_item", input).await;
            assert!(closed.success, "{:?}", closed.error);
            let item = d.store().open_item(open.id).await.unwrap().unwrap();
            let by = match theirs {
                true => ClosedBy::Person,
                false => ClosedBy::Boss,
            };
            assert_eq!(item.closed_by, Some(by), "case {n}");
        }
    })
    .await;
}

/// An answer the hub stopped before sending, after closing its waiting
/// item as answered, is open again at start; one that went stays closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_answer_the_hub_stopped_before_sending_is_asked_again() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let boss = overseer.agent_id.as_str();
        let ask = |s: &SessionView| {
            let mut new = NewItem::ask(boss, OpenKind::Ask, Some(s.id), "Which window?");
            new.dedupe_key = super::super::waiting::stall_key(s.id);
            new
        };
        let stopped = new_session(&d, dir.path(), "stopped").await;
        let sent = new_session(&d, dir.path(), "sent").await;
        let Opened::New(lost) = d.store().item_open(&ask(&stopped)).await.unwrap() else {
            panic!("a new item");
        };
        let Opened::New(went) = d.store().item_open(&ask(&sent)).await.unwrap() else {
            panic!("a new item");
        };
        d.store()
            .item_close(lost.id, ClosedBy::Person, "You answered: Tonight")
            .await
            .unwrap();
        crew.answer_wait(&went, "Tonight").await.unwrap();

        crew.answers_lost_before(chrono::Utc::now()).await;

        let store = d.store();
        let state = |id| async move { store.open_item(id).await.unwrap().unwrap().state };
        assert_eq!(state(lost.id).await, OpenState::Open);
        assert_eq!(state(went.id).await, OpenState::Closed);
    })
    .await;
}

/// A stall whose session's PR failed CI is the boss's to fix, named from
/// what Desk already knows of its folder and its PR: who moves it reads
/// neither again.
#[tokio::test(flavor = "multi_thread")]
async fn a_stall_on_red_ci_is_said_from_what_desk_already_knows() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let folder = base.join("acme-web");
        super::act_fully::repo(&folder, "git@github.com:acme/acme-web.git");
        let head = std::fs::read_to_string(folder.join(".git/refs/heads/main")).unwrap();
        let (overseer, crew, d, llm) = overseeing(&base, pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, &folder, "acme-web fix").await;
        let url = hook_url(&base, s.id).await;
        hook(
            &url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Pushed the fix."}),
        )
        .await;
        let v = eventually("its turn done", async || {
            d.view(s.id).ok().filter(|v| v.state == SessionState::Done)
        })
        .await;
        crew.branch_seen("acme/acme-web", "main", 175);
        crew.pull_seen(
            "acme/acme-web",
            175,
            Pull {
                number: 175,
                open: true,
                head: Some(head.trim().to_string()),
                checks: Some("failure".into()),
                failed: 1,
                failed_names: vec!["Test (1/6)".into()],
                ..Default::default()
            },
        );
        let (_, o) = crew.overseer_named(overseer.agent_id.as_str()).unwrap();
        let looked = crew.glance_of(&overseer, &v, &o).await;
        assert_eq!(
            looked.stall.map(|s| s.kind),
            Some(workforce_desk::sight::StallKind::CiRed)
        );
        account(
            &d,
            s.id,
            "Fix the acme-web build",
            &["Blocked: the PR's CI failed."],
            None,
        )
        .await;
        let red = "acme-web fix's PR #175 failed CI (Test (1/6)) and nothing is fixing it.";
        let woke = eventually("the boss told of its red CI", async || {
            let w = woken_by(&llm, red).await;
            (!w.is_empty()).then_some(w)
        })
        .await;
        assert_eq!(woke.len(), 1, "{woke:?}");
        let kept_red = |v: &SessionView| {
            crew.stall_kept(v, &o)
                .filter(|(_, s)| s.kind == workforce_desk::sight::StallKind::CiRed)
        };
        assert!(kept_red(&v).is_some(), "red as kept");

        // It pushes a fix and finishes: what was kept of its folder and its
        // PR is of the head it pushed past, never said as red.
        std::fs::write(folder.join("fix.txt"), "fixed").unwrap();
        super::act_fully::git(&folder, &["add", "fix.txt"]);
        super::act_fully::git(&folder, &["commit", "-q", "-m", "Fix"]);
        let before = chrono::Utc::now();
        hook(
            &url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "Fix the build"}),
        )
        .await;
        hook(
            &url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Pushed the fix."}),
        )
        .await;
        let pushed = eventually("its next turn done", async || {
            d.view(s.id)
                .ok()
                .filter(|v| v.state == SessionState::Done)
                .filter(|_| d.state_since(s.id).is_some_and(|at| at > before))
        })
        .await;
        assert!(kept_red(&pushed).is_none(), "no stale red after its push");
    })
    .await;
}

/// What waits outside the crew is looked at again, and when is said: a
/// promise kept, which the minute's look closes once due.
#[tokio::test(flavor = "multi_thread")]
async fn a_stall_on_something_outside_is_checked_again_when_said() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, dir.path(), "release").await;
        account(
            &d,
            s.id,
            "Ship the v0.39.0 release",
            &["The release is blocked on the wasmtime audit exception."],
            Some("CI on the wasmtime pull request"),
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        let Some(Mover::Outside { check_at, .. }) = item.moves.clone() else {
            panic!("outside: {item:?}");
        };
        assert!(item.body.contains("I'll check again at"), "{item:?}");
        let recheck = d
            .store()
            .items_not_closed(Some("desk"))
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.dedupe_key.starts_with("recheck:"))
            .expect("the re-check kept");
        assert_eq!(recheck.kind, OpenKind::Promise);
        assert_eq!(
            super::super::stalls::recheck_of(&recheck.dedupe_key),
            Some((s.id, check_at))
        );
        // Due, it is looked at and closed.
        eventually("the re-check looked at", async || {
            crew.look_at_items().await;
            let i = d.store().open_item(recheck.id).await.unwrap()?;
            (i.state == OpenState::Closed).then_some(())
        })
        .await;
    })
    .await;
}

/// What a session says it waits on outside the crew stays outside, however
/// it is worded ("awaiting the reviewer's approval"): looked at again, never
/// a card for the person.
#[tokio::test(flavor = "multi_thread")]
async fn an_outside_wait_in_words_of_approval_is_still_outside() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        // An answer the boss holds for it is no answer to what it awaits.
        d.store()
            .item_open(&NewItem::order(
                "desk",
                "REL-7: the audit plan is approved.",
                vec![],
                None,
            ))
            .await
            .unwrap();
        let s = new_session(&d, dir.path(), "REL-7").await;
        account(
            &d,
            s.id,
            "Ship the v0.39.0 release",
            &["Blocked: awaiting the reviewer's approval on the audit PR."],
            Some("the reviewer's approval on the audit PR"),
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        assert!(
            matches!(item.moves, Some(Mover::Outside { .. })),
            "{item:?}"
        );
        let open = d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(
            !open.iter().any(|i| i.dedupe_key.starts_with("waiting:")),
            "no card for the person: {open:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            sent(&d, s.id).await.is_empty(),
            "nothing passed off as its answer"
        );
    })
    .await;
}

/// A boss not let to message its sessions (`act.nudge` off) never sends
/// what it holds itself: the item is the person's, with their own words to
/// send, and nothing reaches the session from the boss.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_that_may_not_message_leaves_the_held_answers_to_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let no_nudge = "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = false }\n\
                        wake = { waiting_remind_minutes = [10, 10, 10] }\n";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", no_nudge, &[]).await;
        crew.set_update_writer(Arc::new(NoAnswers));
        crew.look_at_updates().await;
        let answers = "VEL-22's section 7 design questions: Kingsley, 19 Nov 11:57: \"ok yes to all to approve the design\".";
        d.store()
            .item_open(&NewItem::order("desk", answers, vec![], None))
            .await
            .unwrap();
        let s = new_session(&d, dir.path(), "VEL-22").await;
        account(
            &d,
            s.id,
            "Carry out the track 2 Workforce PRs",
            &["Found no recorded answers to the section 7 questions; blocked."],
            None,
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        assert!(
            matches!(&item.moves, Some(Mover::Person { question, .. }) if question.contains("approve the design")),
            "{item:?}"
        );
        assert!(!write::says_missing(&item.headline), "{item:?}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(sent(&d, s.id).await.is_empty(), "the boss sent nothing");
    })
    .await;
}

/// What the boss holds for a stopped session waits on its line, and a boss
/// not let to start sessions again leaves that to the person: theirs, as
/// an item saying it has stopped, never that the answers reach it by
/// themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_session_the_boss_may_not_start_is_the_persons_to_resume() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let no_resume = "[oversight]\nenabled = true\nlevel = \"act\"\n\
                         act = { nudge = true, resume_restart = false }\n\
                         wake = { waiting_remind_minutes = [10, 10, 10] }\n";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", no_resume, &[]).await;
        crew.set_update_writer(Arc::new(NoAnswers));
        crew.look_at_updates().await;
        let answers = "VEL-22's section 7 design questions: Kingsley, 19 Nov 11:57: \"ok yes to all to approve the design\".";
        d.store()
            .item_open(&NewItem::order("desk", answers, vec![], None))
            .await
            .unwrap();
        let s = new_session(&d, dir.path(), "VEL-22").await;
        d.stop(s.id, None).unwrap();
        eventually("it to stop", async || {
            (!d.view(s.id).unwrap().live).then_some(())
        })
        .await;
        account(
            &d,
            s.id,
            "Carry out the track 2 Workforce PRs",
            &["Found no recorded answers to the section 7 questions; blocked."],
            None,
        )
        .await;
        let u = update(&overseer, &d, 0).await;
        let item = item_of(&u, s.id);
        assert!(
            matches!(&item.moves, Some(Mover::Person { question, .. }) if question.contains("has stopped")),
            "{item:?}"
        );
        assert!(item.body.starts_with("Yours:"), "{item:?}");
        assert!(!write::says_missing(&item.headline), "{item:?}");
        assert!(!d.view(s.id).unwrap().live, "not started again by the boss");
    })
    .await;
}

/// A stall's card the person set aside is left with them: not asked again
/// until the session says more. One they answered, wherever ("They
/// answered: …" from their boss too), is settled, never read as set aside.
#[tokio::test(flavor = "multi_thread")]
async fn a_stall_set_aside_is_left_and_one_answered_anywhere_is_settled() {
    use super::super::waiting::Stall;
    use workforce_desk::open_item::ClosedBy;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "cutover").await;
        let since = chrono::Utc::now();
        let ask = "The cutover waits on your decision on its window";
        let Stall::Item(i) = crew.give_stall_to_person("desk", &s, ask, "", since).await else {
            panic!("its item");
        };
        d.store()
            .item_close(i.id, ClosedBy::Person, "You dropped it.")
            .await
            .unwrap();
        assert!(matches!(
            crew.give_stall_to_person("desk", &s, ask, "", since).await,
            Stall::SetAside(_)
        ));
        // Said more since: theirs again, and answered through their boss.
        let since = chrono::Utc::now();
        let Stall::Item(i) = crew.give_stall_to_person("desk", &s, ask, "", since).await else {
            panic!("asked again");
        };
        d.store()
            .item_close(
                i.id,
                ClosedBy::Person,
                "They answered: take the 60 minute window",
            )
            .await
            .unwrap();
        assert!(matches!(
            crew.give_stall_to_person("desk", &s, ask, "", since).await,
            Stall::Settled(_)
        ));
    })
    .await;
}

/// A session the boss's message never reached, showing no progress
/// meanwhile (20 Nov: Cufflink Migration held "Go ahead… run step 12 now"
/// from 02:46 until 06:44), wakes its boss once, past `stall_minutes`, with
/// why it waits; one that keeps working on its own is left to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_never_reaches_a_session_wakes_its_boss_once() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // Gone quiet after the person's prompt stops holding it theirs (10
        // min) and its stall is said: then never said. A minute is 300 ms,
        // so a stall is 1.5 s, past any pause a loaded runner puts between
        // the busy session's calls.
        let (_overseer, crew, d, llm) = overseeing_at(
            dir.path(),
            pool,
            "I'll read its history.",
            "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
             updates = { enabled = false }\nwork = { stall_minutes = 5 }\n\
             wake = { quiet_minutes = 15 }\n",
            &[],
            Timing {
                minute: std::time::Duration::from_millis(300),
                ..FAST
            },
        )
        .await;
        let working = |name: &'static str, prompt: &'static str| {
            let d = d.clone();
            let dir = dir.path().to_path_buf();
            async move {
                let s = new_session(&d, &dir, name).await;
                let url = hook_url(&dir, s.id).await;
                hook(
                    &url,
                    json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
                )
                .await;
                hook(
                    &url,
                    json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}),
                )
                .await;
                (s, url)
            }
        };
        let (stuck, _) = working("Cufflink Migration", "Wait for the step 12 timer.").await;
        let (busy, busy_url) = working("Legacy removal", "Remove the legacy services.").await;
        let (steered, steered_url) = working("Ledger audit", "Audit the ledger.").await;
        hook(
            &steered_url,
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "./audit --all"}}),
        )
        .await;
        // At work from before it is told anything, so it is never quiet past
        // its message.
        let progress = tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_millis(100));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                hook(
                    &busy_url,
                    json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                    "tool_input": {"command": "systemctl stop legacy-worker"}}),
                )
                .await;
            }
        });
        let tell = async |s: uuid::Uuid, message: &str| {
            crew.perform(
                &Action::Nudge {
                    to: Target::Session(s),
                    message: message.into(),
                    reply_to: None,
                },
                crew.by_overseer("Its timer went off.").unwrap(),
            )
            .await
        };
        assert!(tell(stuck.id, "Go ahead: run step 12 now.")
            .await
            .unwrap()
            .starts_with("told Cufflink Migration"));
        tell(busy.id, "Then stop the old workers.").await.unwrap();
        tell(steered.id, "Check the ledger totals.").await.unwrap();
        let row = async |s: uuid::Uuid| {
            d.line_thread(s, None, None)
                .await
                .unwrap()
                .into_iter()
                .rfind(|m| m.from.kind == PartyKind::Manager)
                .unwrap()
        };
        // Sent into its turn, whose next tool call never comes.
        let into_turn = d.line_send_now(row(steered.id).await.id).await.unwrap();
        assert_eq!(
            into_turn.waiting,
            Some(workforce_desk::line::Wait::NextCall)
        );
        let woken = async |s: uuid::Uuid| {
            eventually("the boss woken", async || {
                told_of(&llm, s).await.into_iter().next()
            })
            .await
        };
        let stuck_said = woken(stuck.id).await;
        assert!(
            stuck_said.contains("Go ahead: run step 12 now.")
                && stuck_said.contains("its turn hasn't ended")
                && stuck_said.contains("crew.restart"),
            "{stuck_said}"
        );
        let steered_said = woken(steered.id).await;
        assert!(
            steered_said.contains("with its next tool call, and hasn't made one"),
            "{steered_said}"
        );
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        progress.abort();
        assert!(
            told_of(&llm, busy.id).await.is_empty(),
            "none for the session at work"
        );
        assert_eq!(
            row(busy.id).await.delivery,
            workforce_desk::line::Delivery::Queued,
            "still waiting: left to it only for its progress"
        );
        for s in [stuck.id, steered.id] {
            assert_eq!(told_of(&llm, s).await.len(), 1, "one wake a stall");
            assert!(
                prompted(&llm, &format!("session {s}) has been quiet"))
                    .await
                    .is_empty(),
                "nor a quiet after it"
            );
        }
    })
    .await;
}

/// Each thing the boss was told, in any of its calls, of session `s` not
/// taking its message: one a wake.
async fn told_of(llm: &wiremock::MockServer, s: uuid::Uuid) -> Vec<String> {
    let said = format!("session {s}) hasn't taken your message");
    let told: std::collections::BTreeSet<String> = prompted(llm, &said)
        .await
        .iter()
        .flat_map(|b| {
            b.split(&said)
                .skip(1)
                .filter_map(|rest| rest.split(['"', '\\']).next())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    told.into_iter().collect()
}

/// The boss's model calls whose prompt says `what`.
async fn prompted(llm: &wiremock::MockServer, what: &str) -> Vec<String> {
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
        .filter(|b| b.contains(what))
        .collect()
}

/// A message waiting behind the question a session ended its turn on wakes
/// its boss with why, and the question is still raised as waiting on the
/// person, with its reminders, as any question is.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_behind_a_sessions_question_still_raises_the_question() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "I'll read its history.",
            "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
             updates = { enabled = false }\nwork = { stall_minutes = 5 }\n\
             wake = { waiting_minutes = 5, hold_minutes = 2, answer_after_minutes = 2 }\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "Cufflink Migration").await;
        let url = hook_url(dir.path(), s.id).await;
        hook(
            &url,
            json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        )
        .await;
        hook(&url, json!({"hook_event_name": "UserPromptSubmit", "prompt": "status?"})).await;
        hook(
            &url,
            json!({"hook_event_name": "Stop",
                   "last_assistant_message": "Step 11 is done. Should I run step 12 against production now?"}),
        )
        .await;
        eventually("it asks", async || {
            (d.view(s.id).unwrap().state == SessionState::Asking).then_some(())
        })
        .await;
        crew.perform(
            &Action::Nudge {
                to: Target::Session(s.id),
                message: "Go ahead: run step 12 now.".into(),
                reply_to: None,
            },
            crew.by_overseer("Its timer went off.").unwrap(),
        )
        .await
        .unwrap();
        let woke = eventually("the boss woken", async || {
            told_of(&llm, s.id).await.into_iter().next()
        })
        .await;
        assert!(
            woke.contains("it ended its turn asking the person something")
                && !woke.contains("crew.restart"),
            "{woke}"
        );
        eventually("its question raised", async || {
            prompted(&llm, "has waited on you").await.pop()
        })
        .await;
    })
    .await;
}

/// A message Desk holds on purpose (the person drives the session) wakes
/// no one, however long it waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_held_while_the_person_drives_wakes_no_one() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "I'll read its history.",
            "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
             updates = { enabled = false }\nwork = { stall_minutes = 5 }\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "Cufflink Migration").await;
        let url = hook_url(dir.path(), s.id).await;
        hook(
            &url,
            json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        )
        .await;
        let boss = workforce_desk::crew::Party::manager("desk", &super::super::name_of(&overseer));
        d.take_on(
            s.id,
            &boss,
            workforce_desk::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        hook(
            &url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "I'll take step 12 myself."}),
        )
        .await;
        hook(
            &url,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Ready when you are."}),
        )
        .await;
        let m = d
            .line_send(
                workforce_desk::LineSender::Overseer(
                    crew.by_overseer("Its timer went off.").unwrap(),
                ),
                workforce_desk::line::Send::Tell {
                    to: workforce_desk::line::Target::Session(s.id),
                    text: "Go ahead: run step 12 now.".into(),
                    when: workforce_desk::line::When::Queue,
                },
            )
            .await
            .unwrap();
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert_eq!(
            thread.iter().find(|r| r.id == m.id).unwrap().waiting,
            Some(workforce_desk::line::Wait::PersonDriving)
        );
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(
            prompted(&llm, "hasn't taken your message").await.is_empty(),
            "no one is woken for it"
        );
    })
    .await;
}

/// A message waiting behind a session's request for approval wakes its
/// boss with that, never a restart, and the approval is still raised.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_behind_an_approval_still_raises_the_approval() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, llm) = overseeing(
            dir.path(),
            pool,
            "I'll read its history.",
            "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
             updates = { enabled = false }\nwork = { stall_minutes = 5 }\n\
             wake = { waiting_minutes = 5, hold_minutes = 2, answer_after_minutes = 2 }\n",
            &[],
        )
        .await;
        let s = new_session(&d, dir.path(), "Cufflink Migration").await;
        let url = hook_url(dir.path(), s.id).await;
        hook(
            &url,
            json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()}),
        )
        .await;
        hook(
            &url,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "Run step 12."}),
        )
        .await;
        let request = {
            let url = url.clone();
            tokio::spawn(async move {
                hook(
                    &url,
                    json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash",
                           "tool_input": {"command": "./migrate --step 12 --env production"}}),
                )
                .await
            })
        };
        eventually("it asks for approval", async || {
            d.view(s.id).unwrap().pending.map(|_| ())
        })
        .await;
        crew.perform(
            &Action::Nudge {
                to: Target::Session(s.id),
                message: "Then report the row counts.".into(),
                reply_to: None,
            },
            crew.by_overseer("Its step is next.").unwrap(),
        )
        .await
        .unwrap();
        let woke = eventually("the boss woken", async || {
            told_of(&llm, s.id).await.into_iter().next()
        })
        .await;
        assert!(
            woke.contains("it waits on an approval or a dialog in its terminal")
                && !woke.contains("crew.restart"),
            "{woke}"
        );
        eventually("its approval raised", async || {
            prompted(&llm, "has waited on you").await.pop()
        })
        .await;
        request.abort();
    })
    .await;
}

/// What the `ssh` stand-in says while its build runs on the devbox.
#[derive(Clone, Copy)]
pub(super) enum Says {
    /// rbuild's queue line, once.
    Queued,
    /// Nothing at all.
    Nothing,
}

/// A Claude Code stand-in in `dir`, installed as far as Desk can tell,
/// whose tool shell makes `dir`'s `shell.output` as it starts and runs
/// `ssh devbox ~/bin/rbuild-run w cargo test` (the night of the overnight
/// stall) with an `ssh` that says `says`; each
/// `ssh` notes its pid and its build's in `dir`'s `ssh.pid` for
/// [`builds_stop`].
pub(super) fn building_cli(dir: &Path, says: Says) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pids = dir.join("ssh.pid");
    let runs = match says {
        Says::Queued => "echo 'rbuild: all 3 build slots are busy; waiting for one' >&2\nsleeps",
        Says::Nothing => "sleeps",
    };
    workforce_common::executable::write(
        &bin.join("ssh"),
        format!(
            "#!/bin/sh\nsleeps() {{ sleep 120 & echo $! >> '{p}'; wait; }}\necho $$ >> '{p}'\n{runs}\n",
            p = pids.display()
        ),
    )
    .unwrap();
    let path = dir.join("building-claude");
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$1\" in --version) echo '2.1.300 (Claude Code)'; exit 0;; auth) exit 1;; esac\n\
             printf '%s\\n' \"$@\" > \"{dir}/args-$$\"\n\
             /bin/sh -c ': > \"{dir}/shell.output\"; PATH={bin}:$PATH ssh devbox ~/bin/rbuild-run w cargo test; : /h/.claude/shell-snapshots/snapshot-sh-1.sh' &\n\
             exec sleep 60\n",
            dir = dir.display(),
            bin = bin.display(),
        ),
    )
    .unwrap();
    path
}

/// Ends the builds [`building_cli`]'s sessions ran.
pub(super) fn builds_stop(dir: &Path) {
    std::fs::read_to_string(dir.join("ssh.pid"))
        .unwrap_or_default()
        .lines()
        .for_each(|pid| {
            std::process::Command::new("kill").arg(pid).status().ok();
        });
}

/// Session `s` at work on the tests: started, prompted, its Bash call open
/// in its transcript under `dir`'s `projects`.
pub(super) async fn at_work(dir: &Path, s: uuid::Uuid) -> String {
    let url = hook_url(dir, s).await;
    let transcript = transcript_of(dir, s);
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let since = chrono::Utc::now() - chrono::Duration::minutes(1);
    std::fs::write(&transcript, format!("{}\n", test_call(since, false))).unwrap();
    for body in [
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{s}"),
            "transcript_path": transcript}),
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "Run the tests on the devbox."}),
        json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "~/bin/rbuild /w -- cargo test"}}),
    ] {
        hook(&url, body).await;
    }
    url
}

/// Where session `s`'s transcript is under `dir`.
fn transcript_of(dir: &Path, s: uuid::Uuid) -> std::path::PathBuf {
    dir.join("projects")
        .join("-w")
        .join(format!("cc-{s}.jsonl"))
}

/// Where session `s`'s calls write their output under `dir`.
fn tasks_of(dir: &Path, s: uuid::Uuid) -> std::path::PathBuf {
    dir.join("tasks")
        .join("-w")
        .join(format!("cc-{s}"))
        .join("tasks")
}

/// The transcript record of the Bash call `t1` running the tests, made at
/// `at`, in the `background` or not.
fn test_call(at: chrono::DateTime<chrono::Utc>, background: bool) -> Value {
    json!({"type": "assistant", "uuid": "a1", "timestamp": at,
        "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{
            "type": "tool_use", "id": "t1", "name": "Bash",
            "input": {"command": "~/bin/rbuild /w -- cargo test",
                "run_in_background": background}}]}})
}

/// Appends `text` to the file at `path`.
fn append(path: &Path, text: &str) {
    use std::io::Write as _;
    std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .unwrap();
}

/// Looks inside every session until the boss's model is woken by a line
/// saying `what`: its newest message, not the history it carries.
pub(super) async fn looked_until_woken(d: &Desk, llm: &wiremock::MockServer, what: &str) {
    eventually("the boss woken by what Desk sees", async || {
        d.sight_pass().await;
        (!woken_by(llm, what).await.is_empty()).then_some(())
    })
    .await;
}

/// The line saying `what` that woke each of the boss's turns woken by one:
/// in the message its first model call ends on, past the context Desk
/// gives every turn. The follow-through check, which reads a turn's
/// request back, is no turn of its own.
pub(super) async fn woken_by(llm: &wiremock::MockServer, what: &str) -> Vec<String> {
    let checked = &crate::commitments::LEFT_UNDONE_SYSTEM[..48];
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter(|b| !b.to_string().contains(checked))
        .filter_map(|b| {
            let newest = b["messages"]
                .as_array()?
                .last()
                .filter(|m| m["role"] == "user")?
                .to_string();
            let asked = newest.split("[END SYSTEM CONTEXT]").last()?;
            asked
                .split("\\n")
                .find(|l| l.contains(what))
                .map(str::to_string)
        })
        .collect()
}

/// The first item about session `s` any update posted says who moves.
async fn moved_in_updates(overseer: &AgentService, d: &Desk, s: uuid::Uuid) -> Option<Said> {
    let posted: Vec<String> = overseer
        .sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .map(|s| s.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.desk
                .as_ref()
                .and_then(|x| x.delivery)
                .is_some_and(|k| k == DeliveryKind::Update)
        })
        .map(|m| m.id)
        .collect();
    d.store()
        .extras(&posted)
        .await
        .ok()?
        .into_values()
        .filter_map(|e| e.update)
        .flat_map(|u| u.said)
        .find(|i| {
            i.moves.is_some()
                && i.session
                    .as_ref()
                    .is_some_and(|l| l.session_id == s.to_string())
        })
}

/// Act, a stall half a second and quiet as long.
const SIGHTED: &str = "[oversight]\nenabled = true\nlevel = \"act\"\nact = { nudge = true }\n\
                       work = { stall_minutes = 5 }\nwake = { quiet_minutes = 5 }\n";

/// The tools the boss's model called, by name, in any of its calls.
async fn boss_called(llm: &wiremock::MockServer) -> std::collections::BTreeSet<String> {
    llm.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .flat_map(|b| {
            b["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["tool_calls"].as_array().cloned().unwrap_or_default())
                .filter_map(|c| c["function"]["name"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Has the boss, when told to look inside session `s`, do so: mounted
/// before it is told.
pub(super) async fn looks_inside_when_told(llm: &wiremock::MockServer, s: uuid::Uuid) {
    calls_tool_once(
        llm,
        "Look inside (crew.inside)",
        "crew_inside",
        json!({"session_id": s.to_string()}),
    )
    .await;
}

/// What Desk saw was enough: the boss, scripted to look inside session `s`
/// when told ([`looks_inside_when_told`]), was handed what Desk sees
/// inside it, fenced, never asked it, and nothing put Desk's status
/// question on its line.
pub(super) async fn looked_inside_never_asked(llm: &wiremock::MockServer, d: &Desk, s: uuid::Uuid) {
    eventually("what Desk sees inside it handed to the boss", async || {
        let requests = llm.received_requests().await.unwrap_or_default();
        requests
            .iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .any(|b| {
                b["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|m| m["role"] == "tool")
                    .filter_map(|m| m["content"].as_str())
                    .any(|c| {
                        c.contains("what Desk sees inside the session") && c.contains("Reads as: ")
                    })
            })
            .then_some(())
    })
    .await;
    let called = boss_called(llm).await;
    assert!(!called.contains("crew_ask_session"), "{called:?}");
    let asked: Vec<String> = sent(d, s)
        .await
        .into_iter()
        .filter(|m| m.starts_with(super::super::actions::STATUS_QUESTION))
        .collect();
    assert!(asked.is_empty(), "{asked:?}");
}

/// Where the overnight session waited: on its terminal with rbuild's queue
/// line in its call's output and on its screen, in the background once its
/// turn ended with the line in its shell's output, or on its terminal with
/// nothing printed.
#[derive(Clone, Copy)]
pub(super) enum Shape {
    AtItsTerminal,
    InTheBackground,
    Silent,
}

impl Shape {
    /// What its `ssh` says.
    pub(super) fn says(self) -> Says {
        match self {
            Shape::AtItsTerminal => Says::Queued,
            Shape::InTheBackground | Shape::Silent => Says::Nothing,
        }
    }

    /// How its stall is said.
    pub(super) fn stall(self) -> &'static str {
        match self {
            Shape::AtItsTerminal | Shape::InTheBackground => "for a build slot",
            Shape::Silent => "its ssh command may still run on devbox",
        }
    }
}

/// Session `s` at work on the tests ([`at_work`]) as `shape` has it: its
/// call printing rbuild's queue line once Desk has looked at it, or in the
/// background, its turn ended on starting them, the line printed in its
/// shell's output; silent, nothing printed.
pub(super) async fn at_work_as(d: &Desk, base: &Path, s: uuid::Uuid, shape: Shape) {
    let url = at_work(base, s).await;
    let tasks = tasks_of(base, s);
    std::fs::create_dir_all(&tasks).unwrap();
    let output = match shape {
        Shape::Silent => return,
        Shape::AtItsTerminal => tasks.join("c1.output"),
        Shape::InTheBackground => {
            let transcript = transcript_of(base, s);
            let lines = [
                test_call(chrono::Utc::now(), true),
                json!({"type": "user", "uuid": "u1", "timestamp": chrono::Utc::now(),
                    "message": {"role": "user", "content": [{"type": "tool_result",
                    "tool_use_id": "t1", "content": "Command running in background with ID: b1"}]}}),
                json!({"type": "assistant", "uuid": "a2", "timestamp": chrono::Utc::now(),
                    "message": {"role": "assistant", "content": [{"type": "text",
                    "text": "The tests run in the background."}]}}),
            ];
            std::fs::write(
                &transcript,
                lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
            )
            .unwrap();
            hook(
                &url,
                json!({"hook_event_name": "Stop", "transcript_path": transcript,
                    "last_assistant_message": "The tests run in the background.",
                    "background_tasks": [{"id": "b1", "type": "shell", "status": "running",
                        "command": "~/bin/rbuild /w -- cargo test"}]}),
            )
            .await;
            eventually("its turn done, its tests in the background", async || {
                d.view(s)
                    .ok()
                    .filter(|v| v.state == SessionState::Done && v.waiting_on() == 1)
            })
            .await;
            // Claude Code makes a background shell's output file as it
            // starts the shell: the stand-in's, born with its shell.
            let born = base.join("shell.output");
            eventually("its shell started", async || born.exists().then_some(())).await;
            let output = tasks.join("b1.output");
            std::fs::hard_link(&born, &output).unwrap();
            output
        }
    };
    append(&output, "   Compiling workforce-hub v0.1.0\n");
    d.sight_pass().await;
    append(
        &output,
        "rbuild: all 3 build slots are busy; waiting for one\n",
    );
}

/// The overnight stall of 21 Nov, as `shape`: a session waiting hours on
/// a devbox build slot is seen waiting on the overview, its boss is told
/// once to look inside and move it, and its stall in an update is the
/// queue's, looked at again, never "working on it now".
async fn a_queued_build_is_seen_said_once_and_looked_at_again(shape: Shape) {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = sighted_desk(pool, &base, building_cli(&base, shape.says())).await;
        let (overseer, crew, d, llm) = overseeing_on(&base, d, "ok", SIGHTED, &[], FAST).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, &base, "workforce tests").await;
        looks_inside_when_told(&llm, s.id).await;
        at_work_as(&d, &base, s.id, shape).await;
        looked_until_woken(&d, &llm, "for a build slot. Look inside (crew.inside)").await;
        let v = d.view(s.id).unwrap();
        let g = d.glance(&v);
        assert!(g.settled, "its samples settled");
        let open = matches!(shape, Shape::AtItsTerminal).then(|| "t1".to_string());
        assert_eq!(
            g.open_call.map(|c| c.id),
            open,
            "its open call, read from its transcript"
        );
        assert_eq!(v.waits.unwrap().words, "waiting for a build slot");
        let overview = overseer
            .tools
            .get("crew.overview")
            .unwrap()
            .execute(json!({}))
            .await
            .unwrap()
            .output
            .to_string();
        assert!(
            overview.contains("waiting for a build slot, "),
            "{overview}"
        );

        account(
            &d,
            s.id,
            "Run the workforce tests",
            &["The test run is blocked, waiting for a build slot on the devbox."],
            None,
        )
        .await;
        let item = eventually("its stall in an update", async || {
            moved_in_updates(&overseer, &d, s.id).await
        })
        .await;
        let Some(Mover::Outside { on, .. }) = item.moves.clone() else {
            panic!("outside: {item:?}");
        };
        assert!(on.starts_with("a build slot (waited "), "{on}");
        assert!(!item.body.contains("working on it now"), "{item:?}");

        for _ in 0..5 {
            d.sight_pass().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let woke = woken_by(&llm, "for a build slot. Look inside (crew.inside)").await;
        assert_eq!(woke.len(), 1, "said once: {woke:?}");
        looked_inside_never_asked(&llm, &d, s.id).await;
        builds_stop(&base);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_queued_at_its_terminal_is_seen_said_once_and_looked_at_again() {
    a_queued_build_is_seen_said_once_and_looked_at_again(Shape::AtItsTerminal).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_queued_in_the_background_is_seen_said_once_and_looked_at_again() {
    a_queued_build_is_seen_said_once_and_looked_at_again(Shape::InTheBackground).await;
}

/// The overnight session gone silent: nothing moves under its ssh build,
/// so its boss is told once that nothing has moved and to look whether it
/// still works on the devbox, never to move it, and its stall in an update
/// is its session's, at work.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_ssh_build_is_said_once_as_nothing_moving_and_only_looked_at() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = sighted_desk(pool, &base, building_cli(&base, Shape::Silent.says())).await;
        let (overseer, crew, d, llm) = overseeing_on(&base, d, "ok", SIGHTED, &[], FAST).await;
        crew.set_update_writer(Arc::new(Down));
        crew.look_at_updates().await;
        let s = new_session(&d, &base, "workforce tests").await;
        looks_inside_when_told(&llm, s.id).await;
        at_work_as(&d, &base, s.id, Shape::Silent).await;
        let look = format!(
            "{}. Look inside (crew.inside) to see whether it still works there.",
            Shape::Silent.stall()
        );
        looked_until_woken(&d, &llm, &look).await;
        for _ in 0..5 {
            d.sight_pass().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let woke = woken_by(&llm, &look).await;
        assert_eq!(woke.len(), 1, "said once: {woke:?}");
        assert!(woke[0].contains("nothing has moved for "), "{woke:?}");
        let moved = woken_by(&llm, "free what it waits on").await;
        assert!(moved.is_empty(), "{moved:?}");
        looked_inside_never_asked(&llm, &d, s.id).await;

        account(
            &d,
            s.id,
            "Run the workforce tests",
            &["The test run is blocked on the devbox build."],
            None,
        )
        .await;
        let item = eventually("its stall in an update", async || {
            moved_in_updates(&overseer, &d, s.id).await
        })
        .await;
        let Some(Mover::Boss { doing }) = item.moves.clone() else {
            panic!("the boss's: {item:?}");
        };
        assert!(doing.starts_with("I have its session"), "at work: {doing}");
        builds_stop(&base);
    })
    .await;
}

/// [`FAST`] with a longer minute: the build's two looks apart, one that
/// finds it grown and one that finds it as it was, stay well inside the
/// quiet and stall spans (five of them) however slow a loaded machine runs
/// a look, so only a look that wrongly says a stall can fail the test.
const STEADY: Timing = Timing {
    minute: Duration::from_millis(400),
    ..FAST
};

/// A build that keeps printing is never a stall, however long it runs and
/// whatever else says it waits: rbuild's queue line on its screen and a
/// sub-agent's output waiting on a reviewer. Its quiet is said with what
/// Desk sees, and nothing more.
#[tokio::test(flavor = "multi_thread")]
async fn a_build_that_keeps_printing_is_never_said_stalled_whatever_else_says_it_waits() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = sighted_desk(pool, &base, building_cli(&base, Says::Queued)).await;
        let (_overseer, _crew, d, llm) = overseeing_on(&base, d, "ok", SIGHTED, &[], STEADY).await;
        let s = new_session(&d, &base, "workforce tests").await;
        at_work(&base, s.id).await;
        let tasks = tasks_of(&base, s.id);
        std::fs::create_dir_all(&tasks).unwrap();
        let reviewer = base.join("agent-review.output");
        append(&reviewer, "started\n");
        std::os::unix::fs::symlink(&reviewer, tasks.join("a1.output")).unwrap();
        let output = tasks.join("c1.output");
        append(&output, "   Compiling workforce-hub v0.1.0\n");
        d.sight_pass().await;
        append(&reviewer, "waiting for the reviewer's approval\n");
        // It prints before every other one of Desk's looks: what Desk reads
        // of it has grown since the look before last, and the look between
        // finds it as it was.
        let look = std::sync::atomic::AtomicU32::new(0);
        let printed = async || {
            let n = look.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n.is_multiple_of(2) {
                append(&output, &format!("test step {} ... ok\n", n / 2));
            }
            d.sight_pass().await;
        };
        eventually("the boss woken by what Desk sees", async || {
            printed().await;
            (!woken_by(&llm, "— what Desk sees: ").await.is_empty()).then_some(())
        })
        .await;
        // Long enough that a stall, were it one, would have been said: past
        // the stall threshold and the quiet one, by half again.
        let until = tokio::time::Instant::now() + STEADY.minute * 5 * 3 / 2;
        while tokio::time::Instant::now() < until {
            printed().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let stalled = woken_by(&llm, "Look inside (crew.inside)").await;
        assert!(stalled.is_empty(), "{stalled:?}");
        let quiet = woken_by(&llm, "— what Desk sees: ").await;
        assert_eq!(quiet.len(), 1, "once a quiet spell: {quiet:?}");
        builds_stop(&base);
    })
    .await;
}

/// A session held at its CLI's own dialog before it starts waits on the
/// person alone: never a stall, so nothing flags or nudges it.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_held_at_its_clis_own_dialog_is_never_a_stall() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let cli = base.join("trusting-claude");
        workforce_common::executable::write(
            &cli,
            "#!/bin/sh\n\
             printf 'Trust this repository?\\r\\n\\r\\n\\342\\235\\257 1. Yes, I trust this repository\\r\\n  2. No, exit\\r\\n'\n\
             exec sleep 600\n",
        )
        .unwrap();
        let d = desk_on(pool, options(&base, cli.clone(), cli), Default::default()).await;
        let (overseer, crew, d, _llm) = overseeing_on(&base, d, "ok", ACT, &[], FAST).await;
        let s = new_session(&d, &base, "infra fix").await;
        let v = eventually("it waits on its dialog", async || {
            d.view(s.id).ok().filter(|_| d.waits_on_dialog(s.id))
        })
        .await;
        let (_, o) = crew.overseer_named(overseer.agent_id.as_str()).unwrap();
        assert!(crew.stall_kept(&v, &o).is_none());
        let (_, stall) = crew.seen_inside(&s.id.to_string(), &o).unwrap();
        assert!(stall.is_none());
    })
    .await;
}
