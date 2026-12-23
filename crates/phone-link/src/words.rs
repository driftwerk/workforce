use std::fmt;

/// The BIP 39 English list: 2048 short words, none alike in its first four
/// letters.
const LIST: &str = include_str!("words.txt");

/// Three words both screens show while pairing. A second phone that
/// photographed the code would show different ones.
///
/// They come from the handshake and from random bytes the computer adds only
/// once the phone has said everything the handshake holds: a phone that knows
/// the words it wants can't search for a handshake that gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Words(pub [&'static str; 3]);

impl Words {
    pub(crate) fn of(handshake: &[u8; 32], added: &[u8; 32]) -> Self {
        Self::from_bits(&blake3::derive_key(
            "desk phone link 2026-12 words",
            &[handshake.as_slice(), added].concat(),
        ))
    }

    fn from_bits(bytes: &[u8]) -> Self {
        let bits = bytes
            .iter()
            .take(5)
            .fold(0_u64, |bits, byte| bits << 8 | u64::from(*byte));
        Self([29, 18, 7].map(|shift| {
            let at = usize::try_from(bits >> shift & 0x7ff).unwrap_or_default();
            LIST.lines().nth(at).unwrap_or_default()
        }))
    }
}

impl fmt::Display for Words {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_eleven_bits_is_a_word() {
        assert_eq!(LIST.lines().count(), 2048);
        assert!(LIST.lines().all(|word| !word.is_empty()));
        assert_eq!(
            Words::from_bits(&[0; 32]).to_string(),
            "abandon abandon abandon"
        );
        assert_eq!(Words::from_bits(&[0xff; 32]).to_string(), "zoo zoo zoo");
    }

    #[test]
    fn each_word_has_its_own_bits() {
        let words =
            |first_33_bits: u64| Words::from_bits(&(first_33_bits << 31).to_be_bytes()).to_string();
        assert_eq!(words(1 << 22), "ability abandon abandon");
        assert_eq!(words(1 << 11), "abandon ability abandon");
        assert_eq!(words(1), "abandon abandon ability");
    }

    #[test]
    fn what_the_computer_adds_changes_them() {
        assert_ne!(Words::of(&[1; 32], &[1; 32]), Words::of(&[1; 32], &[2; 32]));
        assert_ne!(Words::of(&[1; 32], &[1; 32]), Words::of(&[2; 32], &[1; 32]));
    }
}
