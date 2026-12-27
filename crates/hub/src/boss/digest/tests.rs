use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use workforce_agent::security::external_content::fenced_in;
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
        headline: format!("{}\n\n  {}", "h".repeat(10), "h".repeat(1_000)),
        did: (0..20).map(|n| format!("step {n}")).collect(),
        asks: vec![String::new(), "a".repeat(1_000)],
        next: Some(String::new()),
        ..Digest::default()
    });
    assert!(card.headline.chars().count() <= CARD_HEADLINE_CHARS + 1);
    assert!(
        card.headline.starts_with(&format!("{} h", "h".repeat(10))),
        "one line: {}",
        card.headline
    );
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
    let questioned = |persons: bool, state: DigestState| {
        let mut d = at(Outcome::Finished, persons, false);
        d.turn.facts.questions = vec!["Shall I merge it?".into()];
        TurnDigest { state, ..d }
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
            questioned(true, DigestState::Plain),
            quiet,
            Some(Event::Needs),
        ),
        (questioned(false, DigestState::Plain), quiet, None),
        (questioned(true, DigestState::Digesting), quiet, None),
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
        (
            at(Outcome::Finished, false, false),
            Heed {
                done: true,
                followed: true,
            },
            Some(Event::Followed),
        ),
    ];
    for (n, (d, heed, want)) in cases.into_iter().enumerate() {
        assert_eq!(escalation(&d, heed), want, "case {n}");
    }
    let d = with(at(Outcome::Failed, false, false), made("The build broke."));
    let said = escalated(&d, Event::Failing, "Watch");
    assert!(said.starts_with("Watch, beside you, "), "{said}");
    assert!(said.contains(LABEL), "{said}");
    assert!(
        fenced_in(&said, "The build broke."),
        "the session's words are outside content: {said}"
    );
    assert!(
        said.lines()
            .next()
            .is_some_and(|first| first.contains(&d.turn.id.to_string())),
        "the way to the whole comes first: {said}"
    );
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
    assert!(
        fenced_in(&told, "Which region, the person's call?"),
        "told at once from its facts, fenced as the session's: {told}"
    );

    let shown = carded(store, store.pending(watch.id, 10).await.unwrap())
        .await
        .unwrap();
    assert!(shown[0].notice.text.contains("It asks which region."));
}

/// A light model that never answers.
struct Silent;

#[async_trait]
impl Carding for Silent {
    async fn card(&self, _: &BossKey, _: &str) -> Option<Digest> {
        std::future::pending::<Option<Digest>>().await
    }
}

#[tokio::test]
async fn what_its_facts_say_fails_reaches_main_without_waiting_on_the_light_model() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let store = Arc::clone(&bosses.store);
    let main = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "kingsley"))
        .await
        .unwrap();
    let watch = channels::keep_watch(&bosses, &sessions, &main)
        .await
        .unwrap();
    let d = turn(Outcome::Failed, "The build broke.");
    heard(store.as_ref(), watch.id, &d, NoticeKind::Failed).await;
    let digester = Digester::new(bosses.clone(), Arc::new(Silent), CancellationToken::new());
    let carding = tokio::spawn(async move { digester.pass().await });
    let told = async {
        loop {
            let told: Vec<String> = store
                .pending(main.id, 50)
                .await
                .unwrap()
                .into_iter()
                .filter(|n| n.notice.kind == NoticeKind::Channel)
                .map(|n| n.notice.text)
                .collect();
            if !told.is_empty() {
                return told;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(5), told)
        .await
        .expect("told while the card is still on its way");
    carding.abort();
    let [told] = told.try_into().unwrap();
    assert!(told.contains("failed"), "{told}");
    assert!(fenced_in(&told, "The build broke."), "{told}");
}

#[tokio::test]
async fn a_card_the_light_model_cant_make_is_left_plain_after_its_attempts_and_a_thread_tells_main_nothing(
) {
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
    let side = channels::legacy(&bosses, &sessions, &main, None, "row-1").await;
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

/// A light model that cards each turn as its reply says: blocked when it
/// says so. It counts what it was asked.
#[derive(Default)]
struct Reading {
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Carding for Reading {
    async fn card(&self, _: &BossKey, asked: &str) -> Option<Digest> {
        self.asked.lock().unwrap().push(asked.to_string());
        Some(Digest {
            blockers: asked
                .contains("blocked on CI")
                .then(|| "CI is down".to_string())
                .into_iter()
                .collect(),
            ..made("It moved on.")
        })
    }
}

/// Two replicas on one Postgres: thirty sessions' three turns each reach
/// Watch, each is carded once whichever replica claims it, and main hears
/// only what needs it.
#[tokio::test(flavor = "multi_thread")]
async fn thirty_sessions_turns_are_carded_once_across_replicas_and_main_hears_only_what_needs_it() {
    use crate::boss::store::postgres::PostgresBossStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresBossStore::build_pool,
        |pool| async move {
            let replica = async || {
                Bosses::local(Arc::new(
                    PostgresBossStore::with_pool(pool.clone())
                        .await
                        .expect("store"),
                ) as Arc<dyn BossStore>)
            };
            let (one, two) = (replica().await, replica().await);
            let store = one.store.as_ref();
            let sessions = InMemorySessionStore::new();
            let dm = sessions
                .get_or_create(DESK_CHANNEL, "kingsley", "desk")
                .unwrap();
            let main = store
                .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "kingsley"))
                .await
                .unwrap();
            let watch = channels::keep_watch(&one, &sessions, &main).await.unwrap();
            let now = Utc::now();
            let turns: Vec<NewDigest> = (0..30)
                .flat_map(|s| {
                    let session = Uuid::new_v4();
                    (0..3).map(move |t| {
                        let ended = now + chrono::Duration::seconds(t);
                        let reply = match s % 10 == 0 && t == 2 {
                            true => format!("Session {s} turn {t} is blocked on CI."),
                            false => format!("Session {s} turn {t} is done."),
                        };
                        NewDigest {
                            id: NewDigest::id_of(session, ended),
                            session,
                            ended_at: ended,
                            outcome: Outcome::Finished,
                            facts: Facts {
                                label: format!("Session {s}"),
                                headline: headline(&reply),
                                ..Facts::default()
                            },
                            reply,
                        }
                    })
                })
                .collect();
            for d in &turns {
                store.record_digest(d).await.unwrap();
                let routed = channels::routed(
                    store,
                    NewNotice {
                        conversation: main.id,
                        kind: NoticeKind::TurnEnd,
                        source: "desk".into(),
                        about: Some(format!("session:{}", d.session)),
                        dedupe: format!("turn_end:{}", d.id),
                        text: stub("It ended.", d),
                        at: d.ended_at,
                        digest: Some(d.id),
                    },
                )
                .await;
                assert_eq!(routed.conversation, watch.id, "no channel holds it");
                store.record(&routed).await.unwrap();
            }

            let (a, b) = (Arc::new(Reading::default()), Arc::new(Reading::default()));
            let first = Digester::new(one.clone(), a.clone(), CancellationToken::new());
            let second = Digester::new(two.clone(), b.clone(), CancellationToken::new());
            loop {
                let (x, y) = tokio::join!(first.pass(), second.pass());
                if x.unwrap() + y.unwrap() == 0 {
                    break;
                }
            }

            let asked: Vec<String> = [a, b]
                .iter()
                .flat_map(|r| r.asked.lock().unwrap().clone())
                .collect();
            assert_eq!(asked.len(), 90, "each turn carded once");
            for d in &turns {
                assert_eq!(
                    asked.iter().filter(|q| q.contains(&d.reply)).count(),
                    1,
                    "{}",
                    d.reply
                );
            }
            let ids: Vec<Uuid> = turns.iter().map(|d| d.id).collect();
            let kept = store.digests(&ids).await.unwrap();
            assert_eq!(kept.len(), 90);
            assert!(kept.iter().all(|d| d.state == DigestState::Ready));
            assert_eq!(store.pending(watch.id, 200).await.unwrap().len(), 90);

            let heard = store.pending(main.id, 200).await.unwrap();
            assert!(
                heard.iter().all(|n| n.notice.kind == NoticeKind::Channel),
                "no session's turn reaches main itself"
            );
            assert_eq!(heard.len(), 3, "only the three blocked turns");
            assert!(heard.iter().all(|n| n.notice.text.contains("is blocked")));
        },
    )
    .await;
}
