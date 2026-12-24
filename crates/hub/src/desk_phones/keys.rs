//! The hub's own keys for its phones: the one they know it by, and the one
//! it proves its room on the relay with. Both are one entry of the vault
//! ([`DESK_PHONE_KEYS`]), which no agent can read, and are never logged or
//! answered. With them gone no paired phone can reach this hub again, so
//! ones that can't be read are never taken for none.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use workforce_common::vault_scope::DESK_PHONE_KEYS;
use workforce_phone_link::envelope::{
    challenge_message, FromComputer, Nonce, RelayAddress, RelayKey, RelaySignature,
};
use workforce_phone_link::{LinkKeys, RoomId};
use zeroize::Zeroizing;

use crate::vault::Vault;

const KEY: usize = 32;

pub struct HubKeys {
    pub link: LinkKeys,
    relay: Ed25519KeyPair,
}

impl HubKeys {
    /// The keys kept, if there are any: an error if they can't be read.
    pub fn kept(vault: &Vault) -> eyre::Result<Option<Self>> {
        vault
            .stored(DESK_PHONE_KEYS)?
            .map(Zeroizing::new)
            .map(|kept| Self::read(&kept))
            .transpose()
    }

    #[cfg(test)]
    pub(super) fn put_new(vault: &Vault) -> Self {
        use rand::RngCore as _;
        let mut private = [0_u8; 2 * KEY];
        rand::rngs::OsRng.fill_bytes(&mut private);
        let kept = STANDARD.encode(private);
        vault.set(DESK_PHONE_KEYS, &kept).unwrap();
        Self::read(&kept).unwrap()
    }

    fn read(kept: &str) -> eyre::Result<Self> {
        STANDARD
            .decode(kept.trim())
            .map(Zeroizing::new)
            .ok()
            .and_then(|private| {
                let (link, relay) = private.split_first_chunk::<KEY>()?;
                Some(Self {
                    link: LinkKeys::from_private(Zeroizing::new(*link)).ok()?,
                    relay: Ed25519KeyPair::from_seed_unchecked(relay).ok()?,
                })
            })
            .ok_or_else(|| eyre::eyre!("the keys kept for this hub's phones can't be read"))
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

    #[test]
    fn the_keys_kept_are_the_keys_put_there() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        assert!(HubKeys::kept(&vault).unwrap().is_none());
        let keys = HubKeys::put_new(&vault);
        let kept = HubKeys::kept(&vault).unwrap().unwrap();
        assert_eq!(keys.link.public(), kept.link.public());
        assert_eq!(keys.room().unwrap(), kept.room().unwrap());
    }

    #[test]
    fn keys_that_cant_be_read_are_an_error_that_doesnt_show_them() {
        let dir = tempfile::tempdir().unwrap();
        let vault = vault(dir.path());
        for unreadable in ["", "not base64!", "c2hvcnQ="] {
            vault.set(DESK_PHONE_KEYS, unreadable).unwrap();
            let why = HubKeys::kept(&vault).err().unwrap();
            assert!(!format!("{why:?}").contains("c2hvcnQ="), "{why:?}");
        }
    }
}
