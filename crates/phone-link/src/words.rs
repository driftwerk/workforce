use std::fmt;

/// The BIP 39 English list: 2048 short words, none alike in its first four
/// letters.
const LIST: &str = include_str!("words.txt");

/// Three words both screens show while pairing, from the handshake's hash. A
/// second phone that photographed the code would show different ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Words(pub [&'static str; 3]);

impl Words {
    pub(crate) fn of(handshake_hash: &[u8]) -> Self {
        let bits = handshake_hash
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
        assert_eq!(Words::of(&[0; 32]).to_string(), "abandon abandon abandon");
        assert_eq!(Words::of(&[0xff; 32]).to_string(), "zoo zoo zoo");
    }

    #[test]
    fn each_word_has_its_own_bits() {
        let words =
            |first_33_bits: u64| Words::of(&(first_33_bits << 31).to_be_bytes()).to_string();
        assert_eq!(words(1 << 22), "ability abandon abandon");
        assert_eq!(words(1 << 11), "abandon ability abandon");
        assert_eq!(words(1), "abandon abandon ability");
    }
}
