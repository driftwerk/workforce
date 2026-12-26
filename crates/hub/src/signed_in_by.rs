//! What an open WebSocket is signed in by: a paired device's own token. It is
//! looked at while the socket is open, and the socket goes with it. A turn
//! the socket began goes on, as it does when its client leaves.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand::Rng;
use tokio::time::{sleep, Instant};
use workforce_identity::store::IdentityStore;
use workforce_identity::types::IdentityStatus;
use workforce_pairing::DevicePairingService;

/// How long at most between two looks.
const LOOKED_AT: Duration = Duration::from_secs(10);
/// How recent a look will do for traffic that may come fast.
const LATELY: Duration = Duration::from_secs(1);
/// How long a socket stays open while its device can't be read.
const UNREAD_FOR: Duration = Duration::from_secs(5 * 60);

/// The paired device whose token signed a socket in, and whose it then was.
#[derive(Clone)]
pub(crate) struct SignedInBy {
    pairing: Arc<DevicePairingService>,
    people: Option<Arc<dyn IdentityStore>>,
    token_hash: String,
    device_id: String,
    person: Option<String>,
    /// When it was last read.
    read_at: Arc<Mutex<Instant>>,
}

impl std::fmt::Debug for SignedInBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedInBy")
            .field("device_id", &self.device_id)
            .field("person", &self.person)
            .finish_non_exhaustive()
    }
}

impl SignedInBy {
    /// `device_id`, just signed in with `token` as `person`'s.
    pub(crate) fn new(
        pairing: &Arc<DevicePairingService>,
        people: Option<&Arc<dyn IdentityStore>>,
        token: &str,
        device_id: &str,
        person: Option<&str>,
    ) -> Self {
        Self {
            pairing: Arc::clone(pairing),
            people: people.cloned(),
            token_hash: blake3::hash(token.as_bytes()).to_hex().to_string(),
            device_id: device_id.to_owned(),
            person: person.map(str::to_owned),
            read_at: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn holds(&self) -> eyre::Result<bool> {
        let device = self.pairing.device_of_token_hash(&self.token_hash)?;
        if device.is_none_or(|device| device.id != self.device_id) {
            return Ok(false);
        }
        let Some(people) = self.people.as_deref() else {
            return Ok(true);
        };
        let holder = crate::device_link::try_holder_of(people, &self.device_id)?;
        Ok(match (&holder, &self.person) {
            (Some(holder), Some(person)) => {
                holder.id.to_string() == *person && holder.status != IdentityStatus::Suspended
            }
            (None, None) => true,
            _ => false,
        })
    }

    /// Whether its token still signs in the same device, as the same person's.
    /// A store that can't be read says nothing of it, for so long.
    pub(crate) async fn still_holds(&self) -> bool {
        let this = self.clone();
        let read = tokio::task::spawn_blocking(move || this.holds()).await;
        let holds = match read.map_err(eyre::Report::from).flatten() {
            Ok(holds) => {
                *self.read_at.lock() = Instant::now();
                holds
            }
            Err(e) => {
                tracing::warn!(error = %e, "An open WebSocket's device couldn't be read");
                self.read_at.lock().elapsed() < UNREAD_FOR
            }
        };
        if !holds {
            tracing::info!(device_id = %self.device_id, "Closing a WebSocket with its device");
        }
        holds
    }

    /// [`Self::still_holds`], or did a moment ago.
    pub(crate) async fn held_lately(&self) -> bool {
        let is_recent = self.read_at.lock().elapsed() < LATELY;
        is_recent || self.still_holds().await
    }
}

/// Returns once what `signed_in` a socket holds no more: never without any.
/// Sockets opened together are looked at apart.
pub(crate) async fn over(signed_in: Option<&SignedInBy>) {
    let Some(by) = signed_in else {
        return std::future::pending().await;
    };
    loop {
        let next = LOOKED_AT.mul_f64(rand::thread_rng().gen_range(0.5..1.0));
        sleep(next).await;
        if !by.still_holds().await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use workforce_identity::sqlite::SqliteIdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};
    use workforce_pairing::{ApprovedDevice, PairingConfig, PairingStore, SqlitePairingStore};

    use super::*;

    struct Stores {
        devices: Arc<dyn PairingStore>,
        people: Arc<dyn IdentityStore>,
    }

    fn hash(token: &str) -> String {
        blake3::hash(token.as_bytes()).to_hex().to_string()
    }

    fn link(device: &str) -> String {
        format!("desktop_device:{device}")
    }

    impl Stores {
        fn pair(&self, id: &str, token: &str) {
            self.devices
                .register_device(&ApprovedDevice {
                    id: id.into(),
                    device_name: id.into(),
                    client_id: None,
                    scopes: crate::jwt::device_scopes(),
                    token_hash: hash(token),
                    created_at: chrono::Utc::now(),
                    last_used: None,
                    revoked: false,
                    expires_at: None,
                })
                .unwrap();
        }

        fn person_with(&self, device: &str) -> Identity {
            let sam = Identity::new("Sam", IdentityRole::Member)
                .with_linked_id(link(device), device.to_owned());
            self.people.create(&sam).unwrap();
            sam
        }

        fn signed_in(&self, device: &str, token: &str, person: Option<&Identity>) -> SignedInBy {
            let config = PairingConfig {
                device_pairing_enabled: true,
                ..Default::default()
            };
            let pairing = DevicePairingService::new(Arc::clone(&self.devices), config);
            let person = person.map(|p| p.id.to_string());
            SignedInBy::new(
                &Arc::new(pairing),
                Some(&self.people),
                token,
                device,
                person.as_deref(),
            )
        }
    }

    fn a_token(stores: &Stores) {
        stores.pair("mac", "t1");
        let sam = stores.person_with("mac");
        let first = stores.signed_in("mac", "t1", Some(&sam));
        assert!(first.holds().unwrap());

        let renew = |token: &str| {
            let renewed = stores
                .devices
                .rotate_device_token("mac", &hash(token), None);
            renewed.unwrap();
        };
        renew("t2");
        assert!(first.holds().unwrap());
        let second = stores.signed_in("mac", "t2", Some(&sam));
        renew("t3");
        assert!(!first.holds().unwrap() && second.holds().unwrap());

        let third = stores.signed_in("mac", "t3", Some(&sam));
        stores.devices.revoke_device("mac").unwrap();
        stores.pair("mac", "t4");
        assert!(!second.holds().unwrap() && !third.holds().unwrap());
        assert!(stores.signed_in("mac", "t4", Some(&sam)).holds().unwrap());
    }

    fn a_person(stores: &Stores) {
        stores.pair("phone", "p1");
        let no_ones = stores.signed_in("phone", "p1", None);
        assert!(no_ones.holds().unwrap());
        let mut sam = stores.person_with("phone");
        assert!(!no_ones.holds().unwrap());

        let sams = stores.signed_in("phone", "p1", Some(&sam));
        assert!(sams.holds().unwrap());
        for (status, holds) in [
            (IdentityStatus::Suspended, false),
            (IdentityStatus::Active, true),
        ] {
            sam.status = status;
            stores.people.update(&sam).unwrap();
            assert_eq!(sams.holds().unwrap(), holds);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tokens_and_people() {
        let stores = Stores {
            devices: Arc::new(SqlitePairingStore::in_memory().unwrap()),
            people: Arc::new(SqliteIdentityStore::in_memory().unwrap()),
        };
        a_token(&stores);
        a_person(&stores);
    }

    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread")]
    async fn tokens_and_people_in_postgres() {
        use workforce_identity::postgres::PostgresIdentityStore;
        use workforce_pairing::postgres::PostgresPairingStore;

        workforce_postgres::test_support::with_test_database(|config| async move {
            let stores = Stores {
                devices: PostgresPairingStore::new(&config).await.unwrap(),
                people: PostgresIdentityStore::new(&config).await.unwrap(),
            };
            a_token(&stores);
            a_person(&stores);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn while_it_cannot_be_read() {
        for (file, broken, mended) in [
            (
                "devices.db",
                "UPDATE approved_devices SET created_at = x'00'",
                "UPDATE approved_devices SET created_at = '2026-01-01T00:00:00Z'",
            ),
            (
                "people.db",
                "UPDATE identities SET created_at = x'00'",
                "UPDATE identities SET created_at = '2026-01-01T00:00:00Z'",
            ),
        ] {
            let data = tempfile::tempdir().unwrap();
            let stores = Stores {
                devices: Arc::new(
                    SqlitePairingStore::open(&data.path().join("devices.db")).unwrap(),
                ),
                people: Arc::new(SqliteIdentityStore::new(data.path().join("people.db")).unwrap()),
            };
            stores.pair("mac", "t1");
            let sam = stores.person_with("mac");
            let by = stores.signed_in("mac", "t1", Some(&sam));
            let change = |sql: &str| {
                let db = rusqlite::Connection::open(data.path().join(file)).unwrap();
                assert_eq!(db.execute(sql, []).unwrap(), 1);
            };
            let a_while = UNREAD_FOR - Duration::from_secs(1);

            change(broken);
            assert!(by.holds().is_err(), "{file}");
            tokio::time::advance(a_while).await;
            assert!(by.still_holds().await, "{file}");
            change(mended);
            assert!(by.still_holds().await, "{file}");
            change(broken);
            tokio::time::advance(a_while).await;
            assert!(by.still_holds().await, "{file}");
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(!by.still_holds().await, "{file}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_a_moment_ago_will_do() {
        let stores = Stores {
            devices: Arc::new(SqlitePairingStore::in_memory().unwrap()),
            people: Arc::new(SqliteIdentityStore::in_memory().unwrap()),
        };
        stores.pair("mac", "t1");
        let by = stores.signed_in("mac", "t1", None);
        stores.devices.revoke_device("mac").unwrap();
        assert!(by.held_lately().await);
        tokio::time::advance(LATELY).await;
        assert!(!by.held_lately().await);
    }
}
