//! A card offering to move the person's words in main to one channel's
//! work (DW-927 §5.3), answered once channels are retired (DW-1231 §3.5):
//! their words stay in main, where the boss answers them.

use workforce_desk::open_item::{move_card_of, OpenItem};

use crate::desk_crew::CrewHub;

/// The answer on a move card that moved the words.
const MOVE: &str = "Move it there";

/// What the person is told of their answer moving their words.
const STAY: &str = "Channels are retired, so your words stay in main.";

/// The channel and row of main `answer` to the card keyed `key`, one of
/// `options`, would have moved: none for an answer that keeps them.
fn moving<'a>(key: &'a str, options: &[String], answer: &str) -> Option<(uuid::Uuid, &'a str)> {
    let answer = answer.trim();
    (options
        .iter()
        .any(|o| o.trim().eq_ignore_ascii_case(answer))
        && answer.eq_ignore_ascii_case(MOVE))
    .then(|| move_card_of(key))
    .flatten()
}

impl CrewHub {
    /// What the person is told of their `answer` to `closed`, a move card
    /// they settled: none when it is no such card, or keeps their words;
    /// else that they stay in main.
    pub(crate) fn move_answer(
        &self,
        closed: &OpenItem,
        answer: &str,
    ) -> Option<Result<String, String>> {
        moving(&closed.dedupe_key, &closed.options, answer).map(|_| Ok(STAY.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_card_names_its_channel_and_row_and_moves_only_on_its_answer() {
        let channel = uuid::Uuid::new_v4();
        let key = workforce_desk::open_item::move_card_key(channel, "row-1");
        let options = vec![MOVE.to_string(), "Keep here".to_string()];
        assert_eq!(
            moving(&key, &options, " move it there "),
            Some((channel, "row-1"))
        );
        assert_eq!(moving(&key, &options, "Keep here"), None);
        assert_eq!(moving("ask:x", &options, MOVE), None);
    }
}
