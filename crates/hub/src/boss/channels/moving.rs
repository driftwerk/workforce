//! A card offering to move the person's words in main to one channel's
//! work (DW-927 §5.3), answered once channels are retired (DW-1231 §3.5):
//! their words stay in main, where the boss answers them.

use workforce_desk::open_item::{move_card_of, OpenItem};

use crate::desk_crew::CrewHub;

/// The answer on a move card that moved the words.
const MOVE: &str = "Move it there";

/// What the person is told of their answer moving their words.
const STAY: &str = "Channels are retired, so your words stay in main.";

/// Whether `answer` to the card keyed `key`, one of `options`, asked for
/// the words to be moved.
fn moves(key: &str, options: &[String], answer: &str) -> bool {
    let answer = answer.trim();
    move_card_of(key).is_some()
        && answer.eq_ignore_ascii_case(MOVE)
        && options
            .iter()
            .any(|o| o.trim().eq_ignore_ascii_case(answer))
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
        moves(&closed.dedupe_key, &closed.options, answer).then(|| Ok(STAY.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_card_moves_only_on_its_answer() {
        let key = workforce_desk::open_item::move_card_key(uuid::Uuid::new_v4(), "row-1");
        let options = vec![MOVE.to_string(), "Keep here".to_string()];
        assert!(moves(&key, &options, " move it there "));
        assert!(!moves(&key, &options, "Keep here"));
        assert!(!moves("ask:x", &options, MOVE));
    }
}
