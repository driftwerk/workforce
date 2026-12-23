//! Whose the phones are, as the identity lifecycle hands them on and erases
//! them.

use std::sync::Arc;

use async_trait::async_trait;
use workforce_common::settings::WorkforceConfig;
use workforce_desk::DeskStore;

use crate::identity_lifecycle::OwnedRows;

/// The phones the identity lifecycle reaches, on a hub running Desk; none
/// on a hub without it.
pub fn lifecycle_phones(config: &WorkforceConfig) -> Option<Arc<dyn OwnedRows>> {
    config
        .desk
        .enabled
        .then(|| Arc::new(LifecyclePhones) as Arc<dyn OwnedRows>)
}

/// The phones in the hub's Desk's store.
pub(crate) struct LifecyclePhones;

/// The hub's Desk's store: until Desk is up this fails, to be run again,
/// rather than say nobody has a phone.
fn store() -> eyre::Result<&'static DeskStore> {
    crate::desk_driver::desk()
        .map(|desk| desk.store())
        .ok_or_else(|| eyre::eyre!("Desk isn't up yet"))
}

#[async_trait]
impl OwnedRows for LifecyclePhones {
    async fn people(&self) -> eyre::Result<Vec<(String, u64)>> {
        store()?.phone_people().await
    }

    async fn held(&self, owner: &str) -> eyre::Result<u64> {
        Ok(self
            .people()
            .await?
            .into_iter()
            .find_map(|(person, held)| (person == owner).then_some(held))
            .unwrap_or_default())
    }

    async fn reassign(&self, from: &str, into: &str) -> eyre::Result<()> {
        store()?.phones_reassign(from, into).await
    }

    async fn forget(&self, owner: &str) -> eyre::Result<()> {
        store()?.phones_forget(owner).await
    }
}
