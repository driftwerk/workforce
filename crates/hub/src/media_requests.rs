//! Where this hub writes down the media requests that cost money
//! ([`ledger`]): its Postgres, for all its instances, or files of its own.

use std::path::Path;
use std::sync::Arc;

use workforce_common::settings::WorkforceConfig;
use workforce_skills::adapters::media::ledger::{self, Ledger, OnDisk};

/// Hands the media tools the hub's record, once.
pub async fn install(config: &WorkforceConfig) {
    static OPENED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    OPENED
        .get_or_init(|| async { ledger::install(open(config).await) })
        .await;
}

async fn open(config: &WorkforceConfig) -> Arc<dyn Ledger> {
    #[cfg(feature = "postgres")]
    if let Some(store) = crate::media_store::open(config).await {
        return store;
    }
    Arc::new(OnDisk::of_hub(Path::new(&config.hub.data_dir)))
}

#[cfg(test)]
mod tests {
    use workforce_skills::adapters::media::ledger::Begun;

    use super::*;

    #[tokio::test]
    async fn a_hub_with_no_postgres_keeps_them_in_its_data_folder() {
        let data = tempfile::tempdir().unwrap();
        let mut config = WorkforceConfig::default();
        config.hub.data_dir = data.path().to_string_lossy().into_owned();
        assert!(config.postgres.as_ref().is_none_or(|p| !p.enabled));

        let first = open(&config).await.begin("p").await.unwrap();
        assert!(matches!(first, Begun::Ours(_)));
        assert!(data.path().join("media/paid-requests/p").is_file());
        // Opened again, as after a restart.
        let again = open(&config).await.begin("p").await.unwrap();
        assert!(matches!(again, Begun::Before(_)));
    }
}
