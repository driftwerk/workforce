//! The hub's own keys for its phones: the one they know it by, and the one
//! it proves its room on the relay with. Both are one entry of the vault
//! ([`DESK_PHONE_KEYS`]), which no agent can read, and are never logged or
//! answered. With them gone no paired phone can reach this hub again, so
//! ones that can't be read are never taken for none.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rand::RngCore as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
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

impl HubKeys {
    pub fn kept(vault: &Vault) -> eyre::Result<Kept> {
        let kept = match vault.stored(DESK_PHONE_KEYS) {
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

    /// The keys kept, or new ones, the same on every copy of the hub. What
    /// can't be read is replaced only when the person `starts_again`.
    pub async fn make(vault: &Vault, starts_again: bool) -> eyre::Result<Self> {
        let _one = vault
            .refresh_lock()
            .lock(&vault.write_location(DESK_PHONE_KEYS))
            .await?;
        let replaces = match Self::kept(vault)? {
            Kept::Keys(keys) => return Ok(keys),
            Kept::Unreadable => true,
            Kept::Nothing => false,
        };
        eyre::ensure!(
            starts_again || !replaces,
            "the keys kept for this hub's phones can't be read"
        );
        let mut private = Zeroizing::new([0_u8; 2 * KEY]);
        rand::rngs::OsRng.fill_bytes(private.as_mut_slice());
        let new = Zeroizing::new(STANDARD.encode(private.as_slice()));
        let keys = Self::read(&new).ok_or_else(|| eyre::eyre!("new keys can't be read"))?;
        if replaces {
            vault.set_with_actor(DESK_PHONE_KEYS, &new, ACTOR)?;
        } else if !vault.insert_with_actor(DESK_PHONE_KEYS, &new, ACTOR)? {
            return match Self::kept(vault)? {
                Kept::Keys(keys) => Ok(keys),
                Kept::Nothing | Kept::Unreadable => {
                    eyre::bail!("what was kept for this hub's phones meanwhile isn't keys")
                }
            };
        }
        Ok(keys)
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
mod tests {
    use super::*;

    fn vault(dir: &std::path::Path) -> Vault {
        Vault::open(&dir.join("vault"), "test-key").unwrap()
    }

    #[tokio::test]
    async fn the_keys_are_made_once_and_stay_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        assert!(matches!(HubKeys::kept(&vault), Ok(Kept::Nothing)));
        let (a, b) = tokio::join!(HubKeys::make(&vault, true), HubKeys::make(&vault, false));
        let Ok(Kept::Keys(kept)) = HubKeys::kept(&vault) else {
            panic!("they are kept");
        };
        for keys in [a.unwrap(), b.unwrap()] {
            assert_eq!(keys.link.public(), kept.link.public());
            assert_eq!(keys.room().unwrap(), kept.room().unwrap());
        }
    }

    #[tokio::test]
    async fn keys_that_cant_be_read_are_replaced_only_by_starting_again() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        for unreadable in ["", "not base64!", "c2hvcnQ="] {
            vault.set(DESK_PHONE_KEYS, unreadable).unwrap();
            assert!(matches!(HubKeys::kept(&vault), Ok(Kept::Unreadable)));
            let why = HubKeys::make(&vault, false).await.err().unwrap();
            assert!(!format!("{why:?}").contains("c2hvcnQ="), "{why:?}");
            assert_eq!(vault.get(DESK_PHONE_KEYS).as_deref(), Some(unreadable));
        }
        HubKeys::make(&vault, true).await.unwrap();
        assert!(matches!(HubKeys::kept(&vault), Ok(Kept::Keys(_))));
    }
}
