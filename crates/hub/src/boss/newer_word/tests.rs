use chrono::Utc;
use uuid::Uuid;

use super::*;
use crate::boss::store::{MemoryBossStore, NewNotice, NoticeState};
use crate::boss::BossKey;

async fn conversation(store: &MemoryBossStore) -> Uuid {
    let id = Uuid::new_v4();
    store
        .ensure(id, &BossKey::main("desk", "person-1"))
        .await
        .unwrap();
    store.begin_turn(id).await.unwrap();
    id
}

async fn record(
    store: &MemoryBossStore,
    conversation: Uuid,
    kind: NoticeKind,
    about: Option<&str>,
    text: &str,
) -> i64 {
    store
        .record(&NewNotice {
            conversation,
            kind,
            source: "desk".into(),
            about: about.map(String::from),
            dedupe: Uuid::new_v4().to_string(),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn words_the_boss_hasnt_seen_hold_its_action_once_and_are_given_to_its_turn() {
    let store = MemoryBossStore::default();
    let c = conversation(&store).await;
    let since = store.now().await.unwrap();
    let seq = record(
        &store,
        c,
        NoticeKind::Person,
        None,
        "Matt owns that fix, don't build your own",
    )
    .await;
    let s = "session:7f3a".to_string();

    let held = check(&store, c, since, std::slice::from_ref(&s))
        .await
        .unwrap()
        .expect("the person's words hold it");
    assert_eq!(held.len(), 1);
    let said = said("Kingsley", &held.iter().collect::<Vec<_>>());
    assert!(
        said.starts_with("Not sent: Kingsley wrote since you decided this:\nMatt owns that fix"),
        "{said}"
    );
    assert!(said.contains("Decide again"), "{said}");

    let given = store.pending(c, 10).await.unwrap();
    assert!(given.iter().all(|n| n.seq != seq), "given to the turn now");
    let again = store.now().await.unwrap();
    assert_eq!(
        check(&store, c, again, &[s]).await.unwrap(),
        None,
        "its next call, made having read them, goes through"
    );
    let row = store
        .person_words(c, since)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.seq == seq)
        .unwrap();
    assert_eq!(row.state, NoticeState::Given);
    assert_eq!(row.given_turn.as_deref(), Some(turn_id(c, 1).as_str()));
}

#[tokio::test]
async fn words_given_after_the_call_began_hold_it_and_those_seen_before_dont() {
    let store = MemoryBossStore::default();
    let c = conversation(&store).await;
    let seen = record(&store, c, NoticeKind::Person, None, "Ship A first.").await;
    store.give(c, &[seen], &turn_id(c, 1)).await.unwrap();
    let since = store.now().await.unwrap();
    assert_eq!(check(&store, c, since, &[]).await.unwrap(), None);

    let late = record(&store, c, NoticeKind::Person, None, "Actually, B first.").await;
    store
        .give(c, &[late], &format!("{}:1", turn_id(c, 1)))
        .await
        .unwrap();
    let held = check(&store, c, since, &[]).await.unwrap().unwrap();
    assert_eq!(
        held.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [late],
        "given by a follow-up after the call began: the model may not have read it"
    );
}

#[test]
fn what_the_person_did_elsewhere_holds_only_an_action_on_that() {
    let notice = |kind, about: Option<&str>| Notice {
        seq: 1,
        notice: NewNotice {
            conversation: Uuid::nil(),
            kind,
            source: "desk".into(),
            about: about.map(String::from),
            dedupe: "d".into(),
            text: "t".into(),
            at: Utc::now(),
            digest: None,
        },
        recorded_at: Utc::now(),
        state: NoticeState::Pending,
        given_turn: None,
        given_at: None,
        gives: 0,
        done_at: None,
        note: None,
        waited_at: None,
        wait_claimed_at: None,
        ended_well: None,
        phone: None,
    };
    let s = "session:a".to_string();
    let other = [notice(NoticeKind::PersonElsewhere, Some("session:b"))];
    assert!(bearing(&other, std::slice::from_ref(&s)).is_empty());
    let same = [notice(NoticeKind::PersonElsewhere, Some("session:a"))];
    assert_eq!(bearing(&same, std::slice::from_ref(&s)).len(), 1);
    let dm = [notice(NoticeKind::Person, None)];
    assert_eq!(
        bearing(&dm, &[]).len(),
        1,
        "their own words bear on anything"
    );
    let ended = [notice(NoticeKind::TurnEnd, Some("session:a"))];
    assert!(bearing(&ended, &[s]).is_empty());
}
