//! What both stores must do alike: each check runs on SQLite here and on
//! Postgres in [`crate::postgres`]'s tests.

use chrono::{Duration, SubsecRound, Utc};

use crate::{ApprovedDevice, LetIn, PairingStore, SqlitePairingStore};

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
    }
}
