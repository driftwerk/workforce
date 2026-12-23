use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, TransportState};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::keys::{ApprovalKey, LinkKeys, OfferKey, PublicKey, RoomId, Secret, Who};
use crate::words::Words;
use crate::{LinkError, LINK_VERSION};

const RECONNECT: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";
const PAIR: &str = "Noise_XKpsk3_25519_ChaChaPoly_BLAKE2s";
const MAX_INTRODUCTION: usize = 1024;
/// Two keys, their tags and an introduction, with room to spare.
const MAX_MESSAGE: usize = MAX_INTRODUCTION + 256;
const MAX_NAME: usize = 64;

/// How a phone comes to a computer.
#[derive(Debug, Clone)]
pub enum Access {
    /// Paired already.
    Paired { phone: Uuid },
    /// With a QR code's offer.
    Offer {
        offer: Uuid,
        secret: Secret,
        introduction: Introduction,
    },
}

impl Access {
    /// Who the relay is told is connecting.
    pub fn who(&self) -> Who {
        match self {
            Self::Paired { phone } => Who::Phone(*phone),
            Self::Offer { offer, .. } => Who::Offer(*offer),
        }
    }
}

/// Who a computer is letting in: what it keeps for the [`Who`] the relay
/// named.
#[derive(Debug, Clone)]
pub enum Admission {
    Paired { phone: Uuid, key: PublicKey },
    Offer { offer: Uuid, key: OfferKey },
}

/// What a phone says of itself while pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Introduction {
    pub name: String,
    /// None on a phone with no passcode.
    pub approval_key: Option<ApprovalKey>,
}

impl Introduction {
    fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.check()?;
        serde_json::to_vec(self)
            .ok()
            .filter(|json| json.len() <= MAX_INTRODUCTION)
            .ok_or(LinkError::TooLarge)
    }

    fn decode(json: &[u8]) -> Result<Self, LinkError> {
        serde_json::from_slice(json)
            .map_err(|_| LinkError::Protocol("an unreadable introduction"))
            .and_then(|introduction: Self| introduction.check().map(|()| introduction))
    }

    fn check(&self) -> Result<(), LinkError> {
        let shown = !self.name.trim().is_empty()
            && self.name.chars().count() <= MAX_NAME
            && !self.name.chars().any(char::is_control);
        shown
            .then_some(())
            .ok_or(LinkError::Protocol("a name that can't be shown"))
    }
}

/// What a handshake ended with.
pub(crate) struct Shaken {
    pub transport: TransportState,
    /// To compare on both screens, for a pairing.
    pub words: Option<Words>,
    /// The phone's key and what it said of itself, on the computer's side of
    /// a pairing.
    pub introduced: Option<(PublicKey, Introduction)>,
}

pub(crate) struct Handshake {
    state: Box<HandshakeState>,
    /// Messages passed so far, either way.
    passed: u8,
    introduction: Vec<u8>,
}

/// The third message, which only a pairing has, is the phone's introduction.
const INTRODUCTION: u8 = 2;

pub(crate) fn keypair() -> Result<(Zeroizing<[u8; 32]>, PublicKey), LinkError> {
    let pair = Builder::new(RECONNECT.parse()?).generate_keypair()?;
    let private = Zeroizing::new(pair.private);
    let half = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).map_err(|_| snow::Error::Input);
    Ok((
        Zeroizing::new(half(&private)?),
        PublicKey(half(&pair.public)?),
    ))
}

fn prologue(room: &RoomId, who: Who) -> Vec<u8> {
    let (kind, id) = match who {
        Who::Phone(id) => (0, id),
        Who::Offer(id) => (1, id),
    };
    [
        b"desk-phone-link".as_slice(),
        &[LINK_VERSION, kind],
        &room.0,
        id.as_bytes(),
    ]
    .concat()
}

fn noise<'a>(
    pattern: &str,
    prologue: &'a [u8],
    keys: &'a LinkKeys,
    theirs: Option<&'a PublicKey>,
    offer: Option<&'a OfferKey>,
) -> Result<Builder<'a>, LinkError> {
    let builder = Builder::new(pattern.parse()?)
        .prologue(prologue)?
        .local_private_key(keys.private())?;
    let builder = match theirs {
        Some(key) => builder.remote_public_key(&key.0)?,
        None => builder,
    };
    Ok(match offer {
        Some(key) => builder.psk(3, key.as_bytes())?,
        None => builder,
    })
}

impl Handshake {
    /// The phone's side, with the message that opens it.
    pub(crate) fn dial(
        room: &RoomId,
        keys: &LinkKeys,
        computer: &PublicKey,
        access: &Access,
    ) -> Result<(Self, Vec<u8>), LinkError> {
        let prologue = prologue(room, access.who());
        match access {
            Access::Paired { .. } => Self::initiate(
                noise(RECONNECT, &prologue, keys, Some(computer), None)?,
                Vec::new(),
            ),
            Access::Offer {
                secret,
                introduction,
                ..
            } => Self::initiate(
                noise(
                    PAIR,
                    &prologue,
                    keys,
                    Some(computer),
                    Some(&secret.offer_key()),
                )?,
                introduction.encode()?,
            ),
        }
    }

    /// The computer's side.
    pub(crate) fn answer(
        room: &RoomId,
        keys: &LinkKeys,
        admission: &Admission,
    ) -> Result<Self, LinkError> {
        let state = match admission {
            Admission::Paired { phone, key } => noise(
                RECONNECT,
                &prologue(room, Who::Phone(*phone)),
                keys,
                Some(key),
                None,
            )?
            .build_responder()?,
            Admission::Offer { offer, key } => noise(
                PAIR,
                &prologue(room, Who::Offer(*offer)),
                keys,
                None,
                Some(key),
            )?
            .build_responder()?,
        };
        Ok(Self::new(state, Vec::new()))
    }

    fn initiate(builder: Builder<'_>, introduction: Vec<u8>) -> Result<(Self, Vec<u8>), LinkError> {
        let mut handshake = Self::new(builder.build_initiator()?, introduction);
        let first = handshake.write()?;
        Ok((handshake, first))
    }

    fn new(state: HandshakeState, introduction: Vec<u8>) -> Self {
        Self {
            state: Box::new(state),
            passed: 0,
            introduction,
        }
    }

    fn write(&mut self) -> Result<Vec<u8>, LinkError> {
        let payload: &[u8] = match self.passed {
            INTRODUCTION => &self.introduction,
            _ => &[],
        };
        let mut message = vec![0; MAX_MESSAGE];
        let length = self.state.write_message(payload, &mut message)?;
        message.truncate(length);
        self.passed += 1;
        Ok(message)
    }

    fn read(&mut self, message: &[u8]) -> Result<Option<Introduction>, LinkError> {
        let mut payload = vec![0; MAX_MESSAGE];
        let length = self.state.read_message(message, &mut payload)?;
        let introduction = match (self.passed, length) {
            (INTRODUCTION, _) => Some(Introduction::decode(&payload[..length])?),
            (_, 0) => None,
            _ => return Err(LinkError::Protocol("early data")),
        };
        self.passed += 1;
        Ok(introduction)
    }

    /// Takes the other end's next message: the answer to send, and how it
    /// ended or the handshake to go on with.
    pub(crate) fn take(
        mut self,
        message: &[u8],
    ) -> Result<(Option<Vec<u8>>, Result<Shaken, Self>), LinkError> {
        let introduction = self.read(message)?;
        let answer = (!self.state.is_handshake_finished())
            .then(|| self.write())
            .transpose()?;
        if !self.state.is_handshake_finished() {
            return Ok((answer, Err(self)));
        }
        let introduced = introduction
            .map(|introduction| {
                self.state
                    .get_remote_static()
                    .and_then(|key| key.try_into().ok())
                    .map(|key| (PublicKey(key), introduction))
                    .ok_or(LinkError::Protocol("no key"))
            })
            .transpose()?;
        Ok((
            answer,
            Ok(Shaken {
                words: (self.passed > INTRODUCTION)
                    .then(|| Words::of(self.state.get_handshake_hash())),
                transport: self.state.into_transport_mode()?,
                introduced,
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(private: u8) -> LinkKeys {
        let private = [private; 32];
        let mut key = snow::resolvers::CryptoResolver::resolve_dh(
            &snow::resolvers::DefaultResolver,
            &snow::params::DHChoice::Curve25519,
        )
        .unwrap();
        key.set(&private);
        LinkKeys::from_parts(
            Zeroizing::new(private),
            PublicKey(key.pubkey().try_into().unwrap()),
        )
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn introduction() -> Introduction {
        Introduction {
            name: "A phone".into(),
            approval_key: None,
        }
    }

    #[test]
    fn the_prologue_is_fixed() {
        let id = Uuid::from_u128(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);
        let room = RoomId([0xaa; 32]);
        assert_eq!(
            hex(&prologue(&room, Who::Offer(id))),
            [
                "6465736b2d70686f6e652d6c696e6b",
                "0101",
                &"aa".repeat(32),
                "0102030405060708090a0b0c0d0e0f10",
            ]
            .concat()
        );
        assert_ne!(
            prologue(&room, Who::Offer(id)),
            prologue(&room, Who::Phone(id))
        );
    }

    /// With every key fixed, each message is always the same bytes: a change
    /// here stops phones and computers of different versions understanding
    /// each other, and needs a new [`LINK_VERSION`].
    #[test]
    fn the_handshakes_are_fixed() {
        let (phone, computer) = (fixed(1), fixed(2));
        let id = Uuid::from_u128(5);
        let room = RoomId([9; 32]);
        let offer = Secret::from([7; 32]).offer_key();

        let run = |pattern, who, offer: Option<&OfferKey>, said: Vec<u8>| {
            let prologue = prologue(&room, who);
            let theirs = offer.is_none().then(|| phone.public());
            let mut dialer = Handshake::new(
                noise(pattern, &prologue, &phone, Some(&computer.public()), offer)
                    .unwrap()
                    .fixed_ephemeral_key_for_testing_only(&[3; 32])
                    .build_initiator()
                    .unwrap(),
                said,
            );
            let answerer = Handshake::new(
                noise(pattern, &prologue, &computer, theirs.as_ref(), offer)
                    .unwrap()
                    .fixed_ephemeral_key_for_testing_only(&[4; 32])
                    .build_responder()
                    .unwrap(),
                Vec::new(),
            );
            let first = dialer.write().unwrap();
            let (second, answerer) = answerer.take(&first).unwrap();
            let second = second.unwrap();
            let (third, dialer) = dialer.take(&second).unwrap();
            let words = dialer.ok().unwrap().words;
            let answered = match (&third, answerer) {
                (Some(third), Err(answerer)) => answerer.take(third).unwrap().1.ok().unwrap(),
                (None, Ok(answered)) => answered,
                _ => panic!("the two ends finish together"),
            };
            assert_eq!(answered.words, words);
            let messages = [Some(first), Some(second), third]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .concat();
            (
                blake3::hash(&messages).to_hex().to_string(),
                words.map(|words| words.to_string()),
            )
        };

        assert_eq!(
            run(RECONNECT, Who::Phone(id), None, Vec::new()),
            (
                "3491bd06ff9d4d27ba59b0c8608cd4d5322da68b8e9b3a0d857d42ce74bc8a03".into(),
                None
            )
        );
        assert_eq!(
            run(
                PAIR,
                Who::Offer(id),
                Some(&offer),
                introduction().encode().unwrap()
            ),
            (
                "84ffa204be65d0d853d9993c7871073a5971017e08e207d60caf82b91a6624cf".into(),
                Some("slide lazy advance".into())
            )
        );
    }

    #[test]
    fn a_name_is_something_to_show() {
        let named = |name: &str| {
            Introduction {
                name: name.into(),
                ..introduction()
            }
            .encode()
        };
        assert!(named("Kitchen phone").is_ok());
        assert!(named(&"é".repeat(MAX_NAME)).is_ok());
        assert!(named("  ").is_err());
        assert!(named("a\nb").is_err());
        assert!(named(&"a".repeat(MAX_NAME + 1)).is_err());
        assert!(Introduction::decode(br#"{"name":"","approvalKey":null}"#).is_err());
    }
}
