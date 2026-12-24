//! Two ends of the link, talking through nothing but the bytes they give.

use std::time::{Duration, Instant};

use bytes::Bytes;
use uuid::Uuid;
use workforce_phone_link::{
    Access, Admission, ApprovalKey, Connection, Event, Hello, Introduction, LinkError, LinkKeys,
    Paired, Priority, PublicKey, RoomId, Secret, Welcome, Who, Words, WINDOW,
};

const ROOM: RoomId = RoomId([1; 32]);

struct Ends {
    phone: LinkKeys,
    computer: LinkKeys,
}

fn ends() -> Ends {
    Ends {
        phone: LinkKeys::generate().unwrap(),
        computer: LinkKeys::generate().unwrap(),
    }
}

fn hello() -> Hello {
    Hello {
        protocol: 1,
        features: vec!["terminal".into()],
    }
}

fn ready() -> Welcome {
    Welcome::Ready {
        protocol: 1,
        features: Vec::new(),
        computer: None,
        may_run: false,
        paired: None,
    }
}

/// Everything `from` has to send at `now`.
fn sent(from: &mut Connection, now: Instant) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| from.outgoing(now).unwrap()).collect()
}

fn pass(from: &mut Connection, to: &mut Connection, now: Instant) -> Result<Vec<Event>, LinkError> {
    sent(from, now)
        .iter()
        .filter_map(|message| to.receive(message, now).transpose())
        .collect()
}

/// Passes messages both ways until neither end has any: what happened on the
/// phone, and on the computer.
fn talk(
    phone: &mut Connection,
    computer: &mut Connection,
) -> Result<(Vec<Event>, Vec<Event>), LinkError> {
    let now = Instant::now();
    let (mut on_phone, mut on_computer) = (Vec::new(), Vec::new());
    for _ in 0..4 {
        on_computer.extend(pass(phone, computer, now)?);
        on_phone.extend(pass(computer, phone, now)?);
    }
    Ok((on_phone, on_computer))
}

fn known(ends: &Ends, id: Uuid) -> (Connection, Connection) {
    let phone = Connection::dial(
        &ROOM,
        &ends.phone,
        &ends.computer.public(),
        &Access::Paired { phone: id },
        &hello(),
    )
    .unwrap();
    let computer = Connection::answer(
        &ROOM,
        &ends.computer,
        &Admission::Paired {
            phone: id,
            key: ends.phone.public(),
        },
    )
    .unwrap();
    (phone, computer)
}

fn connected() -> (Connection, Connection) {
    let (mut phone, mut computer) = known(&ends(), Uuid::new_v4());
    talk(&mut phone, &mut computer).unwrap();
    computer.welcome(&ready()).unwrap();
    talk(&mut phone, &mut computer).unwrap();
    (phone, computer)
}

fn offered(ends: &Ends, shown: &Secret, scanned: &Secret) -> (Connection, Connection) {
    let offer = Uuid::new_v4();
    let mut point = [2; 65];
    point[0] = 4;
    let phone = Connection::dial(
        &ROOM,
        &ends.phone,
        &ends.computer.public(),
        &Access::Offer {
            offer,
            secret: scanned.clone(),
            introduction: Introduction {
                name: "A phone".into(),
                approval_key: Some(ApprovalKey::try_from(point).unwrap()),
            },
        },
        &hello(),
    )
    .unwrap();
    let computer = Connection::answer(
        &ROOM,
        &ends.computer,
        &Admission::Offer {
            offer,
            key: shown.offer_key(),
        },
    )
    .unwrap();
    (phone, computer)
}

#[test]
fn a_phone_pairs_and_both_screens_show_the_same_words() {
    let ends = ends();
    let secret = Secret::generate();
    let (mut phone, mut computer) = offered(&ends, &secret, &secret);
    let (on_phone, on_computer) = talk(&mut phone, &mut computer).unwrap();

    let [Event::Words(theirs)] = on_phone.as_slice() else {
        panic!("{on_phone:?}");
    };
    let [Event::Introduced {
        key,
        introduction,
        words,
        hello: greeting,
    }] = on_computer.as_slice()
    else {
        panic!("{on_computer:?}");
    };
    assert_eq!(theirs, words);
    assert_eq!(*key, ends.phone.public());
    assert_eq!(introduction.name, "A phone");
    assert!(introduction.approval_key.is_some());
    assert_eq!(*greeting, hello());

    assert_eq!(
        computer.welcome(&ready()),
        Err(LinkError::WrongWelcome),
        "only a paired phone is let in without being given what it keeps"
    );
    let id = Uuid::new_v4();
    let pass = Secret::generate();
    computer
        .welcome(&Welcome::Ready {
            protocol: 1,
            features: Vec::new(),
            computer: None,
            may_run: false,
            paired: Some(Paired {
                phone: id,
                pass: pass.clone(),
            }),
        })
        .unwrap();
    let (on_phone, _) = talk(&mut phone, &mut computer).unwrap();
    let [Event::Welcomed(Welcome::Ready {
        paired: Some(paired),
        ..
    })] = on_phone.as_slice()
    else {
        panic!("{on_phone:?}");
    };
    assert_eq!(paired.phone, id);
    assert_eq!(paired.pass.hash(), pass.hash());
}

#[test]
fn another_phone_with_the_same_code_shows_other_words() {
    let secret = Secret::generate();
    let computer_keys = LinkKeys::generate().unwrap();
    let words = || -> Words {
        let ends = Ends {
            phone: LinkKeys::generate().unwrap(),
            computer: computer_keys.clone(),
        };
        let (mut phone, mut computer) = offered(&ends, &secret, &secret);
        match talk(&mut phone, &mut computer).unwrap().0.as_slice() {
            [Event::Words(words)] => *words,
            other => panic!("{other:?}"),
        }
    };
    assert_ne!(words(), words());
}

/// Whoever holds a photographed code can hold back the last message of the
/// handshake and choose it at leisure, but the words come from what the
/// computer adds once it has it: the same message never gives the same words.
#[test]
fn the_words_cant_be_chosen_by_the_phone() {
    let ends = ends();
    let secret = Secret::generate();
    let now = Instant::now();
    let (mut phone, mut computer) = offered(&ends, &secret, &secret);
    pass(&mut phone, &mut computer, now).unwrap();
    assert!(pass(&mut computer, &mut phone, now).unwrap().is_empty());
    let last = phone.outgoing(now).unwrap().unwrap();
    assert!(
        pass(&mut computer, &mut phone, now).unwrap().is_empty(),
        "the phone has no words while the computer lacks its last message"
    );
    computer.receive(&last, now).unwrap();
    assert!(
        pass(&mut computer, &mut phone, now).unwrap().is_empty(),
        "nor before the computer has told its caller of the phone"
    );
    let introduced = pass(&mut phone, &mut computer, now).unwrap();
    assert!(matches!(introduced.as_slice(), [Event::Introduced { .. }]));
    let events = pass(&mut computer, &mut phone, now).unwrap();
    assert!(matches!(events.as_slice(), [Event::Words(_)]));
}

#[test]
fn a_wrong_code_never_introduces_a_phone() {
    let (mut phone, mut computer) = offered(&ends(), &Secret::generate(), &Secret::generate());
    assert!(matches!(
        talk(&mut phone, &mut computer),
        Err(LinkError::Noise(_))
    ));
    assert_eq!(
        computer.receive(&[0; 64], Instant::now()).unwrap_err(),
        LinkError::Over
    );
}

#[test]
fn a_paired_phone_comes_back() {
    let (mut phone, mut computer) = known(&ends(), Uuid::new_v4());
    let (on_phone, on_computer) = talk(&mut phone, &mut computer).unwrap();
    assert!(on_phone.is_empty(), "no words the second time");
    assert!(matches!(on_computer.as_slice(), [Event::Greeted(_)]));
    assert_eq!(
        phone.open(Priority::Normal, Bytes::new()).unwrap_err(),
        LinkError::NotReady
    );
    let paired = Welcome::Ready {
        protocol: 1,
        features: Vec::new(),
        computer: None,
        may_run: false,
        paired: Some(Paired {
            phone: Uuid::new_v4(),
            pass: Secret::generate(),
        }),
    };
    assert_eq!(computer.welcome(&paired), Err(LinkError::WrongWelcome));
    computer.welcome(&ready()).unwrap();
    assert_eq!(computer.welcome(&ready()), Err(LinkError::NotReady));
    let (on_phone, _) = talk(&mut phone, &mut computer).unwrap();
    assert!(matches!(
        on_phone.as_slice(),
        [Event::Welcomed(Welcome::Ready { paired: None, .. })]
    ));
    assert!(phone.open(Priority::Normal, Bytes::new()).is_ok());
}

#[test]
fn anyone_or_anywhere_else_fails_the_handshake() {
    let ends = ends();
    let id = Uuid::new_v4();
    let fails = |room: RoomId, named: Uuid, key: PublicKey, computer: &LinkKeys| {
        let (mut phone, _) = known(&ends, id);
        let admission = Admission::Paired { phone: named, key };
        let mut computer = Connection::answer(&room, computer, &admission).unwrap();
        talk(&mut phone, &mut computer).is_err()
    };
    let stranger = LinkKeys::generate().unwrap();
    let key = ends.phone.public();
    assert!(!fails(ROOM, id, key, &ends.computer));
    assert!(fails(ROOM, id, stranger.public(), &ends.computer), "phone");
    assert!(fails(ROOM, id, key, &stranger), "computer");
    assert!(fails(ROOM, Uuid::new_v4(), key, &ends.computer), "name");
    assert!(fails(RoomId([2; 32]), id, key, &ends.computer), "room");
}

#[test]
fn an_offer_is_not_a_phone() {
    let id = Uuid::new_v4();
    assert_ne!(Who::Phone(id), Who::Offer(id));
    assert_eq!(Access::Paired { phone: id }.who(), Who::Phone(id));
}

/// The relay can send a recording again. It gets an answer it can't read,
/// and the computer never takes it for the phone.
#[test]
fn a_recorded_opening_never_greets() {
    let ends = ends();
    let id = Uuid::new_v4();
    let now = Instant::now();
    let (mut phone, mut computer) = known(&ends, id);
    let opening = sent(&mut phone, now);
    pass(&mut computer, &mut phone, now).unwrap();
    for message in &opening {
        computer.receive(message, now).unwrap();
    }
    pass(&mut computer, &mut phone, now).unwrap();
    let greeting = sent(&mut phone, now);

    let (_, mut again) = known(&ends, id);
    assert!(opening
        .iter()
        .all(|message| again.receive(message, now).unwrap().is_none()));
    assert_eq!(again.welcome(&ready()), Err(LinkError::NotReady));
    assert!(again.receive(&greeting[0], Instant::now()).is_err());
}

#[test]
fn a_phone_turned_away_hears_why_and_nothing_else() {
    for welcome in [
        Welcome::Declined,
        Welcome::Removed,
        Welcome::UpdatePhone,
        Welcome::UpdateComputer,
    ] {
        let (mut phone, mut computer) = known(&ends(), Uuid::new_v4());
        talk(&mut phone, &mut computer).unwrap();
        computer.welcome(&welcome).unwrap();
        let (on_phone, _) = talk(&mut phone, &mut computer).unwrap();
        let [Event::Welcomed(heard)] = on_phone.as_slice() else {
            panic!("{on_phone:?}");
        };
        assert_eq!(format!("{heard:?}"), format!("{welcome:?}"));
        for end in [&mut phone, &mut computer] {
            assert_eq!(
                end.open(Priority::Normal, Bytes::new()).unwrap_err(),
                LinkError::NotReady
            );
        }
    }
}

#[test]
fn only_a_removed_phone_says_that_it_erased_itself_and_once() {
    let (mut phone, mut computer) = known(&ends(), Uuid::new_v4());
    assert_eq!(phone.erased(), Err(LinkError::NotReady), "not told yet");
    talk(&mut phone, &mut computer).unwrap();
    computer.welcome(&Welcome::Removed).unwrap();
    let (_, before) = talk(&mut phone, &mut computer).unwrap();
    assert!(before.is_empty(), "having been told isn't enough");
    assert_eq!(computer.erased(), Err(LinkError::NotReady));
    phone.erased().unwrap();
    let (_, on_computer) = talk(&mut phone, &mut computer).unwrap();
    assert!(matches!(on_computer.as_slice(), [Event::Erased]));
    assert_eq!(phone.erased(), Err(LinkError::NotReady));

    for welcome in [ready(), Welcome::Declined, Welcome::UpdatePhone] {
        let (mut phone, mut computer) = known(&ends(), Uuid::new_v4());
        talk(&mut phone, &mut computer).unwrap();
        computer.welcome(&welcome).unwrap();
        talk(&mut phone, &mut computer).unwrap();
        assert_eq!(phone.erased(), Err(LinkError::NotReady), "{welcome:?}");
    }
}

#[test]
fn a_greeting_from_a_newer_version_still_reads() {
    let hello: Hello = serde_json::from_str(r#"{"protocol":9,"later":true}"#).unwrap();
    assert_eq!(hello.protocol, 9);
    let ready = r#"{"kind":"ready","protocol":9,"later":true}"#;
    assert!(serde_json::from_str::<Welcome>(ready).is_ok());
}

#[test]
fn a_long_answer_crosses_a_change_of_keys() {
    let (mut phone, mut computer) = connected();
    let mut now = Instant::now();
    let stream = phone.open(Priority::Bulk, "GET /".into()).unwrap();
    pass(&mut phone, &mut computer, now).unwrap();
    let (mut gone, mut arrived, mut changes) = (0, 0, 0);
    for _ in 0..12 {
        let length = computer.capacity(stream);
        assert!(length >= WINDOW / 2);
        computer.send(stream, vec![5; length].into()).unwrap();
        gone += length;
        for message in sent(&mut computer, now) {
            match phone.receive(&message, now).unwrap() {
                Some(Event::Data(stream, data)) => {
                    arrived += data.len();
                    phone.took(stream, data.len());
                }
                None => changes += 1,
                other => panic!("{other:?}"),
            }
        }
        pass(&mut phone, &mut computer, now).unwrap();
        now += Duration::from_secs(20 * 60);
    }
    assert_eq!(arrived, gone);
    assert_eq!(changes, 3, "a new key for each hour");
}

#[test]
fn nothing_readable_leaves_either_end() {
    const SECRET: &[u8] = b"the plan for thursday";
    let (mut phone, mut computer) = connected();
    let now = Instant::now();
    let stream = phone
        .open(Priority::Urgent, Bytes::from_static(SECRET))
        .unwrap();
    phone.send(stream, Bytes::from_static(SECRET)).unwrap();
    let asked = sent(&mut phone, now);
    for message in &asked {
        computer.receive(message, now).unwrap();
    }
    computer.send(stream, Bytes::from_static(SECRET)).unwrap();
    let answered = sent(&mut computer, now);
    assert_eq!((asked.len(), answered.len()), (2, 1));
    assert!(asked
        .iter()
        .chain(&answered)
        .all(|message| !message.windows(6).any(|part| SECRET.starts_with(part))));
}

#[test]
fn one_bad_message_ends_it() {
    let (mut phone, mut computer) = connected();
    let stream = phone.open(Priority::Normal, Bytes::new()).unwrap();
    assert!(computer.receive(&[0; 40], Instant::now()).is_err());
    let good = sent(&mut phone, Instant::now());
    assert_eq!(
        computer.receive(&good[0], Instant::now()).unwrap_err(),
        LinkError::Over
    );
    assert_eq!(computer.send(stream, "late".into()), Err(LinkError::Over));
    assert_eq!(computer.outgoing(Instant::now()), Ok(None));
}

#[test]
fn a_phone_reads_a_welcome_that_says_more_than_it_knows() {
    let mut said = serde_json::to_value(ready()).unwrap();
    said["later"] = serde_json::json!({ "more": true });
    let Welcome::Ready {
        computer, may_run, ..
    } = serde_json::from_value(said).unwrap()
    else {
        panic!("it is ready");
    };
    assert_eq!((computer, may_run), (None, false));
}
