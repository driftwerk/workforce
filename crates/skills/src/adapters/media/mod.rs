//! What the connectors that make media share: their accounts and the
//! requests made on them ([`account`]), their tools' common shape
//! ([`tools`]), the provider's own list of models, read live ([`models`]), a
//! guarded download of what it made ([`download`]), the file that becomes in
//! the conversation ([`stage`]), and what takes a job of minutes to make
//! ([`jobs`]).

pub mod account;
pub mod choice;
pub mod download;
pub mod jobs;
pub mod ledger;
pub mod models;
pub mod stage;
pub mod tools;

/// What a connector makes, which says what files it may bring in and how big.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Image,
    Video,
}

impl Kind {
    pub fn noun(self) -> &'static str {
        match self {
            Kind::Audio => "audio",
            Kind::Image => "image",
            Kind::Video => "video",
        }
    }

    /// The largest file of this kind taken from a provider.
    pub fn max_bytes(self) -> usize {
        match self {
            Kind::Audio | Kind::Image => 50 * 1024 * 1024,
            Kind::Video => 256 * 1024 * 1024,
        }
    }

    /// `bytes`' media type, told from the bytes themselves and never from
    /// what the provider said; refused when it isn't this kind of file.
    pub fn check(self, bytes: &[u8]) -> eyre::Result<&'static str> {
        let mime = crate::adapters::utils::sniff_mime(bytes);
        mime.filter(|m| m.split('/').next() == Some(self.noun()))
            .ok_or_else(|| {
                eyre::eyre!(
                    "the provider's file is not {} ({})",
                    self.noun(),
                    mime.unwrap_or("an unknown type")
                )
            })
    }
}

/// `text` with every one of `secrets` taken out, for a provider that quotes
/// a key back in its error. Keys here have no shape a pattern could find.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .map(|s| s.trim())
        .filter(|s| s.len() >= 4)
        .fold(text.to_string(), |t, s| t.replace(s, "[hidden]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_known_by_its_bytes_and_held_to_its_kind() {
        assert_eq!(Kind::Image.check(b"\x89PNG\r\n").unwrap(), "image/png");
        assert_eq!(Kind::Audio.check(b"ID3\x04").unwrap(), "audio/mpeg");
        assert_eq!(
            Kind::Video.check(b"\0\0\0\x18ftypisom").unwrap(),
            "video/mp4"
        );
        for (kind, bytes) in [
            (Kind::Video, &b"\x89PNG\r\n"[..]),
            (Kind::Image, b"<html>no</html>"),
            (Kind::Audio, b"{\"error\":1}"),
        ] {
            assert!(kind.check(bytes).is_err(), "{kind:?}");
        }
    }

    #[test]
    fn a_key_quoted_back_is_hidden() {
        assert_eq!(
            scrub("bad key fake-key-1 given", &["fake-key-1"]),
            "bad key [hidden] given"
        );
        assert_eq!(scrub("fine", &[""]), "fine");
    }
}
