//! The hub's own keys for its phones: the one they know it by, and the one
//! it proves its room on the relay with. Both are one entry of the vault
//! ([`DESK_PHONE_KEYS`]), which no agent can read, and are never logged or
//! answered. With them gone no paired phone can reach this hub again, so
//! ones that can't be read are never taken for none.

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rand::RngCore as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use workforce_common::secret_lock::RefreshGuard;
use workforce_common::settings::{SecretStore as _, VaultActor};
use workforce_common::vault_scope::DESK_PHONE_KEYS;
use workforce_phone_link::envelope::{
    challenge_message, FromComputer, Nonce, RelayAddress, RelayKey, RelaySignature,
};
use workforce_phone_link::{LinkKeys, RoomId};
use zeroize::Zeroizing;

use crate::vault::{Vault, VaultError};

const ACTOR: VaultActor<'static> = VaultActor::System("desk_phones");
const KEY: usize = 32;

/// What the vault has for the keys.
pub enum Kept {
    Keys(HubKeys),
    Nothing,
    /// Something is there that isn't keys.
    Unreadable,
}

pub struct HubKeys {
    pub link: LinkKeys,
    relay: Ed25519KeyPair,
}

/// The place the keys have in the vault, held so that no other copy of the
/// hub changes it meanwhile.
pub struct Place {
    vault: Arc<Vault>,
    _lock: RefreshGuard,
}

impl Place {
    pub async fn hold(vault: &Arc<Vault>) -> eyre::Result<Self> {
        let lock = vault
            .refresh_lock()
            .lock(&vault.write_location(DESK_PHONE_KEYS))
            .await?;
        Ok(Self {
            vault: Arc::clone(vault),
            _lock: lock,
        })
    }

    pub async fn kept(&self) -> eyre::Result<Kept> {
        HubKeys::kept(&self.vault).await
    }

    /// Makes the hub's keys and keeps them where there are none, or for one
    /// that `replaces` them, in place of what is there.
    pub async fn make(self, replaces: bool) -> eyre::Result<HubKeys> {
        let mut private = Zeroizing::new([0_u8; 2 * KEY]);
        rand::rngs::OsRng.fill_bytes(private.as_mut_slice());
        let new = Zeroizing::new(STANDARD.encode(private.as_slice()));
        let keys = HubKeys::read(&new).ok_or_else(|| eyre::eyre!("new keys can't be read"))?;
        let vault = Arc::clone(&self.vault);
        let kept = tokio::task::spawn_blocking(move || match replaces {
            true => vault
                .set_with_actor(DESK_PHONE_KEYS, &new, ACTOR)
                .map(|()| true),
            false => vault.insert_with_actor(DESK_PHONE_KEYS, &new, ACTOR),
        });
        eyre::ensure!(
            kept.await??,
            "something is already kept as the keys for this hub's phones"
        );
        Ok(keys)
    }
}

impl HubKeys {
    pub async fn kept(vault: &Arc<Vault>) -> eyre::Result<Kept> {
        let vault = Arc::clone(vault);
        let stored = tokio::task::spawn_blocking(move || vault.stored(DESK_PHONE_KEYS));
        let kept = match stored.await? {
            Ok(kept) => kept.map(Zeroizing::new),
            Err(why) => match why.downcast_ref() {
                Some(VaultError::Unreadable { .. }) => return Ok(Kept::Unreadable),
                _ => return Err(why),
            },
        };
        Ok(kept.map_or(Kept::Nothing, |kept| {
            Self::read(&kept).map_or(Kept::Unreadable, Kept::Keys)
        }))
    }

    fn read(kept: &str) -> Option<Self> {
        let private = STANDARD.decode(kept.trim()).map(Zeroizing::new).ok()?;
        let (link, relay) = private.split_first_chunk::<KEY>()?;
        Some(Self {
            link: LinkKeys::from_private(Zeroizing::new(*link)).ok()?,
            relay: Ed25519KeyPair::from_seed_unchecked(relay).ok()?,
        })
    }

    fn relay_key(&self) -> eyre::Result<RelayKey> {
        Ok(RelayKey(self.relay.public_key().as_ref().try_into()?))
    }

    /// The hub's room on any relay.
    pub fn room(&self) -> eyre::Result<RoomId> {
        self.relay_key().map(|key| RoomId::of(&key.0))
    }

    /// Proves the room is this hub's to the relay it dialed at `relay`.
    pub fn prove(&self, nonce: &Nonce, relay: &RelayAddress) -> eyre::Result<FromComputer> {
        let signed = self
            .relay
            .sign(&challenge_message(nonce, &self.room()?, relay));
        Ok(FromComputer::Prove {
            key: self.relay_key()?,
            signature: RelaySignature(signed.as_ref().try_into()?),
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use workforce_hub_core::vault::testing::postgres_vault;
    use workforce_postgres::test_support::with_test_database;

    use super::*;

    fn vault(dir: &std::path::Path) -> Arc<Vault> {
        Arc::new(Vault::open(&dir.join("vault"), "test-key").unwrap())
    }

    /// The keys kept, or new ones where there are none.
    pub(in crate::desk_phones) async fn keys_of(vault: &Arc<Vault>) -> HubKeys {
        let place = Place::hold(vault).await.unwrap();
        match place.kept().await.unwrap() {
            Kept::Keys(keys) => keys,
            Kept::Nothing => place.make(false).await.unwrap(),
            Kept::Unreadable => panic!("they can't be read"),
        }
    }

    async fn one_pair_of_keys(vaults: [&Arc<Vault>; 2]) {
        let kept = HubKeys::kept(vaults[0]).await;
        assert!(matches!(kept, Ok(Kept::Nothing)));
        let (a, b) = tokio::join!(keys_of(vaults[0]), keys_of(vaults[1]));
        for vault in vaults {
            let kept = keys_of(vault).await;
            for keys in [&a, &b] {
                assert_eq!(keys.link.public(), kept.link.public());
                assert_eq!(keys.room().unwrap(), kept.room().unwrap());
            }
        }
    }

    #[tokio::test]
    async fn the_keys_are_made_once_and_stay_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        one_pair_of_keys([&vault, &vault]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_copies_of_the_hub_making_the_keys_at_once_have_the_same() {
        with_test_database(|config| async move {
            let copies = [postgres_vault(&config).await, postgres_vault(&config).await];
            one_pair_of_keys([&copies[0], &copies[1]]).await;
        })
        .await;
    }

    #[tokio::test]
    async fn what_is_kept_is_replaced_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        let make = async |replaces| {
            let place = Place::hold(&vault).await.unwrap();
            place.make(replaces).await
        };
        for unreadable in ["", "not base64!", "c2hvcnQ="] {
            vault.set(DESK_PHONE_KEYS, unreadable).unwrap();
            let kept = HubKeys::kept(&vault).await;
            assert!(matches!(kept, Ok(Kept::Unreadable)));
            let why = make(false).await.err().unwrap();
            assert!(!format!("{why:?}").contains("c2hvcnQ="), "{why:?}");
            assert_eq!(vault.get(DESK_PHONE_KEYS).as_deref(), Some(unreadable));
        }
        let made = make(true).await.unwrap();
        assert_eq!(made.link.public(), keys_of(&vault).await.link.public());
    }
}
