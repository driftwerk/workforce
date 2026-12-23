//! What a boss may have done in a turn that holds words from the person's
//! phone (DW-1074): nothing that runs work while that phone may not, all of
//! it once it may, by what the phone may do as each call is made.

use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_common::session::SessionMessage;
use workforce_desk::phone::speaking;
use workforce_desk::phone_store::NewPhone;
use workforce_identity::types::{Identity, IdentityRole};
use workforce_phone_link::{LinkKeys, Secret};

use super::conversing::{conversing, with_stores, Boss};
use super::decides_at_once::{asked, behavior};
use super::*;
use crate::boss::store::{NewNotice, NoticeKind};

/// A phone of a person who holds `crew`'s hub, and that person.
async fn phone_of(crew: &CrewHub, d: &Desk, may_run: bool) -> (String, Uuid) {
    let person = Identity::new("Sam", IdentityRole::SystemAdmin);
    let people = crew.state.identity_store.as_ref().unwrap();
    people.create(&person).unwrap();
    let person = person.id.to_string();
    let store = d.store();
    let secret = Secret::generate();
    let offer = store.phone_offer_put(&person, &secret).await.unwrap().id;
    store.phone_offer_claim(offer).await.unwrap();
    let new = NewPhone {
        name: "Pocket".into(),
        link_key: LinkKeys::generate().unwrap().public(),
        approval_key: None,
        pass: Secret::generate(),
        may_run,
    };
    let phone = store.phone_pair(&person, offer, &new).await.unwrap();
    (person, phone.unwrap().id)
}

/// Whether the boss "desk" is kept from calling `tool` in a turn of
/// `session`'s.
fn withheld(crew: &CrewHub, session: &str, tool: &str, input: Value) -> bool {
    CURRENT_SESSION_ID.sync_scope(session.to_string(), || {
        crew.phone_withholds("desk", tool, &input).is_some()
    })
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
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_turn_runs_nothing_on_a_phones_words_until_the_phone_may() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let level = conversing("act", "start_sessions = true, approve = true");
        let b = Boss::new(dir.path(), pool, store, &level).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_classic_bosss_turn_is_held_to_its_phone_and_allows_only_what_the_phone_could() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (overseer, crew, d, _llm) = overseeing(
            &base,
            pool,
            "ok",
            "[oversight]\nenabled = true\nlevel = \"watch\"\n",
            &[],
        )
        .await;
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
        let waiting = asked(&hook_url(&base, s.id).await, "git push --force origin main");
        let pending = eventually("the request", async || d.view(s.id).unwrap().pending).await;
        let ask = json!({ "session_id": s.id, "approval_id": pending.id });
        assert!(withheld(&crew, &dm.id, "crew.approve", ask.clone()));
        assert!(!withheld(&crew, &dm.id, "crew.deny", ask.clone()));
        d.store()
            .phone_change(&person, phone, None, Some(true))
            .await
            .unwrap();
        assert!(!withheld(&crew, &dm.id, "crew.approve", ask));
        assert!(!start(&dm.id));
        d.decide(
            s.id,
            pending.id,
            workforce_desk::model::Decision::Deny,
            Some(By::you()),
        )
        .unwrap();
        assert_eq!(behavior(&waiting.await.unwrap()), "deny");
        d.store()
            .phone_change(&person, phone, None, Some(false))
            .await
            .unwrap();
        crew.phone_turns.lock().clear();
        assert!(!start(&dm.id));

        // Picked up again after a restart: known by the message it answers.
        let mark = format!("desk-relay:phone:{phone}:m1");
        for (text, id) in [
            ("Go on with it", Some(mark.as_str())),
            ("[Approval] r1 was allowed", None),
        ] {
            dm.messages.push(SessionMessage::user(text, id, None, None));
        }
        overseer.sessions.save(&dm).unwrap();
        assert!(start(&dm.id));
        dm.messages
            .push(SessionMessage::user("Now from my desk", None, None, None));
        overseer.sessions.save(&dm).unwrap();
        assert!(!start(&dm.id));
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
            .filter_map(|m| super::super::deliver::phone_of(m.external_id.as_deref()?))
            .collect();
        assert_eq!(marks, [phone]);
    })
    .await;
}
