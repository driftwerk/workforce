use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, TransportState};
use uuid::Uuid;

use crate::keys::{ApprovalKey, LinkKeys, OfferKey, PublicKey, RoomId, Secret, Who};
use crate::{LinkError, LINK_VERSION};

const RECONNECT: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";
const PAIR: &str = "Noise_XKpsk3_25519_ChaChaPoly_BLAKE2s";
const MAX_INTRODUCTION: usize = 1024;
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
    /// Introduces a phone by the name its owner gave it, less anything that
    /// couldn't be shown.
    pub fn new(name: &str, approval_key: Option<ApprovalKey>) -> Self {
        Self {
            name: phone_name(name).unwrap_or_else(|_| "Phone".into()),
            approval_key,
        }
    }

    fn encode(&self) -> Result<Vec<u8>, LinkError> {
        check_name(&self.name)?;
        serde_json::to_vec(self)
            .ok()
            .filter(|json| json.len() <= MAX_INTRODUCTION)
            .ok_or(LinkError::TooLarge)
    }

    fn decode(json: &[u8]) -> Result<Self, LinkError> {
        serde_json::from_slice(json)
            .map_err(|_| LinkError::Protocol("an unreadable introduction"))
            .and_then(|introduction: Self| check_name(&introduction.name).map(|()| introduction))
    }
}

/// `name` as a phone may be called, when it is paired and when it is
/// renamed: less anything that couldn't be shown, and no longer than it may
/// be. One with nothing left to see is refused.
pub fn phone_name(name: &str) -> Result<String, LinkError> {
    let shown: String = name.chars().filter(|c| !misleads(*c)).collect();
    let shown: String = shown.trim().chars().take(MAX_NAME).collect();
    check_name(&shown).map(|()| shown)
}

fn check_name(name: &str) -> Result<(), LinkError> {
    let shown = name.chars().count() <= MAX_NAME
        && !name.chars().any(misleads)
        && name
            .chars()
            .any(|c| !c.is_whitespace() && !JOINERS.contains(&c));
    shown.then_some(()).ok_or(LinkError::Name)
}

/// Unseen, but part of how emoji and some languages are written.
const JOINERS: [char; 3] = ['\u{200c}', '\u{200d}', '\u{fe0f}'];

/// Whether `c` is a character a reader doesn't see, or one that turns or
/// breaks the line it is in.
pub fn unseen(c: char) -> bool {
    misleads(c) || JOINERS.contains(&c)
}

/// Whether a character could make a name on the approval screen read as
/// something else: one that isn't seen, or that turns or breaks the line.
fn misleads(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{200e}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}'
            | '\u{fe00}'..='\u{fe0e}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// What a handshake ended with.
pub(crate) struct Shaken {
    pub transport: TransportState,
    pub pairing: Option<Pairing>,
}

pub(crate) struct Pairing {
    pub hash: [u8; 32],
    /// The phone's key and what it said of itself, on the computer's side.
    pub introduced: Option<(PublicKey, Introduction)>,
}

pub(crate) enum Step {
    Shaking(Handshake),
    Shaken(Box<Shaken>),
}

pub(crate) struct Handshake {
    state: Box<HandshakeState>,
    /// Messages passed, either way.
    passed: u8,
    introduction: Vec<u8>,
}

/// The third message, which only a pairing has, is the phone's introduction.
const INTRODUCTION: u8 = 2;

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
        Some(key) => builder.remote_public_key(key.as_bytes())?,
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

    /// Takes the other end's next message: the answer to send, and what comes
    /// of it.
    pub(crate) fn take(mut self, message: &[u8]) -> Result<(Option<Vec<u8>>, Step), LinkError> {
        let introduction = self.read(message)?;
        let answer = (!self.state.is_handshake_finished())
            .then(|| self.write())
            .transpose()?;
        if !self.state.is_handshake_finished() {
            return Ok((answer, Step::Shaking(self)));
        }
        let pairing = (self.passed > INTRODUCTION)
            .then(|| self.pairing(introduction))
            .transpose()?;
        let transport = self.state.into_transport_mode()?;
        Ok((
            answer,
            Step::Shaken(Box::new(Shaken { transport, pairing })),
        ))
    }

    fn pairing(&self, introduction: Option<Introduction>) -> Result<Pairing, LinkError> {
        let introduced = introduction
            .map(|introduction| {
                self.state
                    .get_remote_static()
                    .and_then(|key| <[u8; 32]>::try_from(key).ok())
                    .ok_or(LinkError::Protocol("no key"))
                    .and_then(PublicKey::try_from)
                    .map(|key| (key, introduction))
            })
            .transpose()?;
        let hash = self.state.get_handshake_hash();
        Ok(Pairing {
            hash: hash.try_into().map_err(|_| snow::Error::Input)?,
            introduced,
        })
    }
}

#[cfg(test)]
mod tests {
    use zeroize::Zeroizing;

    use super::*;

    fn fixed(private: u8) -> LinkKeys {
        LinkKeys::from_private(Zeroizing::new([private; 32])).unwrap()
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
            let answered = match (&third, answerer) {
                (Some(third), Step::Shaking(answerer)) => answerer.take(third).unwrap().1,
                (None, answered) => answered,
                _ => panic!("the two ends finish together"),
            };
            let [Step::Shaken(dialed), Step::Shaken(answered)] = [dialer, answered] else {
                panic!("both ends finish");
            };
            let hash = |shaken: Box<Shaken>| shaken.pairing.map(|pairing| hex(&pairing.hash));
            let ends = [dialed, answered].map(hash);
            assert_eq!(ends[0], ends[1]);
            let messages = [Some(first), Some(second), third]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .concat();
            (
                blake3::hash(&messages).to_hex().to_string(),
                ends[0].clone(),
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
                Some("cb8fcc0fa0d81b2f107dd6f6bcba4190cd6dae73bc630e1eaf9efd3d22933200".into())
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
        assert!(
            named("Family \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f466} \u{2764}\u{fe0f}").is_ok()
        );
        for misleading in [
            "a\nb",
            "\u{200b}",
            "\u{3164}",
            "a\u{2028}b",
            "a\u{202e}b",
            "\u{200d}\u{fe0f}\u{200c}",
            "\u{1d173}",
            "\u{1bca0}",
        ] {
            assert_eq!(named(misleading), Err(LinkError::Name), "{misleading:?}");
        }
        assert!(named(&"a".repeat(MAX_NAME + 1)).is_err());
        let read = |json: &str| Introduction::decode(json.as_bytes()).is_ok();
        assert!(read(r#"{"name":"A phone","approvalKey":null}"#));
        assert!(!read(r#"{"name":"","approvalKey":null}"#));
        assert!(read(r#"{"name":"A phone","approvalKey":null,"later":1}"#));
    }

    #[test]
    fn a_phone_pairs_whatever_its_owner_calls_it() {
        let long = "é".repeat(MAX_NAME + 1);
        for (given, shown) in [
            ("Kitchen phone", "Kitchen phone"),
            (" a\u{202e}b\n", "ab"),
            ("\u{6cc}\u{200c}\u{647}", "\u{6cc}\u{200c}\u{647}"),
            (
                "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
                "\u{1f3f4}",
            ),
            (&long, &long[..MAX_NAME * 2]),
            ("\u{3164}", "Phone"),
            ("", "Phone"),
        ] {
            let introduction = Introduction::new(given, None);
            assert_eq!(introduction.name, shown);
            match phone_name(given) {
                Ok(renamed) => assert_eq!(renamed, shown),
                Err(why) => assert_eq!((why, shown), (LinkError::Name, "Phone")),
            }
            assert!(introduction.encode().is_ok());
        }
    }

    #[test]
    fn nothing_is_said_before_the_handshake_is_done() {
        let (phone, computer) = (fixed(1), fixed(2));
        let id = Uuid::from_u128(5);
        let room = RoomId([9; 32]);
        let mut early = noise(
            RECONNECT,
            &prologue(&room, Who::Phone(id)),
            &phone,
            Some(&computer.public()),
            None,
        )
        .unwrap()
        .build_initiator()
        .unwrap();
        let mut message = vec![0; MAX_MESSAGE];
        let length = early.write_message(b"early", &mut message).unwrap();
        let admission = Admission::Paired {
            phone: id,
            key: phone.public(),
        };
        let answerer = Handshake::answer(&room, &computer, &admission).unwrap();
        assert!(matches!(
            answerer.take(&message[..length]),
            Err(LinkError::Protocol("early data"))
        ));
    }
}
