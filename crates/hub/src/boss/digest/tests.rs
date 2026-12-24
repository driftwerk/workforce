use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionStore};
use workforce_desk::crew::ItemQuestion;

use super::digester::Carding;
use super::*;
use crate::boss::store::{MemoryBossStore, DIGEST_ATTEMPTS};
use crate::boss::{channels, BossKey, Bosses};

const LABEL: &str = "Ticket 3: retry budget";
/// The most characters a notice of a turn end shows, whatever its reply.
const DIGEST_SHOWN: usize = 1_200;

fn turn(outcome: Outcome, reply: &str) -> NewDigest {
    let ended = Utc::now();
    let session = Uuid::new_v4();
    NewDigest {
        id: NewDigest::id_of(session, ended),
        session,
        ended_at: ended,
        outcome,
        reply: reply.into(),
        facts: Facts {
            label: LABEL.into(),
            headline: headline(reply),
            ..Facts::default()
        },
    }
}

fn kept(turn: NewDigest, digest: Option<Digest>) -> TurnDigest {
    TurnDigest {
        reply_chars: i32::try_from(turn.reply.chars().count()).unwrap(),
        state: match digest {
            Some(_) => DigestState::Ready,
            None => DigestState::Pending,
        },
        turn,
        digest,
        claimed_at: None,
        attempts: 0,
        recorded_at: Utc::now(),
    }
}

fn made(headline: &str) -> Digest {
    Digest {
        headline: headline.into(),
        ..Digest::default()
    }
}

#[test]
fn a_change_ends_its_turn_as_its_most_telling_happening() {
    let q = ItemQuestion {
        text: "Merge?".into(),
        options: None,
    };
    assert_eq!(
        outcome(&[Happened::Finished, Happened::Asked(q), Happened::Failed]),
        Some((Outcome::Asked, None))
    );
    assert_eq!(
        outcome(&[Happened::Finished, Happened::Stopped("was lost".into())]),
        Some((Outcome::Stopped, Some("was lost")))
    );
    assert_eq!(
        outcome(&[Happened::Finished, Happened::Failed]),
        Some((Outcome::Failed, None))
    );
    assert_eq!(outcome(&[Happened::PersonSaid("hi".into())]), None);
    assert_eq!(outcome(&[]), None);
}

#[test]
fn a_headline_is_the_first_sentence_with_words_cut_to_its_bound() {
    assert_eq!(headline("\n## Done. Then more."), "Done.");
    assert_eq!(headline("  \n"), NO_REPLY);
    assert!(headline(&"w".repeat(10_000)).chars().count() <= HEADLINE_CHARS + 1);
}

#[test]
fn a_card_the_light_model_makes_is_held_to_its_bounds() {
    let card = bounded(Digest {
        headline: "h".repeat(1_000),
        did: (0..20).map(|n| format!("step {n}")).collect(),
        asks: vec![String::new(), "a".repeat(1_000)],
        next: Some(String::new()),
        ..Digest::default()
    });
    assert!(card.headline.chars().count() <= CARD_HEADLINE_CHARS + 1);
    assert_eq!(card.did.len(), DID);
    assert_eq!(card.asks.len(), 1, "an empty point says nothing");
    assert!(card.asks[0].chars().count() <= ITEM_CHARS + 1);
    assert_eq!(card.next, None);
}

#[tokio::test]
async fn a_notice_of_a_megabyte_turn_stays_short_and_shows_the_card_once_it_is_made() {
    let reply = format!("Shipped the retry budget.\n{}", "z".repeat(1_000_000));
    let d = turn(Outcome::Finished, &reply);
    let store = MemoryBossStore::default();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    heard(&store, main.id, &d, NoticeKind::TurnEnd).await;
    let [n] = store
        .pending(main.id, 10)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let text = n.notice.text.clone();
    assert!(
        text.chars().count() <= DIGEST_SHOWN,
        "{}",
        text.chars().count()
    );
    assert!(!text.contains(&"z".repeat(200)));
    assert!(text.contains(&format!("\"digest_id\":\"{}\"", d.id)));

    assert_eq!(render(&n, &kept(d.clone(), None)), text, "plain till made");
    let shown = render(&n, &kept(d.clone(), Some(made("The budget ships."))));
    assert!(shown.contains("The budget ships."), "{shown}");
    assert!(!shown.contains("Questions:"), "{shown}");
    assert!(
        shown.chars().count() <= DIGEST_SHOWN,
        "{}",
        shown.chars().count()
    );
    assert_eq!(
        whole(d.id, 0),
        "It ended with no reply Desk heard.",
        "a turn with no words says so"
    );
}

#[test]
fn only_what_needs_the_person_or_changes_the_plan_reaches_main() {
    let at = |outcome: Outcome, persons: bool, by_person: bool| {
        let mut d = turn(outcome, "It happened.");
        d.facts.persons = persons;
        d.facts.by_person = by_person;
        kept(d, None)
    };
    let with = |d: TurnDigest, card: Digest| TurnDigest {
        digest: Some(card),
        state: DigestState::Ready,
        ..d
    };
    let quiet = Heed::default();
    let cases = [
        (at(Outcome::Finished, false, false), quiet, None),
        (at(Outcome::Asked, false, false), quiet, None),
        (at(Outcome::Asked, true, false), quiet, Some(Event::Needs)),
        (
            at(Outcome::Failed, false, false),
            quiet,
            Some(Event::Failing),
        ),
        (
            at(Outcome::Stopped, false, false),
            quiet,
            Some(Event::Failing),
        ),
        (at(Outcome::Stopped, false, true), quiet, None),
        (
            with(
                at(Outcome::Finished, false, false),
                Digest {
                    asks: vec!["The user must pick a region".into()],
                    ..made("Asks")
                },
            ),
            quiet,
            Some(Event::Needs),
        ),
        (
            with(
                at(Outcome::Finished, false, false),
                Digest {
                    blockers: vec!["CI is down".into()],
                    ..made("Blocked")
                },
            ),
            quiet,
            Some(Event::Blocked),
        ),
        (
            at(Outcome::Finished, false, false),
            Heed {
                done: true,
                followed: false,
            },
            Some(Event::Closed),
        ),
        (
            with(
                at(Outcome::Finished, false, false),
                Digest {
                    next: Some("Deploy it".into()),
                    ..made("More")
                },
            ),
            Heed {
                done: true,
                followed: false,
            },
            None,
        ),
        (
            at(Outcome::Finished, false, false),
            Heed {
                done: false,
                followed: true,
            },
            Some(Event::Followed),
        ),
    ];
    for (n, (d, heed, want)) in cases.into_iter().enumerate() {
        assert_eq!(escalation(&d, heed), want, "case {n}");
    }
    let d = with(at(Outcome::Failed, false, false), made("The build broke."));
    let said = escalated(&d, Event::Failing);
    assert!(
        said.contains(LABEL) && said.contains("The build broke."),
        "{said}"
    );
    assert!(said.contains(&d.turn.id.to_string()), "{said}");
}

/// A light model that answers as it was set to, counting what it was asked.
#[derive(Default)]
struct Stub {
    card: Option<Digest>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Carding for Stub {
    async fn card(&self, _: &BossKey, asked: &str) -> Option<Digest> {
        self.asked.lock().unwrap().push(asked.to_string());
        self.card.clone()
    }
}

async fn heard(store: &dyn BossStore, c: Uuid, d: &NewDigest, kind: NoticeKind) {
    store.record_digest(d).await.unwrap();
    store
        .record(&NewNotice {
            conversation: c,
            kind,
            source: "desk".into(),
            about: Some(format!("session:{}", d.session)),
            dedupe: format!("t:{}", d.id),
            text: stub("It ended.", d),
            at: d.ended_at,
            digest: Some(d.id),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_digester_makes_each_card_once_and_watch_tells_main_what_needs_the_person() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let store = bosses.store.as_ref();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let main = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let watch = channels::keep_watch(&bosses, &sessions, &main)
        .await
        .unwrap();
    let mut d = turn(Outcome::Asked, "Which region, the person's call?");
    d.facts.persons = true;
    heard(store, watch.id, &d, NoticeKind::Asked).await;

    let carding = Arc::new(Stub {
        card: Some(made("It asks which region.")),
        ..Stub::default()
    });
    let digester = Digester::new(bosses.clone(), carding.clone(), CancellationToken::new());
    assert_eq!(digester.pass().await.unwrap(), 1);
    assert_eq!(digester.pass().await.unwrap(), 0, "made once");
    let asked = carding.asked.lock().unwrap().clone();
    let [asked] = asked.try_into().unwrap();
    assert!(asked.contains(&reported(&d.reply, &format!("session {LABEL}"))));

    let [card] = store.digests(&[d.id]).await.unwrap().try_into().unwrap();
    assert_eq!(card.state, DigestState::Ready);
    assert_eq!(card.digest, Some(made("It asks which region.")));
    let told: Vec<String> = store
        .pending(main.id, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::Channel)
        .map(|n| n.notice.text)
        .collect();
    let [told] = told.try_into().unwrap();
    assert!(told.contains("needs the person"), "{told}");
    assert!(told.contains("It asks which region."), "{told}");

    let shown = carded(store, store.pending(watch.id, 10).await.unwrap())
        .await
        .unwrap();
    assert!(shown[0].notice.text.contains("It asks which region."));
}

#[tokio::test]
async fn a_card_the_light_model_cant_make_is_left_plain_after_its_attempts_and_a_thread_tells_main_nothing(
) {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let store = bosses.store.as_ref();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let side = channels::thread(&bosses, &sessions, &main, Uuid::new_v4(), "row-1")
        .await
        .unwrap();
    let d = turn(Outcome::Failed, "The build broke.");
    heard(store, side.id, &d, NoticeKind::Failed).await;
    let carding = Arc::new(Stub::default());
    let digester = Digester::new(bosses.clone(), carding.clone(), CancellationToken::new());
    for _ in 0..DIGEST_ATTEMPTS {
        digester.pass().await.unwrap();
    }
    let [left] = store.digests(&[d.id]).await.unwrap().try_into().unwrap();
    assert_eq!(left.state, DigestState::Plain);
    assert_eq!(left.digest, None);
    assert_eq!(digester.pass().await.unwrap(), 0, "plain is settled");
    assert_eq!(
        carding.asked.lock().unwrap().len(),
        usize::try_from(DIGEST_ATTEMPTS).unwrap()
    );
    assert!(
        store
            .pending(main.id, 50)
            .await
            .unwrap()
            .iter()
            .all(|n| n.notice.kind != NoticeKind::Channel),
        "a thread, the person's own place, tells main nothing"
    );
}

#[tokio::test]
async fn a_round_waits_for_cards_on_their_way_but_never_on_the_person() {
    let store = MemoryBossStore::default();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let d = turn(Outcome::Finished, "Done.");
    heard(&store, main.id, &d, NoticeKind::TurnEnd).await;
    let pending = store.pending(main.id, 10).await.unwrap();
    let left = awaiting(&store, &pending).await.unwrap().expect("it waits");
    assert!(left <= DIGEST_WAIT && !left.is_zero(), "{left:?}");

    let kept_now: HashMap<Uuid, TurnDigest> = store
        .digests(&[d.id])
        .await
        .unwrap()
        .into_iter()
        .map(|t| (t.turn.id, t))
        .collect();
    let later = pending[0].recorded_at + chrono::Duration::seconds(21);
    assert_eq!(waited_for(&pending, &kept_now, later), None, "long enough");

    let mut q = turn(Outcome::Asked, "Which region?");
    q.facts.persons = true;
    heard(&store, main.id, &q, NoticeKind::Asked).await;
    let pending = store.pending(main.id, 10).await.unwrap();
    assert_eq!(awaiting(&store, &pending).await.unwrap(), None);

    let fresh = MemoryBossStore::default();
    let main = fresh
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let d = turn(Outcome::Finished, "Done.");
    heard(&fresh, main.id, &d, NoticeKind::TurnEnd).await;
    let [claimed] = fresh
        .claim_digests(1, Duration::from_secs(60))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    fresh
        .finish_digest(d.id, claimed.claimed_at.unwrap(), Some(&made("Done.")))
        .await
        .unwrap();
    let pending = fresh.pending(main.id, 10).await.unwrap();
    assert_eq!(
        awaiting(&fresh, &pending).await.unwrap(),
        None,
        "its card came"
    );
}
