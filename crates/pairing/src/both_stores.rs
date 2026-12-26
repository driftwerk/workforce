//! What both stores must do alike: each check runs on SQLite here and on
//! Postgres in [`crate::postgres`]'s tests.

use chrono::{Duration, SubsecRound, Utc};

use crate::invite::{INVITE_KEPT_SECS, INVITE_TTL_SECS, MOST_LET_IN};
use crate::{
    ApprovedDevice, DeviceInvite, InvitedJoin, JoinRefused, JoiningPerson, LetIn, PairingStore,
    SqlitePairingStore,
};

pub(crate) fn device(id: &str, let_in: Option<(&str, &str)>) -> ApprovedDevice {
    ApprovedDevice {
        id: id.to_string(),
        device_name: id.to_string(),
        client_id: Some(format!("client-{id}")),
        scopes: vec!["chat".to_string()],
        token_hash: format!("token-{id}"),
        created_at: Utc::now().trunc_subsecs(6),
        last_used: None,
        revoked: false,
        expires_at: None,
        let_in: let_in.map(|(by, key)| LetIn {
            by: by.to_string(),
            key: key.to_string(),
        }),
    }
}

fn works(store: &dyn PairingStore, token_hash: &str) -> bool {
    store
        .validate_device_token_hash(token_hash)
        .unwrap()
        .is_some()
}

/// Nothing that ends the device that let one in leaves that one working.
pub(crate) fn a_device_works_only_while_the_one_that_let_it_in_does(store: &dyn PairingStore) {
    for id in ["mac", "other-mac"] {
        store.register_device(&device(id, None)).unwrap();
        let phone = format!("phone-of-{id}");
        store
            .register_device(&device(&phone, Some((id, "acme"))))
            .unwrap();
    }
    store
        .register_device(&device("orphan", Some(("never-was", "acme"))))
        .unwrap();
    store
        .rotate_device_token("phone-of-mac", "token-new", None)
        .unwrap();
    assert!(works(store, "token-new") && works(store, "token-phone-of-mac"));
    assert!(!works(store, "token-orphan"));

    store.revoke_device("mac").unwrap();
    assert!(!works(store, "token-new") && !works(store, "token-phone-of-mac"));
    assert!(works(store, "token-phone-of-other-mac"));
    let phone = store.get_device_by_id("phone-of-mac").unwrap().unwrap();
    assert!(phone.revoked, "it is listed as ended too");
    let listed = store.list_devices().unwrap();
    assert!(listed.iter().any(|d| d.id == "phone-of-mac" && d.revoked));
    assert!(store
        .find_device_by_client_id("client-phone-of-mac")
        .unwrap()
        .is_none());
}

pub(crate) fn a_device_past_its_time_keeps_what_it_let_in(store: &dyn PairingStore) {
    let mac = ApprovedDevice {
        expires_at: Some(Utc::now() - Duration::days(1)),
        ..device("mac", None)
    };
    store.register_device(&mac).unwrap();
    store
        .register_device(&device("phone", Some(("mac", "acme"))))
        .unwrap();
    assert!(works(store, "token-phone"));
}

pub(crate) fn a_device_paired_again_keeps_what_it_let_in_unless_revoked(store: &dyn PairingStore) {
    store.register_device(&device("mac", None)).unwrap();
    store
        .register_device(&device("phone", Some(("mac", "acme"))))
        .unwrap();
    store.rotate_device_token("mac", "token-2", None).unwrap();
    let again = ApprovedDevice {
        token_hash: "token-3".to_string(),
        ..device("mac", None)
    };
    assert!(store.repair_device(&again).unwrap());
    assert!(works(store, "token-3") && works(store, "token-phone"));
    assert!(!works(store, "token-2") && !works(store, "token-mac"));

    store.revoke_device("mac").unwrap();
    assert!(!store.repair_device(&again).unwrap());
    assert!(!works(store, "token-3") && !works(store, "token-phone"));
}

pub(crate) fn what_a_device_let_in_can_be_revoked_for_good(store: &dyn PairingStore) {
    store.register_device(&device("mac", None)).unwrap();
    for phone in ["one", "two"] {
        store
            .register_device(&device(phone, Some(("mac", phone))))
            .unwrap();
    }
    assert_eq!(store.revoke_let_in_by("mac").unwrap(), 2);
    assert_eq!(store.revoke_let_in_by("mac").unwrap(), 0);
    assert!(works(store, "token-mac"));
    assert!(!works(store, "token-one") && !works(store, "token-two"));

    for secret in ["open", "used"] {
        open(store, secret, "mac", secret);
    }
    let used = join("used", "c", &[]);
    store.join_invited(&used).unwrap().unwrap();
    assert_eq!(store.revoke_let_in_by("mac").unwrap(), 1);
    for secret in ["open", "used"] {
        let refused = store.join_invited(&join(secret, "c", &[])).unwrap();
        assert_eq!(refused.unwrap_err(), JoinRefused::NotInvited, "{secret}");
    }
}

fn invite(secret: &str, by: &str, key: &str) -> DeviceInvite {
    DeviceInvite {
        secret_hash: secret.to_string(),
        let_in: LetIn {
            by: by.to_string(),
            key: key.to_string(),
        },
        person: "sam".to_string(),
        expires_at: Utc::now().trunc_subsecs(6) + Duration::seconds(INVITE_TTL_SECS),
        joined: None,
    }
}

/// `client` joining with `secret` as Sam, who has the devices `mac` and
/// `laptop`, and the phones `phones`.
pub(crate) fn join(secret: &str, client: &str, phones: &[&str]) -> InvitedJoin {
    let ids = |of: &[&str]| of.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    InvitedJoin {
        secret_hash: secret.to_string(),
        client_id: client.to_string(),
        device_name: "Phone".to_string(),
        scopes: vec!["chat".to_string()],
        token_hash: uuid::Uuid::new_v4().to_string(),
        expires_at: Some(Utc::now().trunc_subsecs(6) + Duration::days(30)),
        person: JoiningPerson {
            id: "sam".to_string(),
            devices: ids(&[&["mac", "laptop"], phones].concat()),
            phones: ids(phones),
        },
        now: Utc::now().trunc_subsecs(6),
    }
}

pub(crate) fn open(store: &dyn PairingStore, secret: &str, by: &str, key: &str) {
    let invited = store.keep_invite(&invite(secret, by, key), Utc::now());
    assert!(invited.unwrap().is_some(), "{secret}");
}

pub(crate) fn an_invitation_is_one_devices_and_used_once(store: &dyn PairingStore) {
    let now = Utc::now();
    let first = invite("s1", "mac", "acme");
    let until = store.keep_invite(&first, now).unwrap().unwrap();
    assert_eq!(until, first.expires_at);
    let again = invite("s1", "mac", "acme");
    assert_eq!(
        store.keep_invite(&again, now).unwrap(),
        Some(until),
        "the same one again has the time it had"
    );
    let anothers = DeviceInvite {
        person: "alex".to_string(),
        ..invite("s1", "mac", "acme")
    };
    for other in [
        invite("s1", "laptop", "acme"),
        invite("s1", "mac", "globex"),
        anothers,
    ] {
        assert_eq!(store.keep_invite(&other, now).unwrap(), None);
    }
    let late = until + Duration::seconds(1);
    assert_eq!(store.keep_invite(&again, late).unwrap(), None, "it ran out");
    let next_day = until + Duration::seconds(INVITE_KEPT_SECS + 1);
    store
        .keep_invite(&invite("s2", "mac", "acme"), next_day)
        .unwrap();
    assert!(store.get_invite("s1").unwrap().is_none(), "it is forgotten");

    store.register_device(&device("mac", None)).unwrap();
    open(store, "s3", "mac", "acme");
    let joined = store.join_invited(&join("s3", "c", &[])).unwrap().unwrap();
    assert_eq!(joined.let_in, Some(first.let_in.clone()));
    assert_eq!(
        store
            .keep_invite(&invite("s3", "mac", "acme"), now)
            .unwrap(),
        None,
        "a used one is never opened again"
    );
}

pub(crate) fn a_join_needs_an_open_invitation_and_the_device_that_gave_it(
    store: &dyn PairingStore,
) {
    let refused = |join: &InvitedJoin| store.join_invited(join).unwrap().unwrap_err();
    for id in ["mac", "laptop", "someone-elses"] {
        store.register_device(&device(id, None)).unwrap();
    }
    store
        .register_device(&device("phone", Some(("mac", "acme"))))
        .unwrap();
    assert_eq!(refused(&join("unknown", "c", &[])), JoinRefused::NotInvited);

    open(store, "late", "mac", "acme");
    let late = InvitedJoin {
        now: Utc::now() + Duration::seconds(INVITE_TTL_SECS + 1),
        ..join("late", "c", &[])
    };
    assert_eq!(refused(&late), JoinRefused::NotInvited);

    open(store, "not-sams", "someone-elses", "acme");
    assert_eq!(
        refused(&join("not-sams", "c", &[])),
        JoinRefused::NotInvited
    );
    open(store, "moved", "mac", "acme");
    let mut moved = join("moved", "c", &[]);
    moved.person.id = "alex".to_string();
    assert_eq!(refused(&moved), JoinRefused::NotInvited);
    open(store, "by-a-phone", "phone", "acme");
    let by_a_phone = join("by-a-phone", "c", &["phone"]);
    assert_eq!(refused(&by_a_phone), JoinRefused::NotInvited);

    open(store, "used", "mac", "acme");
    store
        .join_invited(&join("used", "c", &[]))
        .unwrap()
        .unwrap();
    assert_eq!(
        refused(&join("used", "other", &[])),
        JoinRefused::NotInvited
    );

    open(store, "revoked", "mac", "acme");
    store.revoke_device("mac").unwrap();
    assert_eq!(
        refused(&join("revoked", "c2", &[])),
        JoinRefused::NotInvited
    );
    open(store, "expired", "laptop", "acme");
    let past = Some(Utc::now() - Duration::minutes(1));
    store.rotate_device_token("laptop", "t", past).unwrap();
    assert_eq!(
        refused(&join("expired", "c3", &[])),
        JoinRefused::NotInvited
    );
}

pub(crate) fn a_join_whose_answer_was_lost_is_the_same_device_with_a_new_token(
    store: &dyn PairingStore,
) {
    store.register_device(&device("mac", None)).unwrap();
    open(store, "s", "mac", "acme");
    let (first, second) = (join("s", "c", &[]), join("s", "c", &[]));
    let device = store.join_invited(&first).unwrap().unwrap();
    let again = store.join_invited(&second).unwrap().unwrap();
    assert_eq!(again.id, device.id, "though it isn't linked to Sam yet");
    assert!(!works(store, &first.token_hash) && works(store, &second.token_hash));

    store.revoke_device(&device.id).unwrap();
    let third = join("s", "c", &[]);
    let refused = store.join_invited(&third).unwrap().unwrap_err();
    assert_eq!(refused, JoinRefused::NotInvited);
    assert!(!works(store, &second.token_hash) && !works(store, &third.token_hash));

    open(store, "s2", "mac", "acme");
    let anew = store.join_invited(&join("s2", "c", &[])).unwrap().unwrap();
    assert_ne!(anew.id, device.id, "a revoked one never comes back");
}

pub(crate) fn what_was_let_in_as_a_key_ends_with_its_invitations(store: &dyn PairingStore) {
    for id in ["mac", "laptop"] {
        store.register_device(&device(id, None)).unwrap();
    }
    open(store, "used", "mac", "acme");
    let used = join("used", "c", &[]);
    store.join_invited(&used).unwrap().unwrap();
    for (secret, by, key) in [
        ("open", "mac", "acme"),
        ("laptops", "laptop", "acme"),
        ("another", "mac", "globex"),
    ] {
        open(store, secret, by, key);
    }
    let macs = ["mac".to_string(), "laptop".to_string()];
    let under_way = [join("open", "c", &[]), join("laptops", "c", &[])];
    assert_eq!(store.revoke_let_in_as(&macs, "acme").unwrap(), 1);
    for join in under_way {
        let refused = store.join_invited(&join).unwrap();
        assert_eq!(refused.unwrap_err(), JoinRefused::NotInvited);
    }
    assert!(!works(store, &used.token_hash));
    for secret in ["used", "open", "laptops"] {
        let refused = store.join_invited(&join(secret, "c", &[])).unwrap();
        assert_eq!(refused.unwrap_err(), JoinRefused::NotInvited, "{secret}");
    }
    let another = store.join_invited(&join("another", "c", &[])).unwrap();
    assert!(another.is_ok());
}

pub(crate) fn a_device_is_known_by_the_client_it_names_once(store: &dyn PairingStore) {
    for id in ["mac", "laptop"] {
        let unnamed = ApprovedDevice {
            client_id: None,
            ..device(id, None)
        };
        store.register_device(&unnamed).unwrap();
    }
    store.register_device(&device("named", None)).unwrap();
    assert!(store.name_client("mac", "lasting").unwrap());
    let known = || store.find_device_by_client_id("lasting").unwrap().unwrap();
    assert_eq!(known().id, "mac");
    for (id, client) in [
        ("mac", "another"),
        ("laptop", "lasting"),
        ("named", "third"),
    ] {
        assert!(!store.name_client(id, client).unwrap(), "{id}");
    }
    assert_eq!(known().id, "mac");
    store.revoke_device("mac").unwrap();
    assert!(store.name_client("laptop", "lasting").unwrap());
}

pub(crate) fn a_join_takes_no_ones_device(store: &dyn PairingStore) {
    for id in ["mac", "sams-phone", "sams-laptop", "someone-elses"] {
        store.register_device(&device(id, None)).unwrap();
    }
    for taken in ["someone-elses", "sams-laptop"] {
        open(store, taken, "mac", "acme");
        let join = join(taken, &format!("client-{taken}"), &["sams-phone"]);
        assert_eq!(
            store.join_invited(&join).unwrap().unwrap_err(),
            JoinRefused::NotYours
        );
        assert!(works(store, &format!("token-{taken}")));
    }
    open(store, "s", "mac", "acme");
    let own = join("s", "client-sams-phone", &["sams-phone"]);
    let kept = store.join_invited(&own).unwrap().unwrap();
    assert_eq!(kept.id, "sams-phone", "their own keeps its id");
    assert!(kept.let_in.is_some());
    assert!(!works(store, "token-sams-phone"));
}

pub(crate) fn a_person_has_one_device_for_each_key_and_so_many_in_all(store: &dyn PairingStore) {
    for id in ["mac", "laptop"] {
        store.register_device(&device(id, None)).unwrap();
    }
    let joins = |n: usize, by: &str, key: &str| {
        let secret = format!("s{n}");
        open(store, &secret, by, key);
        let join = join(&secret, &format!("c{n}"), &[]);
        store
            .join_invited(&join)
            .unwrap()
            .map(|device| (device.id, join.token_hash))
    };
    let mut tokens: Vec<_> = (0..MOST_LET_IN)
        .map(|n| {
            joins(
                n,
                if n % 2 == 0 { "mac" } else { "laptop" },
                &format!("k{n}"),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(joins(20, "mac", "new").unwrap_err(), JoinRefused::TooMany);

    let (_, replaced) = tokens.remove(1);
    let (_, instead) = joins(21, "mac", "k1").unwrap();
    assert!(!works(store, &replaced) && works(store, &instead));
    assert!(tokens.iter().all(|(_, token)| works(store, token)));

    store.revoke_device(&tokens[0].0).unwrap();
    joins(22, "mac", "new").unwrap();
    let macs = ["mac".to_string(), "laptop".to_string()];
    assert_eq!(store.revoke_let_in_as(&macs, "k1").unwrap(), 1);
    assert_eq!(store.revoke_let_in_as(&macs, "k1").unwrap(), 0);
    let anothers = ["someone-elses".to_string()];
    assert_eq!(store.revoke_let_in_as(&anothers, "new").unwrap(), 0);
    assert!(!works(store, &instead));
}

/// One secret, asked with by many at once: one device has it.
pub(crate) fn a_secret_joined_with_at_once_lets_one_in(store: &(dyn PairingStore + 'static)) {
    store.register_device(&device("mac", None)).unwrap();
    open(store, "s", "mac", "acme");
    let handle = tokio::runtime::Handle::try_current().ok();
    let joined = std::thread::scope(|scope| {
        let asking: Vec<_> = (0..6)
            .map(|n| {
                let handle = handle.clone();
                scope.spawn(move || {
                    let _in = handle.as_ref().map(|h| h.enter());
                    store
                        .join_invited(&join("s", &format!("c{n}"), &[]))
                        .unwrap()
                })
            })
            .collect();
        asking
            .into_iter()
            .map(|asked| asked.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(joined.iter().filter(|j| j.is_ok()).count(), 1, "{joined:?}");
    let live = store.list_devices().unwrap();
    assert_eq!(live.iter().filter(|d| d.let_in.is_some()).count(), 1);
}

/// Whichever comes first, what the Mac let in has ended.
pub(crate) fn a_join_and_an_end_at_once_let_no_one_in(store: &(dyn PairingStore + 'static)) {
    store.register_device(&device("mac", None)).unwrap();
    let handle = tokio::runtime::Handle::try_current().ok();
    for n in 0..20 {
        let secret = format!("s{n}");
        open(store, &secret, "mac", "acme");
        let joining = join(&secret, &format!("c{n}"), &[]);
        std::thread::scope(|scope| {
            for ends in [false, true] {
                let (handle, joining) = (handle.clone(), &joining);
                scope.spawn(move || {
                    let _in = handle.as_ref().map(|h| h.enter());
                    if ends {
                        store.revoke_let_in_by("mac").unwrap();
                    } else {
                        let _ = store.join_invited(joining).unwrap();
                    }
                });
            }
        });
        assert!(!works(store, &joining.token_hash), "{n}");
    }
}

pub(crate) fn a_revoked_device_needs_a_new_invitation(store: &dyn PairingStore) {
    for id in ["mac", "phone"] {
        store.register_device(&device(id, None)).unwrap();
    }
    let client = "client-phone";
    let joins = |secret: &str, client: &str, phones: &[&str]| {
        store.join_invited(&join(secret, client, phones)).unwrap()
    };
    open(store, "as it was", "mac", "acme");
    store.revoke_device("phone").unwrap();
    let refused = joins("as it was", client, &["phone"]);
    assert_eq!(refused.unwrap_err(), JoinRefused::NotInvited);
    open(store, "new", "mac", "acme");
    let phone = joins("new", client, &[]).unwrap().id;

    for (secret, key) in [("its own", "acme"), ("another", "globex")] {
        open(store, secret, "mac", key);
    }
    store.revoke_device(&phone).unwrap();
    for (secret, client) in [
        ("its own", client),
        ("its own", "by another name"),
        ("another", client),
    ] {
        let refused = joins(secret, client, &[]);
        assert_eq!(refused.unwrap_err(), JoinRefused::NotInvited, "{secret}");
    }
    open(store, "newer", "mac", "acme");
    assert!(joins("newer", client, &[]).is_ok());
    assert!(joins("another", "another phone", &[]).is_ok());
}

/// Each check of this module by name, on a store of its own.
macro_rules! on_sqlite {
    ($($check:ident)+) => { $(
        #[test]
        fn $check() {
            super::$check(&SqlitePairingStore::in_memory().unwrap());
        }
    )+ };
}

mod sqlite {
    use super::*;

    on_sqlite! {
        a_device_works_only_while_the_one_that_let_it_in_does
        a_device_past_its_time_keeps_what_it_let_in
        a_device_paired_again_keeps_what_it_let_in_unless_revoked
        what_a_device_let_in_can_be_revoked_for_good
        an_invitation_is_one_devices_and_used_once
        a_join_needs_an_open_invitation_and_the_device_that_gave_it
        a_join_whose_answer_was_lost_is_the_same_device_with_a_new_token
        what_was_let_in_as_a_key_ends_with_its_invitations
        a_device_is_known_by_the_client_it_names_once
        a_join_takes_no_ones_device
        a_person_has_one_device_for_each_key_and_so_many_in_all
        a_secret_joined_with_at_once_lets_one_in
        a_join_and_an_end_at_once_let_no_one_in
        a_revoked_device_needs_a_new_invitation
    }
}
