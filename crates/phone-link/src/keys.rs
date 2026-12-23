use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{handshake, LinkError};

fn encode<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
}

fn decode<'de, const N: usize, D: Deserializer<'de>>(d: D) -> Result<[u8; N], D::Error> {
    let text = Zeroizing::new(String::deserialize(d)?);
    URL_SAFE_NO_PAD
        .decode(text.as_bytes())
        .map(Zeroizing::new)
        .ok()
        .and_then(|bytes| bytes.as_slice().try_into().ok())
        .ok_or_else(|| de::Error::custom(format!("expected {N} bytes in base64url")))
}

/// An X25519 public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey(pub [u8; 32]);

impl Serialize for PublicKey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        encode(&self.0, s)
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode(d).map(Self)
    }
}

/// One end's own X25519 keys.
#[derive(Clone)]
pub struct LinkKeys {
    private: Zeroizing<[u8; 32]>,
    public: PublicKey,
}

impl LinkKeys {
    pub fn generate() -> Result<Self, LinkError> {
        handshake::keypair().map(|(private, public)| Self { private, public })
    }

    /// Keys as they were kept: both halves, from one [`Self::generate`].
    pub fn from_parts(private: Zeroizing<[u8; 32]>, public: PublicKey) -> Self {
        Self { private, public }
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
    /// handshake. The computer keeps it until the offer is claimed or expires.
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

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        encode(self.0.as_slice(), s)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode::<32, D>(d).map(Self::from)
    }
}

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

impl Serialize for RoomId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        encode(&self.0, s)
    }
}

impl<'de> Deserialize<'de> for RoomId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode(d).map(Self)
    }
}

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

impl Serialize for ApprovalKey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        encode(&self.0, s)
    }
}

impl<'de> Deserialize<'de> for ApprovalKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode::<65, D>(d).and_then(|point| Self::try_from(point).map_err(de::Error::custom))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_and_private_keys_are_never_printed() {
        let secret = Secret::from([0xab; 32]);
        assert_eq!(format!("{secret:?}"), "Secret(..)");
        let keys = LinkKeys::from_parts(Zeroizing::new([0xab; 32]), PublicKey([1; 32]));
        assert!(!format!("{keys:?}").contains("171"));
    }

    #[test]
    fn keys_read_back_as_written_and_refuse_a_wrong_length() {
        let key = PublicKey([7; 32]);
        let text = serde_json::to_string(&key).unwrap();
        assert_eq!(serde_json::from_str::<PublicKey>(&text).unwrap(), key);
        assert!(serde_json::from_str::<PublicKey>("\"AAAA\"").is_err());
        assert!(serde_json::from_str::<Secret>("\"not base64!\"").is_err());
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
