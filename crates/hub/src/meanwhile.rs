//! An identity store with something done just before it writes, or while it
//! does.

use std::sync::{Arc, Mutex};

use eyre::Result;
use uuid::Uuid;
use workforce_identity::store::{IdentityFilter, IdentityStore, PeopleChange, Whom};
use workforce_identity::types::Identity;
#[cfg(test)]
use workforce_pairing::PairingStore;

type Other = Box<dyn FnOnce(&dyn IdentityStore) + Send>;
type During = Box<dyn FnOnce() -> Result<()> + Send>;

pub struct Meanwhile {
    store: Arc<dyn IdentityStore>,
    other: Mutex<Option<Other>>,
    during: Mutex<Option<During>>,
}

impl Meanwhile {
    /// `store`, with `other` done to it once this one's next write to someone
    /// is asked for.
    pub fn new(
        store: Arc<dyn IdentityStore>,
        other: impl FnOnce(&dyn IdentityStore) + Send + 'static,
    ) -> Self {
        Self {
            store,
            other: Mutex::new(Some(Box::new(other))),
            during: Mutex::default(),
        }
    }

    /// `store`, with `during` done while this one's next change to people is
    /// made and not yet saved: it isn't, when that fails.
    #[cfg(test)]
    pub(crate) fn during(
        store: Arc<dyn IdentityStore>,
        during: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Self {
        Self {
            store,
            other: Mutex::default(),
            during: Mutex::new(Some(Box::new(during))),
        }
    }

    fn written(&self) -> &dyn IdentityStore {
        let other = self.other.lock().unwrap().take();
        if let Some(other) = other {
            other(self.store.as_ref());
        }
        self.store.as_ref()
    }
}

impl IdentityStore for Meanwhile {
    fn create(&self, identity: &Identity) -> Result<()> {
        self.store.create(identity)
    }
    fn get_by_id(&self, id: Uuid) -> Result<Option<Identity>> {
        self.store.get_by_id(id)
    }
    fn get_by_email(&self, email: &str) -> Result<Option<Identity>> {
        self.store.get_by_email(email)
    }
    fn get_by_linked_id(&self, platform: &str, platform_id: &str) -> Result<Option<Identity>> {
        self.store.get_by_linked_id(platform, platform_id)
    }
    fn change_people(&self, whom: Whom<'_>, change: PeopleChange<'_>) -> Result<Vec<Identity>> {
        self.written().change_people(whom, &mut |people| {
            let is_changed = change(people)?;
            let during = self.during.lock().unwrap().take();
            during.map_or(Ok(()), |during| during())?;
            Ok(is_changed)
        })
    }
    fn delete(&self, id: Uuid) -> Result<()> {
        self.store.delete(id)
    }
    fn list(&self, filter: &IdentityFilter) -> Result<Vec<Identity>> {
        self.store.list(filter)
    }
    fn count_filtered(&self, filter: &IdentityFilter) -> Result<usize> {
        self.store.count_filtered(filter)
    }
}

/// A hub's own connections to its people and devices.
#[cfg(test)]
pub(crate) struct Hub {
    pub people: Arc<dyn IdentityStore>,
    pub devices: Arc<dyn PairingStore>,
}

/// Two hubs, of the same people and devices.
#[cfg(test)]
pub(crate) type Hubs = [Hub; 2];

/// `case` with two hubs on the same SQLite files.
#[cfg(test)]
pub(crate) async fn with_sqlite(case: impl AsyncFnOnce(Hubs)) {
    use workforce_identity::sqlite::SqliteIdentityStore;
    use workforce_pairing::SqlitePairingStore;

    let data = tempfile::tempdir().unwrap();
    let hub = || Hub {
        people: Arc::new(SqliteIdentityStore::new(data.path().join("people.db")).unwrap()),
        devices: Arc::new(SqlitePairingStore::open(&data.path().join("devices.db")).unwrap()),
    };
    case([hub(), hub()]).await;
}

/// `case` with two hubs on one Postgres.
#[cfg(all(test, feature = "postgres"))]
pub(crate) async fn with_postgres(case: impl AsyncFnOnce(Hubs)) {
    use workforce_identity::postgres::PostgresIdentityStore;
    use workforce_pairing::postgres::PostgresPairingStore;

    workforce_postgres::test_support::with_test_database(|config| async move {
        let hub = async || Hub {
            people: PostgresIdentityStore::new(&config).await.unwrap(),
            devices: PostgresPairingStore::new(&config).await.unwrap(),
        };
        case([hub().await, hub().await]).await;
    })
    .await;
}

/// `sam`, once `save` was done to them while another hub paired one device to
/// them, and moved another from them to someone else.
#[cfg(test)]
pub(crate) async fn saved_beside_devices(
    [here, there]: &Hubs,
    sam: Identity,
    save: impl AsyncFnOnce(Arc<dyn IdentityStore>, Identity),
) -> Identity {
    use crate::device_link::link_to_identity;
    use workforce_identity::types::IdentityRole;

    let store = &here.people;
    let sam = sam.with_linked_id("ios_device:old", "old");
    let alex = Identity::new("Alex", IdentityRole::Member);
    for who in [&sam, &alex] {
        store.create(who).unwrap();
    }
    let (id, to, other) = (sam.id, alex.id, Arc::clone(&there.people));
    let meanwhile = Meanwhile::new(Arc::clone(store), move |_| {
        link_to_identity(other.as_ref(), id, "new", "ios_device").unwrap();
        link_to_identity(other.as_ref(), to, "old", "ios_device").unwrap();
    });
    save(Arc::new(meanwhile), sam).await;
    let people = store.list(&IdentityFilter::default()).unwrap();
    for (device, holder) in [("new", id), ("old", to)] {
        let holds = |who: &&Identity| who.linked_ids.values().any(|id| id == device);
        let holders: Vec<_> = people.iter().filter(holds).map(|who| who.id).collect();
        assert_eq!(holders, [holder], "{device}");
    }
    store.get_by_id(id).unwrap().unwrap()
}
