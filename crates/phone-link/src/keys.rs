use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use snow::params::DHChoice;
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::types::Dh;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::LinkError;

/// Written as base64url, and read back through its own `TryFrom`.
macro_rules! base64url {
    ($type:ty, $length:literal) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&URL_SAFE_NO_PAD.encode(self.0.as_slice()))
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = Zeroizing::new(String::deserialize(d)?);
                URL_SAFE_NO_PAD
                    .decode(text.as_bytes())
                    .map(Zeroizing::new)
                    .ok()
                    .and_then(|bytes| <[u8; $length]>::try_from(bytes.as_slice()).ok())
                    .ok_or_else(|| {
                        de::Error::custom(concat!("expected ", $length, " bytes in base64url"))
                    })
                    .and_then(|bytes| Self::try_from(bytes).map_err(de::Error::custom))
            }
        }
    };
}

fn x25519(private: &[u8; 32]) -> Result<Box<dyn Dh>, LinkError> {
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or(snow::Error::Dh)?;
    dh.set(private);
    Ok(dh)
}

/// An X25519 public key. One of the few that make every shared secret the
/// same is no key at all, and can't be made into one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl TryFrom<[u8; 32]> for PublicKey {
    type Error = LinkError;

    fn try_from(key: [u8; 32]) -> Result<Self, LinkError> {
        let mut shared = [0; 32];
        x25519(&[1; 32])?.dh(&key, &mut shared)?;
        (shared != [0; 32])
            .then_some(Self(key))
            .ok_or(LinkError::WeakKey)
    }
}

base64url!(PublicKey, 32);

/// One end's own X25519 keys.
#[derive(Clone)]
pub struct LinkKeys {
    private: Zeroizing<[u8; 32]>,
    public: PublicKey,
}

impl LinkKeys {
    pub fn generate() -> Result<Self, LinkError> {
        let mut private = Zeroizing::new([0; 32]);
        rand::rngs::OsRng.fill_bytes(private.as_mut_slice());
        Self::from_private(private)
    }

    /// Keys as they were kept.
    pub fn from_private(private: Zeroizing<[u8; 32]>) -> Result<Self, LinkError> {
        let public = x25519(&private)?
            .pubkey()
            .try_into()
            .map_err(|_| snow::Error::Dh)?;
        Ok(Self {
            private,
            public: PublicKey(public),
        })
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    pub fn private(&self) -> &[u8; 32] {
        &self.private
    }
}

impl fmt::Debug for LinkKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkKeys")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

/// 32 random bytes that let their holder in: a QR code's one-time secret, or
/// a phone's pass to the computer's room on the relay.
#[derive(Clone)]
pub struct Secret(Zeroizing<[u8; 32]>);

impl Secret {
    pub fn generate() -> Self {
        let mut bytes = Zeroizing::new([0; 32]);
        rand::rngs::OsRng.fill_bytes(bytes.as_mut_slice());
        Self(bytes)
    }

    /// What the relay is given to know a pass by.
    pub fn hash(&self) -> [u8; 32] {
        blake3::derive_key("desk phone link 2026-12 secret", self.0.as_slice())
    }

    /// What proves a phone holds this one-time secret, mixed into the pairing
    /// handshake. The computer keeps it for the one phone the offer lets in:
    /// the caller claims
    /// the offer, once, when [`Event::Introduced`](crate::Event::Introduced)
    /// says so.
    pub fn offer_key(&self) -> OfferKey {
        OfferKey(Zeroizing::new(blake3::derive_key(
            "desk phone link 2026-12 offer key",
            self.0.as_slice(),
        )))
    }

    /// The pass a phone holding this one-time secret opens the room with: the
    /// relay learns nothing from it about the [`Self::offer_key`].
    pub fn offer_pass(&self) -> Self {
        Self(Zeroizing::new(blake3::derive_key(
            "desk phone link 2026-12 offer pass",
            self.0.as_slice(),
        )))
    }
}

/// See [`Secret::offer_key`].
#[derive(Clone)]
pub struct OfferKey(Zeroizing<[u8; 32]>);

impl OfferKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl From<[u8; 32]> for OfferKey {
    fn from(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl fmt::Debug for OfferKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OfferKey(..)")
    }
}

impl From<[u8; 32]> for Secret {
    fn from(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

base64url!(Secret, 32);

/// A computer's room on the relay: the hash of the key it proves it owns the
/// room with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomId(pub [u8; 32]);

impl RoomId {
    pub fn of(relay_key: &[u8; 32]) -> Self {
        Self(blake3::derive_key(
            "desk phone link 2026-12 room",
            relay_key,
        ))
    }
}

base64url!(RoomId, 32);

impl From<[u8; 32]> for RoomId {
    fn from(id: [u8; 32]) -> Self {
        Self(id)
    }
}

/// What a computer proves it owns its room with: the public half of its
/// Ed25519 relay key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayKey(pub [u8; 32]);

impl From<[u8; 32]> for RelayKey {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

base64url!(RelayKey, 32);

/// An Ed25519 signature by a [`RelayKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelaySignature(pub [u8; 64]);

impl From<[u8; 64]> for RelaySignature {
    fn from(bytes: [u8; 64]) -> Self {
        Self(bytes)
    }
}

base64url!(RelaySignature, 64);

/// What the relay asks a computer to sign: fresh for each socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nonce(pub [u8; 32]);

impl From<[u8; 32]> for Nonce {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

base64url!(Nonce, 32);

/// What the relay knows a pass by.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PassHash([u8; 32]);

impl PassHash {
    /// Of a paired phone's pass.
    pub fn of_phone(pass: &Secret) -> Self {
        Self(pass.hash())
    }

    /// Of the pass a phone derives from a QR code's one-time secret.
    pub fn of_offer(secret: &Secret) -> Self {
        Self(secret.offer_pass().hash())
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl From<[u8; 32]> for PassHash {
    fn from(hash: [u8; 32]) -> Self {
        Self(hash)
    }
}

impl fmt::Debug for PassHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PassHash(..)")
    }
}

base64url!(PassHash, 32);

/// Who a connection is for, as the relay tells the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    /// A paired phone.
    Phone(Uuid),
    /// A QR code's offer to pair.
    Offer(Uuid),
}

/// The public half of the key a phone signs approvals with: an uncompressed
/// P-256 point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalKey([u8; 65]);

impl ApprovalKey {
    pub fn as_bytes(&self) -> &[u8; 65] {
        &self.0
    }
}

impl TryFrom<[u8; 65]> for ApprovalKey {
    type Error = &'static str;

    fn try_from(point: [u8; 65]) -> Result<Self, Self::Error> {
        (point[0] == 4)
            .then_some(Self(point))
            .ok_or("an approval key is an uncompressed point")
    }
}

base64url!(ApprovalKey, 65);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_and_private_keys_are_never_printed() {
        let secret = Secret::from([0xab; 32]);
        assert_eq!(format!("{secret:?}"), "Secret(..)");
        let keys = LinkKeys::from_private(Zeroizing::new([0xab; 32])).unwrap();
        assert!(!format!("{keys:?}").contains("171"));
    }

    #[test]
    fn keys_read_back_as_written_and_refuse_a_wrong_length() {
        let key = LinkKeys::generate().unwrap().public();
        let text = serde_json::to_string(&key).unwrap();
        assert_eq!(serde_json::from_str::<PublicKey>(&text).unwrap(), key);
        assert!(serde_json::from_str::<PublicKey>("\"AAAA\"").is_err());
        assert!(serde_json::from_str::<Secret>("\"not base64!\"").is_err());
    }

    #[test]
    fn a_key_that_shares_nothing_secret_is_refused() {
        for weak in [[0; 32], std::array::from_fn(|at| u8::from(at == 0))] {
            assert!(PublicKey::try_from(weak).is_err());
            let text = format!("\"{}\"", URL_SAFE_NO_PAD.encode(weak));
            assert!(serde_json::from_str::<PublicKey>(&text).is_err());
        }
    }

    #[test]
    fn an_approval_key_is_an_uncompressed_point() {
        let mut point = [1; 65];
        assert!(ApprovalKey::try_from(point).is_err());
        point[0] = 4;
        let key = ApprovalKey::try_from(point).unwrap();
        let text = serde_json::to_string(&key).unwrap();
        assert_eq!(serde_json::from_str::<ApprovalKey>(&text).unwrap(), key);
    }

    #[test]
    fn what_the_relay_sees_of_an_offer_is_not_its_key() {
        let secret = Secret::from([3; 32]);
        let seen = secret.offer_pass();
        let key = *secret.offer_key().as_bytes();
        assert_ne!(*seen.0, key);
        assert_ne!(seen.hash(), key);
        assert_ne!(secret.hash(), key);
        assert_ne!(*seen.offer_key().as_bytes(), key);
    }
}
