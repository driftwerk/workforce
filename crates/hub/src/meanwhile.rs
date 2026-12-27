//! An identity store another hub writes to just before this one does.

use std::sync::{Arc, Mutex};

use eyre::Result;
use uuid::Uuid;
use workforce_identity::store::{IdentityFilter, IdentityStore, PeopleChange, Whom};
use workforce_identity::types::Identity;

type Other = Box<dyn FnOnce(&dyn IdentityStore) + Send>;

pub struct Meanwhile {
    store: Arc<dyn IdentityStore>,
    other: Mutex<Option<Other>>,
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
        self.written().change_people(whom, change)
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

/// Two hubs' stores of the same people.
#[cfg(test)]
pub(crate) type Stores = [Arc<dyn IdentityStore>; 2];

#[cfg(test)]
pub(crate) fn sqlite() -> Stores {
    let store = Arc::new(workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap());
    [Arc::clone(&store) as Arc<dyn IdentityStore>, store]
}

/// `case` with two hubs' stores of one Postgres.
#[cfg(all(test, feature = "postgres"))]
pub(crate) async fn with_postgres(case: impl AsyncFnOnce(Stores)) {
    use workforce_identity::postgres::PostgresIdentityStore;

    workforce_postgres::test_support::with_test_database(|config| async move {
        let store = PostgresIdentityStore::new(&config).await.unwrap();
        let other = PostgresIdentityStore::new(&config).await.unwrap();
        case([store, other]).await;
    })
    .await;
}

/// `sam`, once `save` was done to them while another hub paired one device to
/// them, and moved another from them to someone else.
#[cfg(test)]
pub(crate) async fn saved_beside_devices(
    [store, other]: &Stores,
    sam: Identity,
    save: impl AsyncFnOnce(Arc<dyn IdentityStore>, Identity),
) -> Identity {
    use crate::device_link::link_to_identity;
    use workforce_identity::types::IdentityRole;

    let sam = sam.with_linked_id("ios_device:old", "old");
    let alex = Identity::new("Alex", IdentityRole::Member);
    for who in [&sam, &alex] {
        store.create(who).unwrap();
    }
    let (id, to, other) = (sam.id, alex.id, Arc::clone(other));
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
