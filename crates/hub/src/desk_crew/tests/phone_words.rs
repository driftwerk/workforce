//! What an agent may have done in a turn that holds words from the person's
//! phone (DW-1074): nothing that runs work while that phone may not, all of
//! it once it may, by what the phone may do as each call is made.

use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_agent::tools::approval::SelfServe;
use workforce_common::session::{MessageRole, SessionMessage};
use workforce_desk::crew::NeedsAct;
use workforce_desk::open_item::{approval_key, NewItem, OpenKind};
use workforce_desk::phone::{speaking, Phone, PhoneRefused};
use workforce_desk::phone_message_store::MessageState;
use workforce_desk::phone_store::testing::paired;
use workforce_identity::types::{Identity, IdentityRole};

use super::conversing::{conversing, with_stores, Boss};
use super::decides_at_once::behavior;
use super::plans::person_says;
use super::*;
use crate::approvals::resume::APPROVAL_DIRECTIVE;
use crate::boss::closing::BossTurn;
use crate::boss::helpers;
use crate::boss::inbox::given_as;
use crate::boss::store::{NewNotice, NoticeKind};
use crate::boss::work::asks;
use crate::desk_crew::conversing::Telling;
use crate::desk_crew::deliver::{sent_on_mark, theirs_mark, Phoned};
use crate::desk_crew::phone_said::Said;
use crate::desk_crew::phone_words::{phone_asked, picked_up};
use crate::desk_surface::Once;
use crate::hub_core::live_turns::{Applied, Control, LiveTurns};
use crate::slack_manager::RESUME_PROMPT;

/// A phone of a person who holds `crew`'s hub, and that person.
pub(super) async fn phone_of(crew: &CrewHub, d: &Desk, may_run: bool) -> (String, Uuid) {
    let person = Identity::new("Sam", IdentityRole::SystemAdmin);
    let people = crew.state.identity_store.as_ref().unwrap();
    people.create(&person).unwrap();
    let person = person.id.to_string();
    let phone = paired(d.store(), &person, may_run).await;
    (person, phone.id)
}

/// Whether the boss "desk" is kept from calling `tool` in a turn of
/// `session`'s.
fn withheld(crew: &CrewHub, session: &str, tool: &str, input: Value) -> bool {
    CURRENT_SESSION_ID.sync_scope(session.to_string(), || {
        crew.phone_withholds("desk", tool, &input).is_some()
    })
}

/// Whether `b` may start a session in its turn.
fn may_start(b: &Boss) -> bool {
    let start = json!({ "folder": "/x", "goal": "g", "reason": "r" });
    !withheld(&b.crew, &b.conversation.to_string(), "crew.start", start)
}

fn notice(conversation: Uuid, dedupe: &str) -> NewNotice {
    NewNotice {
        conversation,
        kind: NoticeKind::PersonElsewhere,
        source: "desk".into(),
        about: None,
        dedupe: dedupe.into(),
        text: "They answered: yes, go on".into(),
        at: chrono::Utc::now(),
        digest: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_turn_runs_nothing_on_a_phones_words_until_the_phone_may() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("act", "start_sessions = true, approve = true");
        let b = Boss::stopped(dir.path(), pool, store, &level).await;
        let (person, phone) = phone_of(&b.crew, &b.d, false).await;
        let turn = b.conversation.to_string();
        let start = || json!({ "folder": "/x", "goal": "g", "reason": "r" });
        let starts = |session: &str| !withheld(&b.crew, session, "crew.start", start());

        let theirs = notice(b.conversation, "theirs");
        let seq = b.store.record(&theirs).await.unwrap().unwrap();
        b.store.give(b.conversation, &[seq], "t:0").await.unwrap();
        assert!(
            starts(&turn),
            "words from their computer hold it to nothing"
        );

        let said = notice(b.conversation, "phone");
        let seq = speaking(Some(phone), b.store.record(&said)).await;
        let seq = seq.unwrap().unwrap();
        assert!(starts(&turn), "not in a turn yet");
        b.store.give(b.conversation, &[seq], "t:1").await.unwrap();
        for (tool, input) in [
            ("crew.start", start()),
            ("crew_start", start()),
            ("exec.run", json!({ "command": "ls" })),
            (
                "crew.control",
                json!({ "action": "resume", "session_id": Uuid::new_v4() }),
            ),
        ] {
            assert!(withheld(&b.crew, &turn, tool, input), "{tool}");
        }
        for (tool, input) in [
            ("crew.sessions", json!({})),
            (
                "crew.tell_person",
                json!({ "text": "Not from your phone." }),
            ),
            (
                "crew.send",
                json!({ "session_id": Uuid::new_v4(), "message": "carry on" }),
            ),
        ] {
            assert!(!withheld(&b.crew, &turn, tool, input), "{tool}");
        }
        assert!(starts(&Uuid::new_v4().to_string()), "that turn's alone");

        // Judged as each call is made: turned on, off for all, then removed.
        let phones = b.d.store();
        phones
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(starts(&turn), "a phone that may run work limits nothing");
        phones.set_phones_may_run(&person, false).await.unwrap();
        assert!(!starts(&turn));
        phones.set_phones_may_run(&person, true).await.unwrap();
        assert!(starts(&turn));
        phones.phone_remove(&person, phone).await.unwrap();
        assert!(!starts(&turn));

        b.store.settle(b.conversation, "t:1").await.unwrap();
        assert!(starts(&turn), "its next turn doesn't hold them");
    })
    .await;
}

/// Words from the computer beside a limited phone's in one turn don't free it:
/// by what the turn was given here, and by what the store says it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_on_the_computers_words_and_a_limited_phones_is_held_to_the_phone() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("act", "start_sessions = true");
        let b = Boss::stopped(dir.path(), pool, store, &level).await;
        let (person, phone) = phone_of(&b.crew, &b.d, false).await;
        let mut seqs = Vec::new();
        for (from, dedupe) in [(None, "theirs"), (Some(phone), "phone")] {
            let said = notice(b.conversation, dedupe);
            let kept = speaking(from, b.store.record(&said)).await;
            seqs.push(kept.unwrap().unwrap());
        }
        let both = b.store.pending(b.conversation, 10).await.unwrap();
        let from: Vec<_> = both.iter().map(|n| n.phone).collect();
        assert_eq!(from, [None, Some(phone)]);

        b.store.give(b.conversation, &seqs, "t:1").await.unwrap();
        assert!(!may_start(&b), "as the store says");
        let turn = BossTurn::new("t:1".into(), &both);
        let _running = b.crew.running_turn(b.conversation, &turn);
        assert!(!may_start(&b), "as the turn running here was given");
        b.d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(may_start(&b));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_classic_bosss_turn_is_held_to_its_phone_and_allows_only_what_the_phone_could() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let d = desk_remembering(pool, &base).await;
        let watches = "[oversight]\nenabled = true\nlevel = \"watch\"\n";
        let (overseer, crew, d, _llm) = overseeing_on(&base, d, "ok", watches, &[], FAST).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        let mut dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let start = |session: &str| withheld(&crew, session, "crew.start_session", json!({}));
        assert!(!start(&dm.id));

        crew.phone_turns
            .lock()
            .insert(dm.id.clone(), (phone, Uuid::new_v4()));
        assert!(start(&dm.id));
        assert!(!withheld(&crew, &dm.id, "crew.overview", json!({})));

        let s = new_session(&d, &base, "acme-web").await;
        d.boss_bounds_with(workforce_desk::charge::Bounds {
            home: "/home/sam".into(),
            ..Default::default()
        });
        let url = hook_url(&base, s.id).await;
        let runs = async |may: bool| {
            let change = d.store().phone_change(&person, phone, None, Some(may));
            change.await.unwrap();
        };
        let holds: workforce_desk::phone::HoldsHub = Arc::new(|_: &str| Ok(true));
        let connected = Phone::connect(d.clone(), phone, holds).await.unwrap();
        for (input, refused) in [
            (json!({ "command": "cargo test" }), None),
            (
                json!({ "command": "cargo test", "run_in_background": true }),
                Some(PhoneRefused::NotShown),
            ),
            (
                json!({ "command": "git push --force origin main" }),
                Some(PhoneRefused::NeedsFaceId),
            ),
        ] {
            let (url, body) = (
                url.clone(),
                json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash",
                    "tool_input": input }),
            );
            let waiting = tokio::spawn(async move { hook(&url, body).await });
            let pending = eventually("the request", async || d.view(s.id).unwrap().pending).await;
            let ask = json!({ "session_id": s.id, "approval_id": pending.id });
            let approve = || withheld(&crew, &dm.id, "crew.approve", ask.clone());
            let judged = || {
                CURRENT_SESSION_ID.sync_scope(dm.id.clone(), || {
                    crew.phone_judged("desk", s.id, pending.id)
                })
            };
            assert_eq!(approve(), refused.is_some(), "{input}");
            match refused {
                None => assert_eq!(judged(), Ok(pending.request.clone())),
                Some(_) => assert!(judged().is_err(), "{input}"),
            }
            assert!(!withheld(&crew, &dm.id, "crew.deny", ask.clone()));

            let mut item = NewItem::ask("desk", OpenKind::Ask, Some(s.id), "It waits on a request");
            item.dedupe_key = approval_key(&s.id.to_string(), &pending.id.to_string());
            let item = d.store().item_open(&item).await.unwrap().item().id;
            let yes = NeedsAct::Answer("Yes, allow it".into());
            let expected = refused.map_or(Ok(()), Err);
            assert_eq!(crew.phone_may(&connected, item, &yes).await, expected);

            runs(true).await;
            assert!(!approve(), "{input}");
            assert_eq!(judged(), Ok(None), "its boss reads it whole itself");
            assert!(!start(&dm.id));
            runs(false).await;
            d.decide(
                s.id,
                pending.id,
                workforce_desk::model::Decision::Deny,
                Some(By::you()),
            )
            .unwrap();
            assert_eq!(behavior(&waiting.await.unwrap()), "deny");
        }
        crew.phone_turns.lock().clear();
        assert!(!start(&dm.id));

        // Picked up again after a restart, or once a request was decided:
        // held to the phone whose words it goes on with.
        let picked = |dm: &workforce_common::session::Session, message: &str| {
            let picked = picked_up(&overseer, dm, message);
            (picked.is_some(), start(&dm.id))
        };
        let directive = format!("{APPROVAL_DIRECTIVE}r1 was allowed");
        let mark = theirs_mark(Some(phone), "m1");
        dm.messages.push(SessionMessage::user(
            "Go on with it",
            Some(&mark),
            None,
            None,
        ));
        assert_eq!(picked(&dm, RESUME_PROMPT), (true, true));
        assert_eq!(picked(&dm, "Go on with it"), (false, false), "a new turn");
        let quoted = theirs_mark(Some(phone), "m2");
        let quoted = SessionMessage::user(RESUME_PROMPT, Some(&quoted), None, None);
        let written = [
            SessionMessage::user("From my desk", None, None, None),
            quoted,
            SessionMessage::user(RESUME_PROMPT, None, None, None),
        ];
        dm.messages.extend(written);
        assert_eq!(
            picked(&dm, RESUME_PROMPT),
            (true, true),
            "the hub's own words, said by a phone, are still its words"
        );
        let other = Uuid::new_v4();
        let begun = Phoned::mark(&crew.phone_turns, &dm.id, other);
        assert!(picked_up(&overseer, &dm, RESUME_PROMPT).is_none());
        let held_to = crew.phone_turns.lock().get(&dm.id).map(|(p, _)| *p);
        assert_eq!(held_to, Some(other), "a turn keeps the phone it began on");
        drop(begun);
        assert!(!start(&dm.id));
        dm.messages
            .push(SessionMessage::user("Now from my desk", None, None, None));
        assert_eq!(picked(&dm, RESUME_PROMPT), (false, false));
        for (asked_from, held) in [(None, false), (Some(phone), true)] {
            let mark = asked_from.map(|p| sent_on_mark(Some(p), "r1"));
            let said = SessionMessage::user(&directive, mark.as_deref(), None, None);
            dm.messages.push(said);
            assert_eq!(picked(&dm, &directive), (held, held));
        }
        assert!(!start(&dm.id), "let go once the turn is over");
    })
    .await;
}

/// What the person answers in Needs you from a phone that may run things
/// reaches the turn running in the boss's DM, which is held to that phone
/// from then on; from one that may not, it waits for its own turn. Left
/// unread by that turn, it is said in one of its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_a_phone_that_may_run_things_joins_the_running_turn() {
    use workforce_desk::open_item::{ClosedBy, OpenItem};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on = "[oversight]\nenabled = true\n";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", on, &[]).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let dm = dm.unwrap().id;
        let answered = async |text: &str| {
            let new = NewItem::ask("desk", OpenKind::Ask, None, text);
            let id = d.store().item_open(&new).await.unwrap().item().id;
            let why = format!("{}Not yet", workforce_desk::goal::YOU_ANSWERED);
            let closed = d.store().item_close(id, ClosedBy::Person, &why).await;
            closed.unwrap().unwrap()
        };
        let delivers = |closed: OpenItem| {
            let (crew, overseer) = (Arc::clone(&crew), Arc::clone(&overseer));
            tokio::spawn(speaking(Some(phone), async move {
                crew.answer_delivered(&overseer, PERSON, &closed, "Not yet")
                    .await;
            }))
        };
        let start = || withheld(&crew, &dm, "crew.start_session", json!({}));

        let (turn, mut inbox) = hold_session(&overseer, &dm).await;
        let waits = delivers(answered("Merge the docs?").await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(inbox.rx.try_recv().is_err(), "waits for its own turn");
        assert!(!start());

        let runs = async |may: bool| {
            let change = d.store().phone_change(&person, phone, None, Some(may));
            change.await.unwrap();
        };
        runs(true).await;
        let joins = delivers(answered("Merge the fix?").await);
        let given = tokio::time::timeout(Duration::from_secs(10), inbox.rx.recv()).await;
        let workforce_agent::runner::InjectedMessage::UserMessage {
            text, external_id, ..
        } = given.expect("given to the running turn").unwrap()
        else {
            panic!("a message of the person's");
        };
        assert!(text.contains("Merge the fix?"), "{text}");
        let mark = external_id.expect("marked");
        assert_eq!(crate::desk_crew::deliver::phone_of(&mark), Some(phone));
        assert!(!start(), "that phone may");
        runs(false).await;
        assert!(start(), "switched off, it holds the turn its words joined");
        runs(true).await;

        drop((turn, inbox));
        waits.await.unwrap();
        joins.await.unwrap();
        let said = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let said = said.unwrap().messages;
        for text in ["Merge the docs?", "Merge the fix?"] {
            let count = said
                .iter()
                .filter(|m| m.role == MessageRole::User && m.content.contains(text))
                .count();
            assert_eq!(count, 1, "{text}: {said:?}");
            let asked = said.iter().find(|m| m.content.contains(text));
            let origin = Some(crate::message_origin::of_card(true));
            assert_eq!(asked.and_then(|m| m.origin), origin, "{text}");
        }
        assert!(!start());
    })
    .await;
}

/// When an answer's phone is removed.
#[derive(Debug, Clone, Copy)]
enum Removed {
    /// While the answer waits for its own turn.
    Waiting,
    /// Once the running turn was offered it.
    Offered,
    /// As its own turn is about to begin.
    AtItsTurn,
}

/// What the person answers in Needs you from a phone removed before it is
/// kept isn't given to the boss: its item is open again, not delivered, and
/// the person is told in their DM.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_whose_phone_doesnt_reach_the_boss_opens_its_item_again() {
    use workforce_desk::open_item::{ClosedBy, OpenState};
    for removed in [Removed::Waiting, Removed::Offered, Removed::AtItsTurn] {
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let on = "[oversight]\nenabled = true\n";
            let d = desk(pool, dir.path()).await;
            let stop = CancellationToken::new();
            stop.cancel();
            let (overseer, crew, d, _llm) =
                overseeing_until(dir.path(), d, "ok", on, &[], FAST, stop).await;
            let may_run = matches!(removed, Removed::Offered);
            let (person, phone) = phone_of(&crew, &d, may_run).await;
            let dm = overseer
                .sessions
                .get_or_create(DESK_CHANNEL, PERSON, "desk")
                .unwrap()
                .id;
            let new = NewItem::ask("desk", OpenKind::Ask, None, "Merge the docs?");
            let item = d.store().item_open(&new).await.unwrap().item().id;
            let why = format!("{}Not yet", workforce_desk::goal::YOU_ANSWERED);
            let closed = d.store().item_close(item, ClosedBy::Person, &why).await;
            let closed = closed.unwrap().unwrap();
            let delivers = || {
                let (crew, overseer) = (Arc::clone(&crew), Arc::clone(&overseer));
                let closed = closed.clone();
                tokio::spawn(speaking(Some(phone), async move {
                    crew.answer_delivered(&overseer, PERSON, &closed, "Not yet")
                        .await;
                }))
            };
            let removes = async || {
                assert!(d.store().phone_remove(&person, phone).await.unwrap());
            };
            match removed {
                Removed::Waiting | Removed::Offered => {
                    let (turn, mut inbox) = hold_session(&overseer, &dm).await;
                    let gives = delivers();
                    if may_run {
                        let given = tokio::time::timeout(Duration::from_secs(10), inbox.rx.recv());
                        assert!(given.await.expect("offered").is_some());
                    }
                    removes().await;
                    drop((turn, inbox));
                    gives.await.unwrap();
                }
                Removed::AtItsTurn => {
                    let begins = TurnsHeld::of(&crew).await;
                    let gives = delivers();
                    begins.one_waits().await;
                    removes().await;
                    begins.go_on();
                    gives.await.unwrap();
                }
            }
            let now = d.store().open_item(item).await.unwrap().unwrap();
            let stands = (now.state, now.delivered_at.is_some());
            assert_eq!(stands, (OpenState::Open, false), "{removed:?}");
            let said = overseer.sessions.get(&dm).unwrap().unwrap().messages;
            let given = |m: &SessionMessage| m.role == MessageRole::User;
            assert!(!said.iter().any(given), "{removed:?}: {said:?}");
            let told = "Your answer to “Merge the docs?” from your phone wasn't given";
            eventually("the person told", async || {
                (super::items::dm_posts(&overseer, told).len() == 1).then_some(())
            })
            .await;
        })
        .await;
    }
}

/// The person's word lets a classic boss message its crew again; a phone's
/// does only while that phone may run things.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_phone_that_may_run_things_renews_what_a_boss_may_send() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on = "[oversight]\nenabled = true\n";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", on, &[]).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        let says = async |text: &str| {
            let you = Some(workforce_desk::Speaker::you());
            let turn = crew.run_dm_turn(&overseer, PERSON, text, 0, None, you);
            speaking(Some(phone), turn).await.unwrap();
        };
        crew.sent.lock().push(chrono::Utc::now());
        says("carry on").await;
        assert_eq!(crew.sent.lock().len(), 1);
        d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        says("carry on then").await;
        assert!(crew.sent.lock().is_empty());
    })
    .await;
}

/// A turn on a phone's words is marked as one for as long as it runs, by
/// the message kept in the boss's DM too.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_run_on_a_phones_words_is_marked_with_it_until_it_ends() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, _llm) =
            overseeing(dir.path(), pool, "ok", "[oversight]\nenabled = true\n", &[]).await;
        let phone = Uuid::new_v4();
        let you = Some(workforce_desk::Speaker::you());
        speaking(
            Some(phone),
            crew.run_dm_turn(&overseer, PERSON, "Yes, go on", 0, None, you),
        )
        .await
        .unwrap();
        assert!(crew.phone_turns.lock().is_empty());
        let dm = overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let marks: Vec<Uuid> = dm
            .unwrap()
            .messages
            .iter()
            .filter_map(|m| crate::desk_crew::deliver::phone_of(m.external_id.as_deref()?))
            .collect();
        assert_eq!(marks, [phone]);
    })
    .await;
}

/// What a request was asked on is what was said before it: a phone that
/// speaks after it was asked at the computer doesn't hold it, nor does the
/// computer let go what a phone asked.
#[test]
fn a_request_is_the_phones_that_was_answered_when_it_was_asked() {
    let phone = Uuid::new_v4();
    let mark = theirs_mark(Some(phone), "m1");
    let mut session = workforce_common::session::Session::new(DESK_CHANNEL, PERSON, "desk");
    let start = chrono::Utc::now();
    let at = |minutes: i64| start + chrono::Duration::minutes(minutes);
    for (minutes, text, id) in [
        (0, "Ship it", None),
        (10, "And the docs", Some(mark.as_str())),
        (20, RESUME_PROMPT, None),
        (30, "Thanks", None),
    ] {
        session.messages.push(SessionMessage {
            timestamp: at(minutes),
            ..SessionMessage::user(text, id, None, None)
        });
    }
    assert_eq!(phone_asked(&session, at(5)), None);
    for asked in [15, 25] {
        assert_eq!(phone_asked(&session, at(asked)), Some(phone));
    }
    assert_eq!(phone_asked(&session, at(35)), None);
}

/// A call no phone could be behind is judged without a look at anything:
/// on this one thread, one at the database would hold it.
#[tokio::test]
async fn calls_no_phone_spoke_to_are_judged_without_reading_anything() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (web, _llm) = agent(dir.path(), "web", "ok").await;
        let (_overseer, crew, _d, _boss_llm) = overseeing(
            dir.path(),
            pool,
            "ok",
            "[oversight]\nenabled = true\n",
            &[web],
        )
        .await;
        let withheld = |agent: &str, tool: &str| {
            CURRENT_SESSION_ID.sync_scope("s1".to_string(), || {
                crew.phone_withholds(agent, tool, &json!({ "command": "ls" }))
                    .is_some()
            })
        };
        assert!(!withheld("web", "exec.run"));
        assert!(!withheld("web", "crew.overview"));
        assert!(!withheld("desk", "exec.run"));
        crew.phone_turns
            .lock()
            .insert("s1".into(), (Uuid::new_v4(), Uuid::new_v4()));
        assert!(withheld("desk", "exec.run"), "a phone's can't be read here");
        assert!(!withheld("desk", "crew.overview"));
        assert!(
            withheld("web", "exec.run"),
            "nor for an agent that is no boss"
        );
    })
    .await;
}

/// One id sent to two agents is a message to each.
#[tokio::test(flavor = "multi_thread")]
async fn a_phones_message_is_known_by_its_id_to_each_agent_alone() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (web, _llm) = agent(dir.path(), "web", "ok").await;
        let on = "[oversight]\nenabled = true\n";
        let (overseer, crew, d, _boss_llm) =
            overseeing(dir.path(), pool, "ok", on, &[Arc::clone(&web)]).await;
        let (person, phone) = phone_of(&crew, &d, true).await;
        let id = Uuid::new_v4();
        let mark = theirs_mark(Some(phone), &id.to_string());
        for service in [overseer, web] {
            let said = crew.phone_said(
                Arc::clone(&service),
                person.clone(),
                phone,
                id,
                "How is it going?".into(),
                false,
            );
            let mut at = said.unwrap();
            let settled = at.wait_for(|at| *at != Said::Waiting);
            let settled = tokio::time::timeout(Duration::from_secs(60), settled).await;
            assert_eq!(*settled.expect("in time").unwrap(), Said::Kept);
            let dm = service.sessions.find(DESK_CHANNEL, &person).unwrap();
            let dm = dm.unwrap().messages.into_iter();
            let kept = dm.filter(|m| m.external_id.as_ref() == Some(&mark));
            assert_eq!(kept.count(), 1, "{}", service.agent_id);
        }
    })
    .await;
}

/// The gate every call of an agent goes through holds a boss's to the phone
/// its turn answers, once Desk is installed as it is at its start.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_agents_calls_go_through_withholds_what_a_phone_may_not_have_done() {
    use workforce_agent::tools::computer::ComputerGate;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DeskStore::with_pool(pool.clone()).await.unwrap());
        let on = "[oversight]\nenabled = true\n";
        let (overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", on, &[]).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        let computer = workforce_desk::computer::Computer::new(store);
        let _routes = crate::desk_browser::install(
            &crew.state,
            &overseer.config,
            computer.clone(),
            CancellationToken::new(),
        );
        let gate = crate::desk_computer::HubComputerGate::for_agent(
            computer,
            &overseer.config,
            &crate::serve::ComputerSubject {
                agent: "desk".into(),
                name: None,
                workspace: overseer.workspace.clone(),
            },
        );
        let _running = Phoned::mark(&crew.phone_turns, "s1", phone);
        let withholds = |tool: &str| {
            CURRENT_SESSION_ID
                .sync_scope("s1".to_string(), || gate.withholds(tool, &json!({})))
                .is_some()
        };
        assert!(withholds("crew.start_session"));
        assert!(!withholds("crew.overview"));
        d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(!withholds("crew.start_session"));
    })
    .await;
}

/// What the person answers from their phone in Needs you holds the boss's
/// turn on it to that phone; what they put away there is Desk's to say, and
/// holds nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_given_by_phone_in_needs_you_starts_nothing_until_that_phone_may() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("full", "start_sessions = true, nudge = true");
        let b = Boss::stopped(dir.path(), pool, store, &level).await;
        b.open_dm();
        let (person, phone) = phone_of(&b.crew, &b.d, false).await;
        let ask = async |text: &str| {
            let input = json!({ "text": text, "kind": "ask" });
            let said = b.call("crew.ask_person", input).await.unwrap();
            super::conversing::item_of(&said)
        };
        let given = async |turn: &str| -> Vec<Option<Uuid>> {
            let pending = b.store.pending(b.conversation, 10).await.unwrap();
            let seqs: Vec<i64> = pending.iter().map(|n| n.seq).collect();
            b.store.give(b.conversation, &seqs, turn).await.unwrap();
            pending.iter().map(|n| n.phone).collect()
        };

        let asked = ask("Start on the billing fix?").await;
        b.crew.answer_item(asked, "Yes, start it").await.unwrap();
        assert_eq!(given("t:1").await, [None]);
        assert!(may_start(&b), "answered at the computer");
        b.store.settle(b.conversation, "t:1").await.unwrap();

        let dropped = ask("Rename the staging bucket?").await;
        speaking(Some(phone), b.crew.drop_item(dropped))
            .await
            .unwrap();
        assert_eq!(given("t:2").await, [None]);
        assert!(may_start(&b), "Desk's own words of it");
        b.store.settle(b.conversation, "t:2").await.unwrap();

        let asked = ask("Start on the docs?").await;
        speaking(Some(phone), b.crew.answer_item(asked, "Yes, start them"))
            .await
            .unwrap();
        assert_eq!(given("t:3").await, [Some(phone)]);
        assert!(!may_start(&b));
        b.d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(may_start(&b));
    })
    .await;
}

/// Words of a limited phone's never cut into a turn on the computer's: they
/// wait for their own. Those of one that may run work are read at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_limited_phones_newer_words_wait_for_their_own_turn() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("act", "nudge = true");
        let b = Boss::stopped(dir.path(), pool, store, &level).await;
        let (person, phone) = phone_of(&b.crew, &b.d, false).await;
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let since = b.store.now().await.unwrap();
        let said = NewNotice {
            kind: NoticeKind::Person,
            ..notice(b.conversation, "dm:m1")
        };
        speaking(Some(phone), b.store.record(&said)).await.unwrap();
        let newer = async || {
            let words = b.crew.newer_words(b.store.as_ref(), &c, since, &[]).await;
            words.unwrap().map(|w| w.len())
        };
        assert_eq!(newer().await, None);
        assert_eq!(b.notices().await.len(), 1, "left for its own turn");
        b.d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        let live = LiveTurns::new("desk");
        let opening = given_as("t:1");
        let begun = live.begin_on("s1", SelfServe::Unanswerable, None, Some(&opening), None);
        let (running, _inbox) = begun.await.unwrap();
        let turn = BossTurn::new("t:1".into(), &[]);
        turn.hears_in(running.heard_log());
        turn.live(chrono::Utc::now());
        let _running = b.crew.running_turn(b.conversation, &turn);
        assert_eq!(newer().await, Some(1));
        assert!(b.notices().await.is_empty());
        let stop = Control::CancelMessage {
            id: opening,
            known: Vec::new(),
        };
        assert_eq!(live.apply("s1", stop).await, Applied::Newer);
        assert!(!running.is_cancelled(), "they are in the turn by now");
    })
    .await;
}

/// A yes from a phone that may not run work agrees to nothing in any later
/// turn, whether written in the DM or given on a question's buttons; once
/// the phone may, or from the computer, it counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_limited_phones_yes_is_no_go_ahead_to_quote() {
    use workforce_desk::open_item::ClosedBy;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let on = "[oversight]\nenabled = true\n";
        let (overseer, crew, d, _llm) = overseeing(&base, pool, "ok", on, &[]).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        const GOAL: &str = "Keep the docs build green";
        let quote = "keep the docs build green";
        let agreed = || crew.agreed_at(&overseer, quote, GOAL).is_ok();
        let runs = async |may: bool| {
            let change = d.store().phone_change(&person, phone, None, Some(may));
            change.await.unwrap();
        };

        let mut dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let mark = theirs_mark(Some(phone), "m1");
        let yes = SessionMessage::user("Yes, keep the docs build green", Some(&mark), None, None);
        dm.messages.push(yes.clone());
        overseer.sessions.save(&dm).unwrap();
        overseer.sessions.append_to_archive(&dm.id, &yes).unwrap();
        assert!(!agreed());
        runs(true).await;
        assert!(agreed());
        runs(false).await;
        assert!(!agreed());
        person_says(&overseer, "Yes, keep the docs build green");
        assert!(agreed(), "said at the computer");

        let store = d.store();
        let plan = super::plans::proposed(&d, &base, 1).await.summary.plan.id;
        let asked = super::goals::goal_asked(store, plan, "Shall it be this?", GOAL).await;
        let close = store.item_close(asked, ClosedBy::Person, "You answered: Yes");
        speaking(Some(phone), close).await.unwrap().unwrap();
        let answered = async || {
            let asks = store.goal_asks(plan).await.unwrap();
            asks[0].answered.is_some()
        };
        assert!(!answered().await);
        runs(true).await;
        assert!(answered().await);
        let asked = super::goals::goal_asked(store, plan, "Or this?", "Ship the docs").await;
        let close = store.item_close(asked, ClosedBy::Person, "You answered: Yes");
        close.await.unwrap().unwrap();
        runs(false).await;
        assert!(answered().await, "answered at the computer");
    })
    .await;
}

/// The picture other turns read says a limited phone spoke, never what.
#[tokio::test(flavor = "multi_thread")]
async fn a_bosss_picture_leaves_out_what_a_limited_phone_said() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on = "[oversight]\nenabled = true\n";
        let (_overseer, crew, d, _llm) = overseeing(dir.path(), pool, "ok", on, &[]).await;
        let (person, phone) = phone_of(&crew, &d, false).await;
        crew.picture_person_told("desk", "Leave the docs alone");
        speaking(Some(phone), async {
            crew.picture_person_told("desk", "Restart the billing service")
        })
        .await;
        let picture = || crew.picture_block("desk", None, &[]).unwrap();
        let limited = picture();
        assert!(limited.contains("Leave the docs alone"), "{limited}");
        assert!(limited.contains("said from their phone"), "{limited}");
        assert!(!limited.contains("Restart the billing"), "{limited}");
        d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(picture().contains("Restart the billing service"));
    })
    .await;
}

/// Sends the turn it is called in the message kept under `mark` again.
struct SentAgain {
    turns: Arc<LiveTurns>,
    mark: String,
    taken: Arc<parking_lot::Mutex<Option<Applied>>>,
}

#[async_trait::async_trait]
impl workforce_agent::tools::Tool for SentAgain {
    fn name(&self) -> &str {
        "probe.again"
    }
    fn description(&self) -> &str {
        "the turn's message sent again"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn execute(&self, _input: Value) -> eyre::Result<workforce_agent::tools::ToolResult> {
        let follow_up = workforce_nats::chat::TurnControl::FollowUp {
            text: "sent again".into(),
            user: PERSON.into(),
            place: None,
            queue: false,
            id: Some(self.mark.clone()),
            origin: None,
        };
        let session = CURRENT_SESSION_ID.with(String::clone);
        let taken = self.turns.apply(&session, follow_up.into()).await;
        *self.taken.lock() = Some(taken);
        Ok(workforce_agent::tools::ToolResult::success(json!({}), 0))
    }
}

/// A turn on what the person said from their phone is known as that phone's,
/// and by the message it is on: sent again, that is no follow-up.
#[tokio::test(flavor = "multi_thread")]
async fn a_phones_turn_knows_its_phone_and_its_message() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let calls = [
            ("WHERE-PHONE", "probe_where"),
            ("AGAIN-PHONE", "probe_again"),
        ];
        let (scout, _s) = agent_calling(dir.path(), "scout", "Done.", &calls).await;
        let on = "[oversight]\nenabled = true\n";
        let (_overseer, crew, d, _llm) =
            overseeing(dir.path(), pool, "ok", on, &[Arc::clone(&scout)]).await;
        let (_, phone) = phone_of(&crew, &d, true).await;
        let (seen, taken) = (Arc::default(), Arc::default());
        scout.tools.register(Arc::new(Where(Arc::clone(&seen))));
        scout.tools.register(Arc::new(SentAgain {
            turns: Arc::clone(&scout.live_turns),
            mark: theirs_mark(Some(phone), "m2"),
            taken: Arc::clone(&taken),
        }));
        for (id, text) in [("m1", "WHERE-PHONE?"), ("m2", "AGAIN-PHONE?")] {
            let turn = crew.run_dm_turn_as(&scout, PERSON, text, id.into(), false);
            speaking(Some(phone), turn).await.unwrap();
        }

        let (place, _) = seen.lock().take().unwrap();
        let from = format!("Dm {{ thread: None }} for {PERSON}, relayed from a phone");
        assert_eq!(place, Some(from));
        assert_eq!(taken.lock().take(), Some(Applied::Injected));
        let dm = scout.sessions.find(DESK_CHANNEL, PERSON).unwrap().unwrap();
        let said: Vec<_> = dm
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(said, ["WHERE-PHONE?", "AGAIN-PHONE?"]);
    })
    .await;
}

/// What a boss tells its person in their DM is kept as the answer to the
/// message from their phone it was given.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_boss_tells_its_person_is_kept_as_the_answer_to_their_phones_message() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let id = Uuid::new_v4();
        let phones = b.d.store();
        phones.phone_message_said(phone, "desk", id).await.unwrap();
        let mark = theirs_mark(Some(phone), &id.to_string());
        let said = NewNotice {
            kind: NoticeKind::Person,
            ..notice(b.conversation, &format!("dm:{mark}"))
        };
        let seq = b.store.record(&said).await.unwrap().unwrap();
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let turn = c.latest_turn();
        b.store.give(c.id, &[seq], &turn).await.unwrap();
        for text in ["Looking.", "It is out."] {
            let tell = b.call("crew.tell_person", json!({ "text": text })).await;
            tell.unwrap();
        }
        let dm = b.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let dm = b.overseer.sessions.get(&dm.unwrap().id).unwrap().unwrap();
        let told = dm.messages.iter().filter(|m| {
            let mark = m.desk.as_ref();
            mark.is_some_and(|d| d.told)
        });
        let told: Vec<String> = told.map(|m| m.id.clone()).collect();
        assert_eq!(told.len(), 2);
        let read = phones.phone_messages(phone, "desk", &[]).await.unwrap();
        assert_eq!(read[0].replies, told);
    })
    .await;
}

/// What a helper tells the person is kept as the answer to the messages from
/// their phone it answers, and of no other it holds.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_helper_answers_is_kept_as_the_answer_to_that_message_alone() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let ids = [(); 2].map(|()| Uuid::new_v4());
        for id in ids {
            let phones = b.d.store();
            phones.phone_message_said(phone, "desk", id).await.unwrap();
            let mark = theirs_mark(Some(phone), &id.to_string());
            let said = NewNotice {
                kind: NoticeKind::Person,
                ..notice(b.conversation, &format!("dm:{mark}"))
            };
            b.store.record(&said).await.unwrap().unwrap();
        }
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let given = b.store.pending(main.id, 10).await.unwrap();
        let seqs: Vec<i64> = given.iter().map(|n| n.seq).collect();
        b.store
            .give(main.id, &seqs, &main.latest_turn())
            .await
            .unwrap();
        asks::track(b.store.as_ref(), &main, &given).await.unwrap();
        let [first, second] = [0, 1].map(|n| asks::ask_id(main.id, &given[n].notice.dedupe));
        let own = b.store.item(first).await.unwrap().unwrap();
        let (helper, _) = helpers::start(
            b.crew.bosses().unwrap(),
            b.overseer.sessions.as_ref(),
            &main,
            &own,
            "",
            None,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        assert!(b.store.hand(second, helper.id).await.unwrap());
        b.store.begin_turn(helper.id).await.unwrap();

        let b = Boss {
            conversation: helper.id,
            ..b
        };
        let answer = json!({ "text": "Renamed it.", "done": true, "ask": second });
        b.call("crew.tell_person", answer).await.unwrap();
        let dm = b.overseer.sessions.find(DESK_CHANNEL, PERSON).unwrap();
        let dm = b.overseer.sessions.get(&dm.unwrap().id).unwrap().unwrap();
        let told = dm.messages.iter().filter(|m| m.content == "Renamed it.");
        let told: Vec<String> = told.map(|m| m.id.clone()).collect();
        assert_eq!(told.len(), 1);
        let phones = b.d.store();
        let read = phones.phone_messages(phone, "desk", &ids).await.unwrap();
        let replies = |id| &read.iter().find(|m| m.id == id).unwrap().replies;
        assert_eq!((replies(ids[0]), replies(ids[1])), (&Vec::new(), &told));

        // Told again, one that wasn't kept as the answer is.
        for _ in 0..2 {
            let answer = json!({ "text": "Moved it.", "done": true });
            b.call("crew.tell_person", answer).await.unwrap();
            let read = phones.phone_messages(phone, "desk", &ids).await.unwrap();
            let first = read.iter().find(|m| m.id == ids[0]).unwrap();
            assert_eq!(first.replies.len(), 1);
            let row = &first.replies[0];
            phones.phone_reply_unsaid("desk", row).await.unwrap();
        }
    })
    .await;
}

/// What a boss tells its person naming an earlier message of theirs, as once
/// the helper on it failed, is kept as the answer to that one.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_boss_tells_naming_an_earlier_message_is_kept_as_its_answer() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let phones = b.d.store();
        let said = async |id: Uuid| {
            phones.phone_message_said(phone, "desk", id).await.unwrap();
            let mark = theirs_mark(Some(phone), &id.to_string());
            let dedupe = format!("dm:{mark}");
            let words = NewNotice {
                kind: NoticeKind::Person,
                ..notice(b.conversation, &dedupe)
            };
            let seq = b.store.record(&words).await.unwrap().unwrap();
            let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
            let given = b.store.pending(c.id, 10).await.unwrap();
            let turn = c.latest_turn();
            b.store.give(c.id, &[seq], &turn).await.unwrap();
            asks::track(b.store.as_ref(), &c, &given).await.unwrap();
            asks::ask_id(c.id, &dedupe)
        };
        let ids = [(); 2].map(|()| Uuid::new_v4());
        let earlier = said(ids[0]).await;
        let over = phones.phone_message_over("desk", (phone, ids[0])).await;
        assert_eq!(over.unwrap().unwrap().state, MessageState::Unanswered);
        b.store.begin_turn(b.conversation).await.unwrap();
        said(ids[1]).await;

        let answer = json!({ "text": "It is out.", "done": true, "ask": earlier });
        b.call("crew.tell_person", answer).await.unwrap();
        let read = phones.phone_messages(phone, "desk", &ids).await.unwrap();
        let first = read.iter().find(|m| m.id == ids[0]).unwrap();
        assert_eq!(
            (first.state, first.replies.len()),
            (MessageState::Answered, 1)
        );
        let second = read.iter().find(|m| m.id == ids[1]).unwrap();
        assert!(second.replies.is_empty(), "it answers the one it names");
    })
    .await;
}

/// The rows of the person's DM that say `text`: none before they have one.
fn rows_of(b: &Boss, text: &str) -> Vec<String> {
    let sessions = b.overseer.sessions.as_ref();
    let Some(dm) = sessions.find(DESK_CHANNEL, PERSON).unwrap() else {
        return Vec::new();
    };
    let dm = sessions.get(&dm.id).unwrap().unwrap();
    let rows = dm.messages.into_iter().filter(|m| m.content == text);
    rows.map(|m| m.id).collect()
}

/// The ask of the person's words keyed `dedupe`, given to the latest turn of
/// `b`'s conversation.
async fn asked_in(b: &Boss, dedupe: &str) -> Uuid {
    let words = NewNotice {
        kind: NoticeKind::Person,
        ..notice(b.conversation, dedupe)
    };
    let seq = b.store.record(&words).await.unwrap().unwrap();
    let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
    let mut given = b.store.pending(c.id, 10).await.unwrap();
    given.retain(|n| n.seq == seq);
    b.store.give(c.id, &[seq], &c.latest_turn()).await.unwrap();
    asks::track(b.store.as_ref(), &c, &given).await.unwrap();
    asks::ask_id(c.id, dedupe)
}

/// What a boss tells naming an ask and no place goes where that was asked,
/// not where they wrote last: a phone hears the answer to its own message.
/// Asks from different places aren't answered by one word.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_boss_tells_naming_an_ask_goes_where_that_was_asked() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let phones = b.d.store();
        let id = Uuid::new_v4();
        phones.phone_message_said(phone, "desk", id).await.unwrap();
        let mark = theirs_mark(Some(phone), &id.to_string());
        let by_phone = asked_in(&b, &format!("dm:{mark}")).await;
        let parent = Uuid::new_v4();
        let there = asked_in(&b, &format!("thread:{parent}:m2")).await;
        let is_open = async |ask: Uuid| b.store.item(ask).await.unwrap().unwrap().state.is_open();

        let both = json!({ "text": "Both are out.", "done": true, "ask": [by_phone, there] });
        let refused = b.call("crew.tell_person", both).await.unwrap_err();
        assert!(refused.contains("in different places"), "{refused}");
        assert!(refused.contains(&parent.to_string()), "{refused}");
        assert!(is_open(by_phone).await && is_open(there).await);

        let looking = json!({ "text": "Looking." });
        b.call("crew.tell_person", looking).await.unwrap();
        assert!(rows_of(&b, "Looking.").is_empty(), "where they wrote last");

        let astray =
            json!({ "text": "It is out.", "done": true, "ask": by_phone, "thread": parent });
        let refused = b.call("crew.tell_person", astray).await.unwrap_err();
        assert!(refused.contains("they asked that elsewhere"), "{refused}");
        assert!(is_open(by_phone).await);

        let answer = json!({ "text": "It is out.", "done": true, "ask": by_phone });
        let went = async |tell: Value| {
            let told = b.call("crew.tell_person", tell).await.unwrap();
            let place = told[crate::boss::person::LANDED].as_str();
            place.map(str::to_string)
        };
        assert_eq!(went(answer).await.as_deref(), Some("dm"));
        let rows = rows_of(&b, "It is out.");
        assert_eq!(rows.len(), 1);
        let read = phones.phone_messages(phone, "desk", &[id]).await.unwrap();
        assert_eq!(read[0].replies, rows);
        assert!(!is_open(by_phone).await && is_open(there).await);

        let answer =
            json!({ "text": "So are the docs.", "done": true, "ask": there, "thread": parent });
        assert_eq!(went(answer).await, Some(parent.to_string()));
        assert!(rows_of(&b, "So are the docs.").is_empty());
        assert!(!is_open(there).await);
    })
    .await;
}

/// The words a turn ends on are kept as the answer to each message from
/// their phone they answer, one of an earlier turn's among them; and so when
/// they are posted already, by a turn lost before that was kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_turns_reply_is_kept_as_the_answer_to_each_message_posted_already_or_not() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let phones = b.d.store();
        let ids = [(); 2].map(|()| Uuid::new_v4());
        let mut to = Vec::new();
        for id in ids {
            phones.phone_message_said(phone, "desk", id).await.unwrap();
            b.store.begin_turn(b.conversation).await.unwrap();
            let mark = theirs_mark(Some(phone), &id.to_string());
            to.push(asked_in(&b, &format!("dm:{mark}")).await);
        }
        let c = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let (_, o) = b.crew.overseer_named("desk").unwrap();
        let bound = b.crew.conversing_bound("desk", &o.scope).unwrap();

        let first = Uuid::new_v4().to_string();
        let reply = Telling {
            text: "The first is out.",
            place: Some(crate::boss::person::DM),
            kind: None,
            done: false,
            asks: &[],
            answer: Some(Once {
                asks: &to[..1],
                ..Once::of(&first)
            }),
            about: None,
        };
        b.crew.tell_person(&bound, &c, reply).await.unwrap();
        let read = phones.phone_messages(phone, "desk", &ids).await.unwrap();
        let replies = |id| &read.iter().find(|m| m.id == id).unwrap().replies;
        assert_eq!(*replies(ids[0]), std::slice::from_ref(&first));
        assert!(replies(ids[1]).is_empty(), "though its turn is on that one");
        phones.phone_reply_unsaid("desk", &first).await.unwrap();

        let (row, text) = (Uuid::new_v4().to_string(), "Both are out.");
        for case in ["posted now", "posted already"] {
            let reply = Telling {
                text,
                place: Some(crate::boss::person::DM),
                kind: None,
                done: false,
                asks: &[],
                answer: Some(Once {
                    asks: &to,
                    ..Once::of(&row)
                }),
                about: None,
            };
            b.crew.tell_person(&bound, &c, reply).await.unwrap();
            assert_eq!(rows_of(&b, text), std::slice::from_ref(&row), "{case}");
            let read = phones.phone_messages(phone, "desk", &ids).await.unwrap();
            assert_eq!(read.len(), 2);
            for message in read {
                assert_eq!(message.replies, std::slice::from_ref(&row), "{case}");
            }
            phones.phone_reply_unsaid("desk", &row).await.unwrap();
        }
    })
    .await;
}

/// What a helper tells the person on what they asked it in its thread on
/// their computer answers no message from their phone, though it is on one
/// still; what finishes that one does.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_helper_says_of_what_was_asked_in_its_thread_answers_no_message_of_their_phones() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let b = Boss::stopped(dir.path(), pool, store, &conversing("act", "")).await;
        let (_, phone) = phone_of(&b.crew, &b.d, false).await;
        let d = b.d.clone();
        let phones = d.store();
        let id = Uuid::new_v4();
        phones.phone_message_said(phone, "desk", id).await.unwrap();
        let mark = theirs_mark(Some(phone), &id.to_string());
        let said = |conversation, dedupe: &str| NewNotice {
            kind: NoticeKind::Person,
            ..notice(conversation, dedupe)
        };
        let words = said(b.conversation, &format!("dm:{mark}"));
        b.store.record(&words).await.unwrap().unwrap();
        let main = b.store.conversation(b.conversation).await.unwrap().unwrap();
        let given = b.store.pending(main.id, 10).await.unwrap();
        let turn = main.latest_turn();
        b.store.give(main.id, &[given[0].seq], &turn).await.unwrap();
        asks::track(b.store.as_ref(), &main, &given).await.unwrap();
        let own = asks::ask_id(main.id, &given[0].notice.dedupe);
        let own = b.store.item(own).await.unwrap().unwrap();
        let (helper, _) = helpers::start(
            b.crew.bosses().unwrap(),
            b.overseer.sessions.as_ref(),
            &main,
            &own,
            "",
            None,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        b.store.begin_turn(helper.id).await.unwrap();
        let helper = b.store.conversation(helper.id).await.unwrap().unwrap();
        let there = format!("thread:{}:m1", helper.anchor().unwrap());
        let words = said(helper.id, &there);
        let seq = b.store.record(&words).await.unwrap().unwrap();
        let mut given = b.store.pending(helper.id, 10).await.unwrap();
        given.retain(|n| n.seq == seq);
        let turn = helper.latest_turn();
        b.store.give(helper.id, &[seq], &turn).await.unwrap();
        asks::track(b.store.as_ref(), &helper, &given)
            .await
            .unwrap();
        let asked = asks::ask_id(helper.id, &there);
        let to = [asked];

        let (_, o) = b.crew.overseer_named("desk").unwrap();
        let bound = b.crew.conversing_bound("desk", &o.scope).unwrap();
        let row = Uuid::new_v4().to_string();
        let reply = Telling {
            text: "It takes an hour.",
            place: None,
            kind: None,
            done: false,
            asks: &[],
            answer: Some(Once {
                asks: &to,
                ..Once::of(&row)
            }),
            about: None,
        };
        b.crew.tell_person(&bound, &helper, reply).await.unwrap();
        assert_eq!(rows_of(&b, "It takes an hour."), [row]);

        let b = Boss {
            conversation: helper.id,
            ..b
        };
        let replies = async || {
            let read = phones.phone_messages(phone, "desk", &[id]).await.unwrap();
            read.into_iter().next().unwrap().replies
        };
        for tell in [
            json!({ "text": "Half way." }),
            json!({ "text": "By noon.", "done": true, "ask": asked }),
        ] {
            b.call("crew.tell_person", tell).await.unwrap();
            assert_eq!(replies().await, Vec::<String>::new());
        }
        let done = json!({ "text": "Renamed it.", "done": true });
        b.call("crew.tell_person", done).await.unwrap();
        assert_eq!(replies().await, rows_of(&b, "Renamed it."));
        assert_eq!(replies().await.len(), 1);
    })
    .await;
}
