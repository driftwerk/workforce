//! The conversation a CLI turn answers in: the transcript it continues, and
//! what of the conversation that transcript has not seen.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use workforce_agent::llm::types::{ContentBlock, LlmMessage, Role};
use workforce_common::channels::{is_crew_channel, DESK_CHANNEL};
use workforce_common::session::{EngineSlot, Session, SessionMessage, WordsAt};
use workforce_common::text::{text_hash, truncate_with_ellipsis};

use super::{CliKind, Continuity};
use crate::claude_code::ClaudeCodeResult;
use crate::cli_session::{
    outruns, transcript_window, workspace_lost, RotationPolicy, RotationReason,
};
use crate::serve::{build_prior_messages, SharedReplay};
use crate::turn_prompt::TURN_CONTEXT_HEADER;

/// The most bytes of history a catch-up block carries, from the newest back.
const CATCH_UP_BUDGET: usize = 24_000;
/// The most bytes a boss conversation in its Desk DM carries in the
/// catch-up of a fresh transcript: its work list, the person's own words
/// of the last day and the board are given it again besides, the rounds
/// it replays saying so in place of those words, and
/// [`BOSS_HISTORY_READ`] says where the rest is read.
pub(crate) const BOSS_CATCH_UP: usize = 12_000;
/// Said in a boss conversation's catch-up when its older lines are left out.
const BOSS_HISTORY_READ: &str = "[Older lines of this conversation are left out: crew.read with \
     agent_id set to your own and limit up to 100 reads your Desk DM with the person further back]";

/// What stands for the person's words a past round gave, in its catch-up,
/// when the turn gives them whole again: before the time they are given
/// under there.
const GIVEN_AGAIN: &str =
    "their words: given whole again with what the person said to you in the last day, under";

/// The shortest passage of a turn's input left out when its transcript
/// already holds it: shorter ones (headings, one-line notes) cost less than
/// the line that would stand for them.
const HELD_PASSAGE_CHARS: usize = 400;

/// The conversation a turn answers in: the session whose transcript it
/// continues, and what of its history the asker may see.
pub(crate) struct Conversation<'a> {
    pub session: &'a Session,
    pub replay: Option<&'a SharedReplay>,
    pub continuity: Continuity,
}

/// The transcript a turn's first round continues or starts.
pub(crate) struct Transcript {
    /// `None` for a turn that keeps none.
    pub(super) slot: Option<EngineSlot>,
    pub(super) resume: bool,
}

impl Transcript {
    /// The transcript `conversation` continues on `cli` with `model`: none
    /// for a one-shot turn; else the kept one unless it is due for rotation
    /// (a boss's own conversation also on its size; a boss's one
    /// conversation once the session's newest summary is the one it starts
    /// afresh from, or once it is past resuming in the window `model` runs
    /// it in) or the workspace it describes is gone, when a fresh one starts.
    pub(super) fn of(
        conversation: Option<&Conversation<'_>>,
        cli: CliKind,
        model: &str,
        rotation: &RotationPolicy,
        fresh_workspace: bool,
    ) -> Self {
        let Some(conversation) = conversation.filter(|c| c.continuity == Continuity::Session)
        else {
            return Self {
                slot: None,
                resume: false,
            };
        };
        let boss = conversation.session.is_boss_conversation();
        let due = |kept: &EngineSlot| match is_crew_channel(&conversation.session.channel) {
            _ if boss => (conversation.session.restarts_transcript(kept.id)
                || outruns(kept, model))
            .then_some(RotationReason::Size),
            true => rotation.crew_rotation(
                kept.turns,
                kept.last_reply_at,
                kept.context_tokens,
                transcript_window(kept, model),
                Utc::now(),
            ),
            false => rotation.rotation(kept.turns, kept.last_reply_at, Utc::now()),
        };
        match conversation.session.engine_slot(cli.slot_key()) {
            Some(kept)
                if due(&kept).is_none() && !workspace_lost(fresh_workspace, true, kept.turns) =>
            {
                Self {
                    slot: Some(kept),
                    resume: true,
                }
            }
            _ => Self::fresh(),
        }
    }

    pub(crate) fn fresh() -> Self {
        Self {
            slot: Some(EngineSlot::fresh()),
            resume: false,
        }
    }

    pub(super) fn keeps(&self) -> bool {
        self.slot.is_some()
    }

    /// The transcript a resumed turn continues; none when it starts afresh.
    fn resumed(&self) -> Option<&EngineSlot> {
        self.slot.as_ref().filter(|_| self.resume)
    }
}

/// What a turn's first round starts from: the conversation the transcript
/// has not seen, less the person's words the turn gives whole again
/// (`regiven`), then the task, less the passages of it the transcript
/// already holds.
pub(super) fn opening(
    task: &[ContentBlock],
    transcript: &Transcript,
    conversation: Option<&Conversation<'_>>,
    regiven: &BTreeMap<String, String>,
) -> Vec<ContentBlock> {
    let resumed = transcript.resumed();
    let holds = resumed.map(|slot| &slot.holds);
    conversation
        .and_then(|c| catch_up(c.session, resumed, c.replay, regiven))
        .map(|text| ContentBlock::Text { text })
        .into_iter()
        .chain(task.iter().map(readable).map(|block| match (block, holds) {
            (ContentBlock::Text { text }, Some(holds)) => ContentBlock::Text {
                text: unheld(&text, holds),
            },
            (block, _) => block,
        }))
        .collect()
}

/// How many characters `block` holds, when it is text.
fn text_chars(block: &ContentBlock) -> Option<usize> {
    match block {
        ContentBlock::Text { text } => Some(text.chars().count()),
        _ => None,
    }
}

/// How many characters each text block of `blocks` holds, in order, as
/// `24000,1800,9000`.
fn sized(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(text_chars)
        .map(|chars| chars.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// How many characters each `## ` section of `text` holds, in order, the
/// lead before the first counted first.
fn sectioned(text: &str) -> String {
    text.split("\n## ")
        .map(|section| section.chars().count().to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Logs, under [`crate::boss::TIMING`], how big each part of a boss
/// conversation's turn opens: its system prompt and each of its sections,
/// what it is owed whole on a fresh transcript, and of `opened`, the
/// [`opening`] its first round sends of `task`, its catch-up and each block
/// of the task less what the transcript holds; and each section of the
/// hub's per-turn context in `task`. Sizes alone, never text.
pub(super) fn read_out(
    system: &str,
    afresh: Option<&str>,
    task: &[ContentBlock],
    opened: &[ContentBlock],
    resumed: bool,
    conversation: &Conversation<'_>,
) {
    let (catch_up, sent) = opened.split_at(opened.len() - task.len());
    tracing::info!(
        target: crate::boss::TIMING,
        session = %conversation.session.id,
        resumed,
        system_chars = system.chars().count(),
        system_sections = %sectioned(system),
        owed_chars = afresh.filter(|_| !resumed).map_or(0, |a| a.chars().count()),
        catch_up_chars = catch_up.iter().filter_map(text_chars).sum::<usize>(),
        task_chars = %sized(sent),
        context_sections = %task
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } if text.starts_with(TURN_CONTEXT_HEADER) => {
                    Some(sectioned(text))
                }
                _ => None,
            })
            .unwrap_or_default(),
        "a boss turn's opening"
    );
}

/// What a turn's CLI said of the transcript it answered in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Reading {
    /// What its last model call read.
    pub(super) context_tokens: u64,
    /// What its first model call read.
    pub(super) opened_tokens: u64,
    /// The window it ran in; 0 when unsaid.
    pub(super) window: u32,
    /// The CLI compacted it during the turn.
    pub(super) compacted: bool,
}

impl Reading {
    /// What a round's `result` said.
    pub(super) fn of(result: &ClaudeCodeResult) -> Self {
        Self {
            context_tokens: result.context_tokens,
            opened_tokens: result.opened_tokens,
            window: result.context_window,
            compacted: result.compacted,
        }
    }

    /// This, then `next`, a later round's: opened where this did, as big
    /// as `next` says, in the window last said.
    pub(super) fn then(self, next: Self) -> Self {
        Self {
            context_tokens: next.context_tokens,
            opened_tokens: match self.opened_tokens {
                0 => next.opened_tokens,
                opened => opened,
            },
            window: match next.window {
                0 => self.window,
                said => said,
            },
            compacted: self.compacted || next.compacted,
        }
    }
}

/// Whether `session`'s transcript keeps the passages a turn gave it, to be
/// left out of the next turn's: a boss's own conversation's and a crew
/// channel's.
pub(super) fn keeps_passages(session: &Session) -> bool {
    session.is_boss_conversation() || is_crew_channel(&session.channel)
}

/// `slot` once a turn of `task`, asking its CLI for `model`, was answered
/// in it as `read` says, counted as a compaction with a fall in its size,
/// opened at its first turn's first call, in the last window its CLI said
/// and the model it said it for. One that `keeps` passages holds those it
/// was given, to be left out of the next turn's; none once the CLI
/// compacted, or when the size is unknown or fell (a compaction it didn't
/// say).
pub(super) fn answered(
    slot: EngineSlot,
    keeps: bool,
    task: &[ContentBlock],
    model: &str,
    read: Reading,
) -> EngineSlot {
    let fell = read.context_tokens > 0 && read.context_tokens < slot.context_tokens;
    let kept = keeps && !read.compacted && read.context_tokens > 0 && !fell;
    EngineSlot {
        turns: slot.turns + 1,
        compactions: slot.compactions + u64::from(read.compacted || fell),
        last_reply_at: Some(Utc::now()),
        context_tokens: read.context_tokens,
        opened_tokens: match slot.turns {
            0 => read.opened_tokens,
            _ => slot.opened_tokens,
        },
        window: match read.window {
            0 => slot.window,
            said => said,
        },
        window_model: match read.window {
            0 => slot.window_model.clone(),
            _ => model.to_string(),
        },
        holds: match kept {
            true => task
                .iter()
                .map(readable)
                .flat_map(|b| passages_of(&b))
                .collect(),
            false => BTreeSet::new(),
        },
        ..slot
    }
}

/// The hashes of `block`'s passages long enough to leave out.
fn passages_of(block: &ContentBlock) -> Vec<u64> {
    match block {
        ContentBlock::Text { text } => passages(text)
            .filter(|p| p.chars().count() >= HELD_PASSAGE_CHARS)
            .map(text_hash)
            .collect(),
        _ => Vec::new(),
    }
}

/// `text`'s passages: what blank lines separate.
fn passages(text: &str) -> impl Iterator<Item = &str> {
    text.split("\n\n")
}

/// `text` with each long passage `holds` names standing as a line that says
/// it is unchanged, opening with its own first words. A boss's goals are
/// given whole every time.
fn unheld(text: &str, holds: &BTreeSet<u64>) -> String {
    passages(text)
        .map(|p| {
            let held = p.chars().count() >= HELD_PASSAGE_CHARS
                && holds.contains(&text_hash(p))
                && !p.contains(workforce_core::desk::GOALS_MARKER);
            match held {
                true => format!(
                    "[Unchanged since it was given earlier in this conversation: “{}”]",
                    truncate_with_ellipsis(p.lines().next().unwrap_or_default().trim(), 80)
                ),
                false => p.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `block` as the CLI's input can carry it: a document, which it takes no
/// block for, becomes its extracted text.
fn readable(block: &ContentBlock) -> ContentBlock {
    match block {
        ContentBlock::Document { source } => ContentBlock::Text {
            text: workforce_agent::attachments::pdf::text_of("attachment", &source.data),
        },
        other => other.clone(),
    }
}

/// The conversation since `resumed`, the transcript a turn continues, last
/// saw it, up to the message being answered, scoped to what `replay`'s
/// viewer may see, newest kept first within [`CATCH_UP_BUDGET`], or
/// [`BOSS_CATCH_UP`] for a fresh transcript of a boss conversation in its
/// Desk DM, a boss's saying where the rest is read: from the last message
/// it saw, or the ones saved after it once a compaction removed it; for a
/// fresh transcript, from the last compaction summary. The person's words
/// a row carries that the turn gives whole again (`regiven`, by their
/// notice's key) stand as a line saying so ([`given_once`]), and only what
/// is left counts toward the budget. "After" is
/// by each message's own saved time: a session's messages are stamped by the
/// one hub that serves it, so the order holds without a clock shared across
/// hubs; the store keeps no sequence that a compaction doesn't renumber.
pub(crate) fn catch_up(
    session: &Session,
    resumed: Option<&EngineSlot>,
    replay: Option<&SharedReplay>,
    regiven: &BTreeMap<String, String>,
) -> Option<String> {
    let messages = &session.messages;
    let boss = session.is_boss_conversation() && session.channel == DESK_CHANNEL;
    let budget = match boss && resumed.is_none() {
        true => BOSS_CATCH_UP,
        false => CATCH_UP_BUDGET,
    };
    let synced = resumed
        .and_then(|slot| slot.synced_through.as_deref())
        .and_then(|id| messages.iter().position(|m| m.id == id));
    let compacted_after: Option<DateTime<Utc>> = resumed
        .filter(|slot| synced.is_none() && slot.synced_through.is_some())
        .and_then(|slot| slot.synced_at);
    let summary = messages.iter().rposition(|m| m.is_compaction_summary());
    let (from, summary) = match (synced, summary, compacted_after) {
        (Some(synced), Some(summary), _) if synced > summary => (synced + 1, None),
        (Some(synced), None, _) => (synced + 1, None),
        (None, _, Some(at)) => (
            messages
                .iter()
                .position(|m| m.timestamp > at)
                .unwrap_or(messages.len()),
            None,
        ),
        (_, Some(summary), _) => (summary + 1, Some(messages[summary].content.as_str())),
        (None, None, _) => (0, None),
    };
    let rows: Cow<[SessionMessage]> = match regiven.is_empty() {
        true => Cow::Borrowed(&messages[from..]),
        false => {
            let placed = session.words_at();
            messages[from..]
                .iter()
                .map(|m| {
                    given_once(
                        m,
                        placed.get(&m.id).map(Vec::as_slice).unwrap_or_default(),
                        regiven,
                    )
                })
                .collect()
        }
    };
    let rendered: Vec<String> = build_prior_messages(&rows, replay)
        .iter()
        .rev()
        .filter_map(render_line)
        .collect();
    let left_out = (boss && rendered.iter().map(String::len).sum::<usize>() > budget)
        .then_some(BOSS_HISTORY_READ);
    let lines: Vec<String> = rendered
        .into_iter()
        .scan(0usize, |spent, line| {
            let left = budget.checked_sub(*spent).filter(|left| *left > 0)?;
            *spent += line.len().min(left);
            Some(match line.len() > left {
                true => truncate_with_ellipsis(&line, left),
                false => line,
            })
        })
        .collect();
    if lines.is_empty() && summary.is_none() {
        return None;
    }
    let history = lines.into_iter().rev().collect::<Vec<_>>().join("\n\n");
    Some(
        [
            "[CONVERSATION SO FAR — what was said in this conversation that you have not seen; \
             the message to answer follows]"
                .to_string(),
        ]
        .into_iter()
        .chain(summary.map(str::to_string))
        .chain(left_out.map(str::to_string))
        .chain((!history.is_empty()).then_some(history))
        .collect::<Vec<_>>()
        .join("\n\n"),
    )
}

/// `message` with each of the person's words it carries, `at` where they
/// sit, that `regiven` gives whole again and that are longer than the line
/// saying where, standing as that line.
fn given_once(
    message: &SessionMessage,
    at: &[WordsAt],
    regiven: &BTreeMap<String, String>,
) -> SessionMessage {
    let mut placed: Vec<(std::ops::Range<usize>, String)> = at
        .iter()
        .filter_map(|w| {
            let said = format!("[{GIVEN_AGAIN} {}]", regiven.get(&w.key)?);
            w.within(&message.content)
                .filter(|words| words.len() > said.len())
                .map(|words| (words, said))
        })
        .collect();
    placed.sort_by_key(|(words, _)| std::cmp::Reverse(words.start));
    let (content, _) = placed.into_iter().fold(
        (message.content.clone(), message.content.len()),
        |(mut content, before), (words, said)| match words.end <= before {
            true => {
                let start = words.start;
                content.replace_range(words, &said);
                (content, start)
            }
            false => (content, before),
        },
    );
    SessionMessage {
        content,
        ..message.clone()
    }
}

/// `message` as a line of the catch-up; `None` when it has nothing to read.
fn render_line(message: &LlmMessage) -> Option<String> {
    let speaker = match message.role {
        Role::User => "user",
        Role::Assistant => "you",
    };
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::Image { .. } => Some("[image]".to_string()),
            ContentBlock::Document { .. } => Some("[document]".to_string()),
            _ => None,
        })
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then(|| format!("{speaker}: {text}"))
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use workforce_common::session::{CompactionKind, BOARD_HEAD, EARLIER_BOARD};

    use super::*;

    const CREW: &str = "desk:checkin:boss";

    const MODEL: &str = "claude-opus-5-6";

    fn long(word: &str) -> String {
        format!("{word} ").repeat(HELD_PASSAGE_CHARS / 4)
    }

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text {
            text: t.to_string(),
        }
    }

    fn task(parts: &[&str]) -> Vec<ContentBlock> {
        vec![text(&parts.join("\n\n"))]
    }

    #[test]
    fn an_opening_is_sized_by_its_text_blocks_alone() {
        let image = ContentBlock::image_base64("image/png", "AAAA".into());
        assert_eq!(
            sized(&[text("ünï"), image, text(""), text("abcd")]),
            "3,0,4"
        );
        assert_eq!(sized(&[]), "");
    }

    #[test]
    fn a_prompt_is_sized_by_its_sections_in_order() {
        assert_eq!(sectioned("lead\n## Één\nab\n## Two"), "4,6,3");
        assert_eq!(sectioned("no sections"), "11");
        assert_eq!(sectioned(""), "0");
    }

    fn read(context_tokens: u64, compacted: bool) -> Reading {
        Reading {
            context_tokens,
            compacted,
            ..Reading::default()
        }
    }

    fn resumed(slot: EngineSlot) -> Transcript {
        Transcript {
            slot: Some(slot),
            resume: true,
        }
    }

    fn said(blocks: &[ContentBlock]) -> String {
        blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_resumed_crew_transcript_is_given_only_the_passages_it_lacks() {
        let (directives, picture) = (long("directives"), long("picture"));
        let first = task(&["## Heading", &directives, &picture, "wake one"]);
        let slot = answered(
            EngineSlot::fresh(),
            true,
            &first,
            MODEL,
            read(30_000, false),
        );

        let next = task(&["## Heading", &directives, &long("changed"), "wake two"]);
        let opened = said(&opening(
            &next,
            &resumed(slot.clone()),
            None,
            &BTreeMap::new(),
        ));

        assert!(!opened.contains(&directives), "{opened}");
        assert!(opened.contains(
            "[Unchanged since it was given earlier in this conversation: “directives directives"
        ));
        assert!(
            opened.contains(&long("changed")),
            "a changed passage is given whole"
        );
        assert!(opened.starts_with("## Heading"), "a short one always is");
        assert!(opened.ends_with("wake two"));

        let fresh = Transcript {
            slot: Some(slot),
            resume: false,
        };
        assert!(
            said(&opening(&next, &fresh, None, &BTreeMap::new())).contains(&directives),
            "a fresh transcript is given everything"
        );
    }

    #[test]
    fn what_a_transcript_holds_is_kept_only_while_the_cli_never_compacted_it() {
        let first = task(&[&long("standing"), "wake"]);
        let grown = answered(
            EngineSlot::fresh(),
            true,
            &first,
            MODEL,
            read(30_000, false),
        );
        assert_eq!(grown.holds.len(), 1, "only the long passage");
        assert_eq!((grown.turns, grown.context_tokens), (1, 30_000));

        let fell = answered(grown.clone(), true, &first, MODEL, read(12_000, false));
        assert!(
            fell.holds.is_empty(),
            "its size fell: the CLI compacted it unsaid"
        );
        assert_eq!(fell.context_tokens, 12_000);
        assert_eq!(
            (grown.compactions, fell.compactions),
            (0, 1),
            "a fall in its size is counted as the compaction it was"
        );

        let regrown = answered(grown.clone(), true, &first, MODEL, read(155_000, true));
        assert!(
            regrown.holds.is_empty(),
            "compacted during the turn and grown past where it was: still dropped"
        );
        assert_eq!(regrown.compactions, 1, "and counted");
        assert!(
            !answered(grown.clone(), true, &first, MODEL, read(155_000, false))
                .holds
                .is_empty(),
            "grown with no compaction: kept"
        );

        assert!(
            answered(grown.clone(), true, &first, MODEL, read(0, false))
                .holds
                .is_empty(),
            "size unknown"
        );
        assert!(
            answered(grown, false, &first, MODEL, read(40_000, false))
                .holds
                .is_empty(),
            "one that keeps none"
        );
    }

    #[test]
    fn a_boss_conversation_s_fresh_transcript_catches_up_on_half_what_another_does_newest_first() {
        let long = |channel: &str, boss: bool| {
            let mut session = Session::new(channel, "person", "boss");
            if boss {
                session.metadata_object_mut().insert(
                    workforce_common::session::BOSS_KEY.into(),
                    serde_json::json!({}),
                );
            }
            for n in 0..40 {
                session.add_user_message(&format!("{n}: {}", "w".repeat(1_000)), None);
                session.add_assistant_message("Noted.", 1);
            }
            session
        };
        let boss = long(DESK_CHANNEL, true);
        let fresh = catch_up(&boss, None, None, &BTreeMap::new()).unwrap();
        let resumed = catch_up(&boss, Some(&EngineSlot::fresh()), None, &BTreeMap::new()).unwrap();
        let other = catch_up(&long(DESK_CHANNEL, false), None, None, &BTreeMap::new()).unwrap();
        let elsewhere = catch_up(&long(CREW, true), None, None, &BTreeMap::new()).unwrap();
        assert!(fresh.len() <= BOSS_CATCH_UP + 400, "{}", fresh.len());
        assert!(other.len() > CATCH_UP_BUDGET - 1_000 && other.len() <= CATCH_UP_BUDGET + 400);
        assert!(fresh.contains("39: "), "the newest first");
        assert!(!fresh.contains("20: ") && other.contains("20: "));
        assert!(fresh.contains(BOSS_HISTORY_READ), "where the rest is read");
        assert!(!other.contains(BOSS_HISTORY_READ));
        assert!(
            elsewhere.contains("20: ") && !elsewhere.contains(BOSS_HISTORY_READ),
            "a boss conversation off its Desk DM, whose lines crew.read doesn't read, keeps them"
        );
        assert!(
            resumed.contains("20: ") && resumed.contains(BOSS_HISTORY_READ),
            "a resumed transcript isn't given its work list again, so it keeps the whole budget"
        );
    }

    /// `session` once a boss turn was given `given` in a round after
    /// `regiven`, at its start or as the follow-up `follow_up`, its row
    /// marked as the turn marks it, and replied to.
    async fn given_in(
        mut session: Session,
        regiven: Option<String>,
        given: Vec<crate::boss::store::Notice>,
        follow_up: Option<&'static str>,
    ) -> Session {
        use crate::boss::closing::{mark_round, BossTurn};
        let (text, laid) = crate::boss::inbox::laid_out(regiven.as_deref(), &given, chrono_tz::UTC);
        let turn = BossTurn::new(
            "c:1".into(),
            match follow_up {
                None => &given[..],
                Some(_) => &[],
            },
        );
        if let Some(follow_up) = follow_up {
            turn.followed_up(follow_up, &given);
        }
        turn.lays_out(follow_up, laid);
        if let Some(board) = regiven.filter(|r| r.starts_with(BOARD_HEAD)) {
            turn.carries_board(board.len());
        }
        crate::boss::hands::within_boss_turn(Some(turn), async move {
            let row = session.add_user_message(&text, follow_up);
            mark_round(&mut session, &row, follow_up);
            session.add_assistant_message("Reply.", 1);
            session
        })
        .await
    }

    #[tokio::test]
    async fn a_catch_up_gives_the_person_s_words_once_where_the_turn_gives_them_whole_again() {
        let words = |key: &str, text: &str| {
            let said = crate::boss::closing::tests::said_in(key);
            crate::boss::store::Notice {
                notice: crate::boss::store::NewNotice {
                    text: text.into(),
                    ..said.notice.clone()
                },
                ..said
            }
        };
        let long = |name: &str| {
            format!(
                "«{name} words: {}»",
                "ship the export first — then the PRs ".repeat(4)
            )
        };
        let board = |n: usize| format!("{BOARD_HEAD} {n}]\n{}", "b".repeat(300));
        let session = Session::new(DESK_CHANNEL, "person", "boss");
        let session = given_in(
            session,
            Some(board(1)),
            vec![words("dm:a", &long("alpha")), words("dm:b", &long("bravo"))],
            None,
        )
        .await;
        let session = given_in(
            session,
            Some(board(2)),
            vec![words("dm:a", &long("alpha"))],
            None,
        )
        .await;
        let mut session = given_in(
            session,
            None,
            vec![words("dm:c", &long("charlie")), words("dm:d", "«yes»")],
            Some("boss:c:1:1"),
        )
        .await;
        session.add_user_message("and now?", None);
        assert_eq!(
            session.cut_superseded_boards(),
            1,
            "the first board, after its row was marked"
        );

        let regiven = BTreeMap::from([
            ("dm:a".to_string(), "Thu 14:02".to_string()),
            ("dm:c".to_string(), "Thu 14:03".to_string()),
            ("dm:d".to_string(), "Thu 14:03".to_string()),
        ]);
        let caught = catch_up(&session, None, None, &regiven).unwrap();
        assert!(!caught.contains("alpha words"), "{caught}");
        assert_eq!(
            caught
                .matches(&format!("[{GIVEN_AGAIN} Thu 14:02]"))
                .count(),
            2,
            "in each round that gave them: {caught}"
        );
        assert!(
            caught.contains("bravo words"),
            "not given whole again, they stay"
        );
        assert!(
            !caught.contains("charlie words")
                && caught.contains(&format!("[{GIVEN_AGAIN} Thu 14:03]")),
            "a follow-up's too: {caught}"
        );
        assert!(
            caught.contains("«yes»"),
            "words no longer than the line saying where stay: {caught}"
        );
        assert!(caught.contains(EARLIER_BOARD) && caught.contains(&board(2)));
        assert!(
            caught.contains("the person wrote to you"),
            "each entry's head stays"
        );
        assert_eq!(caught.matches("Reply.").count(), 3, "every reply stays");

        let unsaid = catch_up(&session, None, None, &BTreeMap::new()).unwrap();
        assert!(
            unsaid.contains("alpha words") && unsaid.contains("charlie words"),
            "a turn given none of them whole again is given them all"
        );
    }

    #[test]
    fn a_boss_s_own_conversation_and_a_crew_channel_keep_their_passages() {
        let mut dm = Session::new(workforce_common::channels::DESK_CHANNEL, "person", "boss");
        assert!(!keeps_passages(&dm), "the person's own DM");
        dm.metadata_object_mut().insert(
            workforce_common::session::BOSS_KEY.into(),
            serde_json::json!({}),
        );
        assert!(
            keeps_passages(&dm),
            "the boss's one conversation, on its DM"
        );
        assert!(keeps_passages(&Session::new(CREW, "person", "boss")));
        assert!(!keeps_passages(&Session::new("web", "person", "boss")));
    }

    #[test]
    fn a_transcript_keeps_the_floor_it_opened_at_and_the_last_window_said_with_its_model() {
        let said = |context_tokens, opened_tokens, window| Reading {
            context_tokens,
            opened_tokens,
            window,
            compacted: false,
        };
        let first = task(&["wake"]);
        let opened = answered(
            EngineSlot::fresh(),
            true,
            &first,
            MODEL,
            said(90_000, 74_000, 1_000_000),
        );
        assert_eq!(
            (
                opened.opened_tokens,
                opened.window,
                opened.window_model.as_str()
            ),
            (74_000, 1_000_000, MODEL)
        );
        let next = answered(opened, true, &first, "opus", said(120_000, 95_000, 0));
        assert_eq!(
            (next.opened_tokens, next.window, next.window_model.as_str()),
            (74_000, 1_000_000, MODEL),
            "a later turn's first call isn't where it opened, and an unsaid window keeps the last and its model"
        );
        let unopened = answered(EngineSlot::fresh(), true, &first, MODEL, said(0, 0, 0));
        assert_eq!(
            answered(unopened, true, &first, MODEL, said(90_000, 80_000, 0)).opened_tokens,
            0,
            "a first turn that said no call leaves no floor"
        );
    }

    #[test]
    fn a_turn_s_reading_opens_at_its_first_round_and_ends_as_its_last_said() {
        let first = Reading {
            context_tokens: 80_000,
            opened_tokens: 70_000,
            window: 1_000_000,
            compacted: true,
        };
        let last = Reading {
            context_tokens: 0,
            opened_tokens: 85_000,
            window: 0,
            compacted: false,
        };
        assert_eq!(
            Reading::default().then(first).then(last),
            Reading {
                context_tokens: 0,
                opened_tokens: 70_000,
                window: 1_000_000,
                compacted: true,
            }
        );
    }

    #[test]
    fn a_boss_transcript_past_resuming_in_the_window_of_the_model_asked_for_starts_afresh() {
        let mut session = Session::new(workforce_common::channels::DESK_CHANNEL, "person", "boss");
        session.metadata_object_mut().insert(
            workforce_common::session::BOSS_KEY.into(),
            serde_json::json!({}),
        );
        let slot = EngineSlot {
            turns: 12,
            context_tokens: 300_000,
            window: 1_000_000,
            window_model: MODEL.into(),
            ..EngineSlot::fresh()
        };
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &slot);
        let of = |model: &str| {
            let conversation = Conversation {
                session: &session,
                replay: None,
                continuity: Continuity::Session,
            };
            Transcript::of(
                Some(&conversation),
                CliKind::ClaudeCode,
                model,
                &RotationPolicy::default(),
                false,
            )
        };
        assert!(of(MODEL).resume, "well within the 1M its CLI said");
        let switched = of("claude-sonnet-5-5");
        assert!(
            !switched.resume,
            "another model may run in 200k: past resuming before the CLI errors"
        );
        assert_ne!(switched.slot.map(|s| s.id), Some(slot.id));
        assert!(of("sonnet[1m]").resume, "one that asks for 1M");

        let near_full = EngineSlot {
            context_tokens: 170_000,
            window: 200_000,
            window_model: "claude-sonnet-5-5".into(),
            ..slot.clone()
        };
        let mut fuller = session.clone();
        fuller.set_engine_slot(CliKind::ClaudeCode.slot_key(), &near_full);
        let conversation = Conversation {
            session: &fuller,
            replay: None,
            continuity: Continuity::Session,
        };
        assert!(
            !Transcript::of(
                Some(&conversation),
                CliKind::ClaudeCode,
                "claude-sonnet-5-5",
                &RotationPolicy::default(),
                false,
            )
            .resume,
            "past resuming in the window it ran in: afresh before the CLI must compact it"
        );
    }

    /// A session whose transcript saw "old question" and "old answer", then
    /// a compaction removed both, then "asked meanwhile" came, then the
    /// message being answered.
    fn compacted_away() -> (Session, EngineSlot) {
        let mut session = Session::new(CREW, "person", "boss");
        let base = Utc::now() - TimeDelta::minutes(10);
        session.add_user_message("old question", None);
        session.add_assistant_message("old answer", 5);
        for (n, m) in session.messages.iter_mut().enumerate() {
            m.timestamp = base + TimeDelta::seconds(n as i64);
        }
        let last = session.messages.last().unwrap();
        let slot = EngineSlot {
            synced_through: Some(last.id.clone()),
            synced_at: Some(last.timestamp),
            ..EngineSlot::fresh()
        };
        session.compact_with_summary("What was said before.", 0, CompactionKind::Summarisation);
        session.add_user_message("asked meanwhile", None);
        session.add_user_message("now", None);
        (session, slot)
    }

    #[test]
    fn a_boss_conversation_starts_its_transcript_afresh_only_from_the_summary_made_for_it() {
        let mut session = Session::new(CREW, "person", "boss");
        session.metadata_object_mut().insert(
            workforce_common::session::BOSS_KEY.into(),
            serde_json::json!({}),
        );
        let slot = EngineSlot {
            turns: 40,
            context_tokens: 150_000,
            ..EngineSlot::fresh()
        };
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &slot);
        session.add_user_message("old question", None);
        session.add_assistant_message("old answer", 5);
        let of = |session: &Session| {
            let conversation = Conversation {
                session,
                replay: None,
                continuity: Continuity::Session,
            };
            Transcript::of(
                Some(&conversation),
                CliKind::ClaudeCode,
                "claude-sonnet-5",
                &RotationPolicy::default(),
                false,
            )
        };
        assert!(of(&session).resume, "never rolled over on its own");
        session.compact_with_summary("Before.", 0, CompactionKind::Summarisation);
        assert!(of(&session).resume, "a summary made for itself alone");
        let before = session.newest_summary().map(|m| m.id.clone());
        session.restart_from_summary(before.as_deref(), &[slot.id]);
        assert!(
            of(&session).resume,
            "only a summary newer than the one there is marked"
        );
        session.add_user_message("more", None);
        session.compact_with_summary("All of it.", 0, CompactionKind::Summarisation);
        session.restart_from_summary(before.as_deref(), &[slot.id]);
        let fresh = of(&session);
        assert!(!fresh.resume, "started afresh from the summary made for it");
        assert_ne!(fresh.slot.map(|s| s.id), Some(slot.id));
        assert!(catch_up(&session, None, None, &BTreeMap::new())
            .unwrap()
            .contains("All of it."));
    }

    #[test]
    fn a_resumed_transcript_is_never_given_the_summary_of_what_it_holds() {
        let (session, slot) = compacted_away();
        let caught = catch_up(&session, Some(&slot), None, &BTreeMap::new()).unwrap();
        assert!(caught.contains("asked meanwhile"), "{caught}");
        assert!(!caught.contains("What was said before."), "{caught}");
        assert!(!caught.contains("old answer"), "{caught}");
    }

    #[test]
    fn a_fresh_transcript_or_one_kept_before_its_message_s_time_was_gets_the_summary() {
        let (session, slot) = compacted_away();
        assert!(catch_up(&session, None, None, &BTreeMap::new())
            .unwrap()
            .contains("What was said before."));
        let older = EngineSlot {
            synced_at: None,
            ..slot
        };
        assert!(catch_up(&session, Some(&older), None, &BTreeMap::new())
            .unwrap()
            .contains("What was said before."));
    }
}
