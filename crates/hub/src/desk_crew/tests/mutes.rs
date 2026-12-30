//! What the person muted reaches them by nothing (DW-1303): a muted
//! session's questions wait, its boss is told, and once the mute is over
//! each is put to them once, with no popups all at once.

use super::*;
use workforce_desk::mutes::{MuteFor, MuteOf};
use workforce_desk::open_item::OpenItem;

const ACT: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n";
const WATCH: &str = "[oversight]\nenabled = true\nlevel = \"watch\"\n";

async fn notices() -> Arc<dyn crate::notices::NoticeStore> {
    crate::notices::install(&Default::default()).await.unwrap()
}

/// How many popups are up of the items `ids`.
async fn popups(ids: &[uuid::Uuid]) -> usize {
    notices()
        .await
        .open_items(PERSON)
        .await
        .unwrap()
        .iter()
        .filter(|(_, item)| ids.contains(item))
        .count()
}

/// Session `s` asks the person `text`, by way of its boss who can't decide
/// it: the item it is, its card seen to.
async fn given(crew: &Arc<CrewHub>, d: &Desk, s: uuid::Uuid, text: &str) -> OpenItem {
    let asked = d
        .line_call(
            s,
            "ask",
            &json!({"to": "desk", "text": text, "wait_seconds": 60}),
            Some(std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap();
    let ask: uuid::Uuid = serde_json::from_value(asked["id"].clone()).unwrap();
    let why = "It can't be undone.";
    crew.escalate(ask, &By::manager("desk", "Desk", why), why, vec![], None)
        .await
        .unwrap();
    eventually("its item", async || {
        d.store().item_of_line(ask).await.unwrap()
    })
    .await
}

async fn mute(d: &Desk, s: uuid::Uuid, how: MuteFor) {
    d.mute(MuteOf::Session(s), how).await.unwrap();
}

/// The cards held now, due: as a minute later finds them. One the crew's
/// own look is posting is left to it, and waited for: put off under it, it
/// would be posted twice.
async fn a_minute_on(crew: &Arc<CrewHub>, d: &Desk) {
    let store = d.store();
    for card in store.cards_held("desk").await.unwrap() {
        eventually("the card free, or gone", async || {
            if store.card_take(card.id).await.unwrap() {
                let due = chrono::Utc::now() - chrono::Duration::seconds(1);
                store.card_put_off(card.id, due).await.unwrap();
                return Some(());
            }
            let held = store.cards_held("desk").await.unwrap();
            held.iter().all(|c| c.id != card.id).then_some(())
        })
        .await;
    }
    crew.post_due_cards().await;
}

fn cards(overseer: &AgentService) -> usize {
    super::items::dm_posts(overseer, "acme-web asks:").len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_muted_sessions_questions_wait_and_come_once_with_no_popups_when_it_is_over() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;

        let mut ids = Vec::new();
        for q in [
            "May I erase the staging records?",
            "May I rotate the preview keys?",
            "May I archive the old invoices?",
        ] {
            ids.push(given(&crew, &d, s.id, q).await.id);
        }
        eventually("every card held", async || {
            (d.store().cards_held("desk").await.unwrap().len() == 3).then_some(())
        })
        .await;
        crew.look_at_items().await;
        a_minute_on(&crew, &d).await;
        assert_eq!(cards(&overseer), 0, "nothing of it is put to them");
        assert_eq!(popups(&ids).await, 0);
        assert_eq!(
            d.store().cards_held("desk").await.unwrap().len(),
            3,
            "kept, none dropped"
        );
        assert!(crew.needs_listed().await.unwrap().is_empty());

        mute(&d, s.id, MuteFor::Off).await;
        a_minute_on(&crew, &d).await;
        a_minute_on(&crew, &d).await;
        assert_eq!(cards(&overseer), 3, "each once");
        assert!(
            super::items::dm_posts(&overseer, "acme-web asks:")
                .iter()
                .all(|m| {
                    let mark = m.desk.as_ref().unwrap();
                    mark.notify == Some(false) && mark.said.as_deref() == Some("muted")
                }),
            "and none of them notifies"
        );
        assert_eq!(popups(&ids).await, 0, "and never popping up all at once");
        assert_eq!(crew.needs_listed().await.unwrap().len(), 3);

        // What it asks from here on pops up as ever.
        let after = given(&crew, &d, s.id, "May I drop the unused index?").await;
        eventually("its popup", async || {
            (popups(&[after.id]).await == 1).then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn muting_a_session_takes_down_what_it_had_up_and_leaves_the_others() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let loud = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        let up = given(&crew, &d, loud.id, "May I erase the staging records?").await;
        let kept = given(&crew, &d, other.id, "May I raise the API's rate limit?").await;
        eventually("both popups", async || {
            (popups(&[up.id, kept.id]).await == 2).then_some(())
        })
        .await;

        mute(&d, loud.id, MuteFor::Hour).await;
        crew.needs_moved().await;
        assert_eq!(popups(&[up.id]).await, 0);
        assert_eq!(popups(&[kept.id]).await, 1);
        let listed = crew.needs_listed().await.unwrap();
        assert_eq!(
            listed.iter().map(|n| n.id).collect::<Vec<_>>(),
            [kept.id],
            "listed again once it is over"
        );

        // Due a nudge while muted: none comes, and none is spent.
        let due = chrono::Utc::now() - chrono::Duration::minutes(1);
        d.store()
            .item_nudge_planned(up.id, up.nudges, due)
            .await
            .unwrap();
        crew.look_at_items().await;
        let now = d.store().open_item(up.id).await.unwrap().unwrap();
        assert_eq!(now.nudges, up.nudges);
        assert_eq!(popups(&[up.id]).await, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_is_told_what_is_muted_and_what_it_asks_of_it_is_held() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let tool = |name: &str| {
            super::super::tools::CrewTool::for_level(&crew, "desk", &Default::default(), false)
                .into_iter()
                .find(|t| workforce_agent::tools::Tool::name(t) == name)
                .unwrap()
        };
        let seen = async || {
            workforce_agent::tools::Tool::execute(&tool("crew.overview"), json!({}))
                .await
                .unwrap()
                .output
                .to_string()
        };
        assert!(seen().await.contains("Nothing of theirs is muted"));
        mute(&d, s.id, MuteFor::Always).await;
        let told = seen().await;
        assert!(told.contains("Muted now: acme-web"), "{told}");
        assert!(told.contains("until they turn it back on"), "{told}");

        let asked = workforce_agent::tools::Tool::execute(
            &tool(super::super::items::ASK),
            json!({
                "text": "May acme-web erase the staging records?",
                "session_id": s.id,
                "options": ["Yes", "No"],
            }),
        )
        .await
        .unwrap();
        let said = asked.output.to_string();
        assert!(said.contains(super::super::mutes::HELD), "{said}");
        let open = d.store().items_not_closed(Some("desk")).await.unwrap();
        assert_eq!(open.len(), 1, "kept, not refused");
        let question = "May acme-web erase the staging records?";
        a_minute_on(&crew, &d).await;
        assert!(marked(&overseer, question).is_empty(), "not said yet");

        mute(&d, s.id, MuteFor::Off).await;
        a_minute_on(&crew, &d).await;
        a_minute_on(&crew, &d).await;
        assert_eq!(marked(&overseer, question), silent(), "once, silently");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_mutes_a_session_or_its_project_only_on_the_persons_word() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let (_, oversight) = crew.overseer_service().unwrap();
        let b = super::super::tools::Bound {
            seen: crew.desk.seen_by(&oversight.scope),
            service: Arc::clone(&overseer),
            oversight,
            turn: workforce_desk::crew::Turn::Main,
        };
        let ask = json!({ "session_id": s.id, "for": "tomorrow" });
        let refused = crew.mute_tool(&b, &ask).await.unwrap_err();
        assert!(refused.contains("Only the person"), "{refused}");
        assert!(d.muted(s.id).is_none());

        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crew.person_turns
            .lock()
            .insert(dm.id.clone(), "mute acme-web until tomorrow".into());
        let as_asked = |input: Value| {
            workforce_agent::runner::CURRENT_SESSION_ID.scope(dm.id.clone(), {
                let (crew, b) = (&crew, &b);
                async move { crew.mute_tool(b, &input).await }
            })
        };
        let changed = as_asked(ask).await.unwrap();
        assert!(changed.as_str().unwrap().starts_with("Changed."));
        assert!(d.muted(s.id).unwrap().until.is_some());

        as_asked(json!({ "session_id": s.id, "for": "off" }))
            .await
            .unwrap();
        assert!(d.muted(s.id).is_none());
        as_asked(json!({ "session_id": s.id, "project": true, "for": "always" }))
            .await
            .unwrap();
        assert_eq!(
            d.muted(s.id).unwrap().by,
            workforce_desk::mutes::MutedBy::Project
        );
        crew.person_turns.lock().remove(&dm.id);
    })
    .await;
}

/// What an agent sends of a muted session is kept in History alone: no
/// popup, nothing read aloud and no Slack copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_that_opens_a_muted_session_stays_in_history() {
    use crate::notices::send::{ride, Sending};
    use workforce_core::desk::{Importance, NoticeOpen};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let store = notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, _crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let muted = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        mute(&d, muted.id, MuteFor::Hour).await;
        let shows = async |s: uuid::Uuid| {
            let sending = Sending {
                title: format!("{s} is done"),
                body: String::new(),
                open: Some(NoticeOpen::Session(s.to_string())),
                importance: Importance::Important,
                key: None,
                exempt: true,
                item: None,
            };
            ride(
                Arc::clone(&store),
                &overseer,
                PERSON,
                sending,
                chrono::Utc::now(),
            )
            .await
            .unwrap()
            .is_some()
        };
        assert!(!shows(muted.id).await);
        assert!(shows(other.id).await);
    })
    .await;
}

/// How the rows of the person's DM with `overseer` that say `text` are
/// marked: whether each notifies, and what it is said to be.
fn marked(overseer: &AgentService, text: &str) -> Vec<(Option<bool>, Option<String>)> {
    let sessions = &overseer.sessions;
    sessions
        .find(DESK_CHANNEL, PERSON)
        .unwrap()
        .and_then(|head| sessions.get(&head.id).unwrap())
        .map(|dm| dm.messages)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.content.contains(text))
        .map(|m| {
            let mark = m.desk.unwrap_or_default();
            (mark.notify, mark.said)
        })
        .collect()
}

/// How a row there only to read is marked.
fn silent() -> Vec<(Option<bool>, Option<String>)> {
    vec![(Some(false), Some("muted".into()))]
}

/// What `crew`'s boss says of session `s`, named `name`, by each way it
/// says something of a session by itself: the words of each.
async fn says_of(crew: &CrewHub, s: uuid::Uuid, name: &str) -> [String; 3] {
    use super::super::left::Left;
    use workforce_desk::update_cadence::Saying;
    let ask = format!("may {name} erase the staging records?");
    let left = Left::Asks {
        session: name.into(),
        ask: ask.clone(),
    };
    crew.leave("desk", Some(s), left).await;
    let turn = format!("{name} finished its turn: which way next?");
    crew.tell_dm("desk", Some(s), &turn, Saying::NeedsYou).await;
    let mut d = workforce_desk::decision::BossDecision::new(
        "desk",
        workforce_desk::decision::Need::Question,
        &format!("answered {name}'s question"),
        "Because.",
        workforce_desk::decision::How::Own,
    );
    d.session = Some(s);
    crew.post_decision(&d).await;
    [ask, turn, format!("{name}'s question")]
}

/// What a classic boss says in its DM of a muted session is there to read,
/// and neither notifies nor is read aloud; of any other it says as ever.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_classic_boss_says_of_a_muted_session_is_only_there_to_read() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let muted = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        mute(&d, muted.id, MuteFor::Always).await;
        for text in says_of(&crew, muted.id, "acme-web").await {
            assert_eq!(marked(&overseer, &text), silent(), "{text}");
        }
        for text in says_of(&crew, other.id, "acme-api").await {
            assert_eq!(marked(&overseer, &text), [(None, None)], "{text}");
        }
    })
    .await;
}

/// A conversation boss says it as silently, whatever the person's settings
/// do with what needs them: held for a roundup, that roundup would pop up.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_conversation_boss_says_of_a_muted_session_is_silent_and_never_held() {
    use super::conversing::{conversing, with_stores, Boss};
    for needs_you in ["right_away", "roundup"] {
        with_stores(|pool, store| async move {
            let dir = tempfile::tempdir().unwrap();
            let oversight = format!(
                "{}updates = {{ needs_you = \"{needs_you}\", quiet_hours = \"\", needs_you_roundup = \"\" }}\n",
                conversing("act", "nudge = true")
            );
            let b = Boss::new(dir.path(), pool, store, &oversight).await;
            b.open_dm();
            let muted = new_session(&b.d, dir.path(), "acme-web").await;
            let other = new_session(&b.d, dir.path(), "acme-api").await;
            mute(&b.d, muted.id, MuteFor::Always).await;
            for text in says_of(&b.crew, muted.id, "acme-web").await {
                assert_eq!(marked(&b.overseer, &text), silent(), "{needs_you}: {text}");
            }
            assert!(
                b.store.held(b.conversation).await.unwrap().is_empty(),
                "{needs_you}: nothing waits for a roundup"
            );
            let [ask, ..] = says_of(&b.crew, other.id, "acme-api").await;
            let held = b.store.held(b.conversation).await.unwrap();
            match needs_you {
                "roundup" => {
                    assert!(marked(&b.overseer, &ask).is_empty());
                    assert!(held.iter().any(|h| h.text.contains(&ask)), "{held:?}");
                }
                _ => assert_eq!(
                    marked(&b.overseer, &ask),
                    [(Some(true), Some("needs_you".into()))]
                ),
            }
        })
        .await;
    }
}

/// A card proposing something of a muted session is put in the DM once,
/// silently, with its buttons, whatever the settings hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_about_a_muted_session_is_put_there_silently_and_never_held() {
    use super::conversing::{conversing, with_stores, Boss};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let oversight = format!(
            "{}updates = {{ needs_you = \"roundup\", quiet_hours = \"\", needs_you_roundup = \"\" }}\n",
            conversing("suggest", "nudge = true")
        );
        let b = Boss::new(dir.path(), pool, store, &oversight).await;
        b.open_dm();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        mute(&b.d, s.id, MuteFor::Always).await;
        let input = json!({ "session_id": s.id, "message": "Run the tests.", "reason": "The ticket says so." });
        let action = super::super::actions::Action::parse("crew.nudge", &input).unwrap();
        let by = b.crew.by_boss(&b.overseer, "The ticket says so.");
        let card = b
            .crew
            .suggest("crew.nudge", &input, &action, &by)
            .await
            .unwrap();
        let rows = b.rows_carrying(&card.id).await;
        assert_eq!(rows.len(), 1);
        let mark = rows[0].desk.as_ref().unwrap();
        assert_eq!(
            (mark.notify, mark.said.as_deref()),
            (Some(false), Some("muted"))
        );
        assert!(b.store.held(b.conversation).await.unwrap().is_empty());
    })
    .await;
}

/// A classic boss woken by a muted session's news alone works off its DM:
/// what it answers is posted nowhere. Woken by another's it says it there.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_woken_by_a_muted_session_alone_says_nothing_in_the_chat() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let act = format!("{ACT}updates = {{ enabled = false }}\n");
        let said = "The import stopped halfway.";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, said, &act, &[]).await;
        let muted = new_session(&d, dir.path(), "acme-web").await;
        let other = new_session(&d, dir.path(), "acme-api").await;
        mute(&d, muted.id, MuteFor::Always).await;
        overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        for (s, posts) in [(muted.id, 0), (other.id, 1)] {
            let (service, o) = crew.overseer_named("desk").unwrap();
            let news = crew.news_about(
                "desk",
                s,
                format!("import:{s}"),
                "Its import stopped.".into(),
            );
            assert!(crew.wake(service, o, vec![news]).await, "its turn ran");
            assert_eq!(marked(&overseer, said).len(), posts);
        }
    })
    .await;
}

/// The boss's "wait" to a muted session answers nothing: the question it
/// gave the person stays theirs, past its session's call too, and comes to
/// them once the mute is over, to answer. A real answer still settles one.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_from_the_boss_doesnt_lose_a_muted_sessions_question() {
    use workforce_desk::line::Asked;
    use workforce_desk::open_item::OpenState;
    use workforce_desk::LineSender;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;
        let boss = || LineSender::Overseer(By::manager("desk", "Desk", "They are out."));
        let is = async |id: uuid::Uuid| d.store().open_item(id).await.unwrap().unwrap().state;

        let kept = given(&crew, &d, s.id, "May I erase the staging records?").await;
        let ask = kept.line_message.unwrap();
        let wait = "Wait until they are back.";
        d.line_answer(ask, boss(), wait.into()).await.unwrap();
        let line = d.line_thread(s.id, None, None).await.unwrap();
        assert!(
            line.iter().any(|m| m.text.contains(wait)),
            "it is told to wait"
        );
        let asked = async || d.store().line_message(ask).await.unwrap().unwrap().asked;
        assert_eq!(asked().await, Some(Asked::Escalated), "and still asks");
        crew.look_at_items().await;
        assert_eq!(is(kept.id).await, OpenState::Open);

        // Its call gives up on an answer, and the boss says it again.
        d.store().line_went_ahead(ask, true).await.unwrap();
        d.line_answer(ask, boss(), "Not yet.".into()).await.unwrap();
        assert_eq!(asked().await, Some(Asked::Lapsed));
        crew.look_at_items().await;
        assert_eq!(is(kept.id).await, OpenState::Open);

        let settled = given(&crew, &d, s.id, "May I archive the old invoices?").await;
        d.line_answer(
            settled.line_message.unwrap(),
            boss(),
            "Yes, archive them.".into(),
        )
        .await
        .unwrap();
        assert_eq!(is(settled.id).await, OpenState::Closed);

        mute(&d, s.id, MuteFor::Off).await;
        a_minute_on(&crew, &d).await;
        crew.look_at_items().await;
        a_minute_on(&crew, &d).await;
        assert_eq!(cards(&overseer), 1, "the one still asked, once");
        assert_eq!(popups(&[kept.id]).await, 0);
        crew.answer_item(kept.id, "Yes").await.unwrap();
        assert_eq!(is(kept.id).await, OpenState::Closed);
        assert_eq!(asked().await, Some(Asked::Answered));
    })
    .await;
}

/// A call still waiting on a muted session's question takes its boss's
/// words at once, a wait or an answer taken for one, and isn't told to go
/// on by itself; the question stays the person's.
#[tokio::test(flavor = "multi_thread")]
async fn a_muted_sessions_waiting_call_gets_its_bosss_words_at_once() {
    use workforce_desk::line::Asked;
    use workforce_desk::open_item::OpenState;
    use workforce_desk::LineSender;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;
        let hold = "Hold until the person decides.";
        for (question, words) in [
            ("May I erase the staging records?", hold),
            ("May I drop the old invoices?", "Not now, keep the records."),
        ] {
            let item = given(&crew, &d, s.id, question).await;
            let ask = item.line_message.unwrap();
            let call = {
                let (d, id) = (d.clone(), s.id);
                let step = std::time::Duration::from_secs(50);
                tokio::spawn(async move { d.line_await(id, ask, step).await })
            };
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(!call.is_finished(), "it waits");
            let boss = LineSender::Overseer(By::manager("desk", "Desk", "They are out."));
            d.line_answer(ask, boss, words.into()).await.unwrap();
            let got = tokio::time::timeout(std::time::Duration::from_secs(10), call)
                .await
                .expect("at once, not as its wait runs out")
                .unwrap()
                .unwrap();
            let answer = got["answer"].as_str().unwrap_or_default();
            assert!(answer.contains(words), "{got}");
            let asked = d.store().line_message(ask).await.unwrap().unwrap().asked;
            assert_eq!(asked, Some(Asked::Escalated), "{words}");
            crew.look_at_items().await;
            let now = d.store().open_item(item.id).await.unwrap().unwrap();
            assert_eq!(now.state, OpenState::Open, "{words}");
        }
    })
    .await;
}

/// So for what a muted session stopped on with no question on its line:
/// told to wait, it waits on the person still.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_from_the_boss_leaves_a_muted_sessions_silent_wait_open() {
    use super::super::actions::{Action, Target};
    use workforce_desk::open_item::{ClosedBy, OpenState};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let act = format!("{ACT}act = {{ nudge = true }}\nupdates = {{ enabled = false }}\n");
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", &act, &[]).await;
        let (s, _) = super::silent_waits::stopped(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;
        let report = "Which way?\n(a) Upgrade staging.\n(b) Pin the drill.\nI need your decision.";
        d.line_call(s.id, "tell", &json!({"to": "desk", "text": report}), None)
            .await
            .unwrap();
        let wait = eventually("the wait given to the person", async || {
            let open = d.store().items_not_closed(Some("desk")).await.unwrap();
            open.into_iter()
                .find(|i| i.dedupe_key.starts_with("waiting:"))
        })
        .await;
        let says = async |text: &str| {
            let nudge = Action::Nudge {
                to: Target::Session(s.id),
                message: text.into(),
                reply_to: None,
            };
            let by = crew.by_overseer("They are out.").unwrap();
            crew.perform(&nudge, by).await.unwrap();
            let line = d.line_thread(s.id, None, None).await.unwrap();
            let sent = line.into_iter().rfind(|m| m.text.contains(text)).unwrap();
            let _ = d.store().line_went_in(sent.id).await;
        };
        says("Wait until they are back.").await;
        assert_eq!(crew.waiting_past(&wait).await, None, "it waits still");
        crew.look_at_items().await;
        let now = d.store().open_item(wait.id).await.unwrap().unwrap();
        assert_eq!(now.state, OpenState::Open);

        says("Go with (b): pin it.").await;
        let by = crew.waiting_past(&wait).await.map(|(by, _)| by);
        assert_eq!(by, Some(ClosedBy::Boss), "an answer settles it");
    })
    .await;
}

/// Whatever the person's settings hold for a roundup, a muted session's
/// question comes on its own when the mute is over, silently: in a roundup
/// it would pop up.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_bosss_held_question_comes_silently_and_not_in_a_roundup() {
    use super::conversing::{conversing, with_stores, Boss};
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let oversight = format!(
            "{}updates = {{ needs_you = \"roundup\", quiet_hours = \"\", needs_you_roundup = \"\" }}\n",
            conversing("act", "nudge = true")
        );
        let b = Boss::new(dir.path(), pool, store, &oversight).await;
        b.open_dm();
        let s = new_session(&b.d, dir.path(), "acme-web").await;
        mute(&b.d, s.id, MuteFor::Always).await;
        let text = "May acme-web erase the staging records?";
        let ask = json!({ "text": text, "session_id": s.id, "kind": "ask", "options": ["Yes", "No"] });
        let said = b.call("crew.ask_person", ask).await.unwrap().to_string();
        assert!(said.contains("held, not lost"), "{said}");
        a_minute_on(&b.crew, &b.d).await;
        assert!(marked(&b.overseer, text).is_empty());

        // A look that moves what is held to the roundup leaves it be.
        for card in b.d.store().cards_held("desk").await.unwrap() {
            let far = chrono::Utc::now() + chrono::Duration::hours(6);
            b.d.store().card_put_off(card.id, far).await.unwrap();
        }
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let bosses = b.crew.bosses().unwrap();
        b.crew.move_held_cards(bosses, &c).await;
        assert!(b.store.held(b.conversation).await.unwrap().is_empty());

        mute(&b.d, s.id, MuteFor::Off).await;
        a_minute_on(&b.crew, &b.d).await;
        a_minute_on(&b.crew, &b.d).await;
        assert_eq!(marked(&b.overseer, text), silent(), "once, silently");
        assert!(b.store.held(b.conversation).await.unwrap().is_empty());
    })
    .await;
}

/// Nothing a session did while it was muted is in its boss's update,
/// catch-up or roundup, during the mute or in the first after it, nor
/// brings one; what it does from then on is told as ever.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_muted_session_did_brings_no_update_catch_up_or_roundup_then_or_after() {
    use super::updates::{account, begun, updates};
    use workforce_desk::update::Change;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        notices().await;
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", ACT, &[]).await;
        begun(&crew).await;
        let since = chrono::Utc::now();
        let s = new_session(&d, dir.path(), "acme-web").await;
        account(&d, s.id, &[], "Reading the code", "").await;
        mute(&d, s.id, MuteFor::Always).await;
        let merged = "Merged PR #622 for the lead picker";
        account(&d, s.id, &[merged], "", "Archive the old invoices").await;
        let mut decided = workforce_desk::decision::BossDecision::new(
            "desk",
            workforce_desk::decision::Need::Approval,
            "allowed acme-web's test run",
            "Because.",
            workforce_desk::decision::How::Own,
        );
        decided.session = Some(s.id);
        d.store().decision_put(&decided).await.unwrap();
        given(&crew, &d, s.id, "May I erase the staging records?").await;

        let nothing = async |when: &str| {
            let (service, o) = crew.overseer_named("desk").unwrap();
            let now = chrono::Utc::now();
            let state = d.store().update_state("desk", now).await.unwrap();
            for away in [None, Some(since)] {
                let b = crew.batch(&service, &o, &state, now, away).await;
                assert_eq!(b.change, Change::None, "{when}");
                assert!(b.sessions.is_empty() && b.decisions.is_empty(), "{when}");
            }
            let roundup = crew
                .roundup(&service, PERSON, &o, &state, since, now, false)
                .await
                .unwrap();
            assert!(roundup.is_none(), "{when}: no roundup of it alone");
            crew.catch_up(&service, PERSON, &o, &state, since)
                .await
                .unwrap();
            crew.look_at_updates().await;
            assert!(updates(&overseer).is_empty(), "{when}");
        };
        nothing("muted").await;
        mute(&d, s.id, MuteFor::Off).await;
        a_minute_on(&crew, &d).await;
        nothing("after").await;

        account(&d, s.id, &["Opened PR #640 for the export"], "", "").await;
        let told = eventually("its news", async || {
            crew.look_at_updates().await;
            updates(&overseer).into_iter().next()
        })
        .await;
        assert!(told.content.contains("export"), "{}", told.content);
        assert!(!told.content.contains("lead picker"), "{}", told.content);
    })
    .await;
}

/// The morning's list of what needs the person doesn't come for what a
/// session asked while it was muted alone, which has its own silent card;
/// for the same asked of one never muted it does.
#[tokio::test(flavor = "multi_thread")]
async fn no_morning_roundup_comes_for_what_was_asked_while_muted_alone() {
    use chrono::Timelike as _;
    use workforce_desk::open_item::{NewItem, OpenKind};
    for muted in [false, true] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            notices().await;
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path(), "acme-web").await;
            if muted {
                mute(&d, s.id, MuteFor::Always).await;
            }
            let asked = NewItem {
                holding_up: Some("A session waits.".into()),
                ..NewItem::ask("desk", OpenKind::Ask, Some(s.id), "May I rotate the key?")
            };
            d.store().item_open(&asked).await.unwrap();
            if muted {
                mute(&d, s.id, MuteFor::Off).await;
            }
            let local = chrono::Utc::now().with_timezone(&d.timezone());
            let at = format!(
                "{WATCH}[oversight.updates]\nneeds_you_roundup = \"{:02}:{:02}\"\n",
                local.hour(),
                local.minute()
            );
            let (overseer, _crew, d, _llm) =
                overseeing_on(dir.path(), d, "ok", &at, &[], FAST).await;
            // The hub learns who the person is by their DM.
            overseer
                .sessions
                .get_or_create(DESK_CHANNEL, PERSON, overseer.agent_id.as_str())
                .unwrap();
            let mornings = || super::items::dm_posts(&overseer, "**Good morning.").len();
            if !muted {
                eventually("the roundup", async || (mornings() == 1).then_some(())).await;
                return;
            }
            let later = local.date_naive() + chrono::Duration::days(2);
            eventually("the day's roundup looked at", async || {
                d.store().roundup_before("desk", later).await.unwrap()
            })
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            assert_eq!(mornings(), 0);
        })
        .await;
    }
}

/// What a session asked while it was muted reminds them one at a time
/// after the mute, not all together an hour on.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_asked_while_muted_reminds_them_one_at_a_time() {
    use super::super::needs_nudge::QUIET_APART;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let at_any_hour = format!("{ACT}[oversight.updates]\nquiet_hours = \"\"\n");
        let (_overseer, crew, d, _llm) =
            overseeing(dir.path(), pool, "ok", &at_any_hour, &[]).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        mute(&d, s.id, MuteFor::Always).await;
        let mut ids = Vec::new();
        for q in [
            "May I erase the staging records?",
            "May I rotate the preview keys?",
            "May I archive the old invoices?",
        ] {
            ids.push(given(&crew, &d, s.id, q).await.id);
        }
        mute(&d, s.id, MuteFor::Off).await;
        let mut items = Vec::new();
        for id in ids {
            // Put to them, in the same look.
            let mut i = d.store().open_item(id).await.unwrap().unwrap();
            assert!(i.next_nudge_at.is_none(), "none while its card is held");
            i.anchor.get_or_insert_with(|| "row".into());
            items.push(i);
        }
        crew.nudge_needs(&items, &crew.needs_sources_now().await)
            .await;
        let mut at = Vec::new();
        for i in &items {
            let kept = d.store().open_item(i.id).await.unwrap().unwrap();
            at.push(kept.next_nudge_at.expect("a reminder is planned"));
        }
        at.sort();
        assert!(at.windows(2).all(|w| w[1] - w[0] >= QUIET_APART), "{at:?}");
    })
    .await;
}
