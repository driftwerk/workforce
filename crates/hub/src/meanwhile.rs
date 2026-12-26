//! An identity store another hub writes to just before this one does.

use std::sync::{Arc, Mutex};

use eyre::Result;
use uuid::Uuid;
use workforce_identity::store::{IdentityChange, IdentityFilter, IdentityStore};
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
    fn update(&self, identity: &Identity) -> Result<()> {
        self.written().update(identity)
    }
    fn change(&self, id: Uuid, change: IdentityChange<'_>) -> Result<Option<Identity>> {
        self.written().change(id, change)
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
