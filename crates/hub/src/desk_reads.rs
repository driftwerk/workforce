//! How far a person has read their Desk DMs, kept beside the conversation
//! on the agent's own hub so every Desk of theirs agrees, and what is
//! unread after it: counted from the transcript, newest first.

use chrono::{DateTime, SubsecRound, Utc};
use workforce_common::channels::desk::{DeliveryKind, DeskMark, ReadPoint, DESK_CHANNEL};
use workforce_common::session::SessionStore;
use workforce_desk::{Author, ConversationRead, ConversationUnread, Cursor, Page, Said, Speaker};

/// The most unread messages one conversation counts before it says so.
pub(crate) const UNREAD_CAP: i64 = 100;

/// What is unread on `page`, a conversation's newest messages oldest
/// first, after `point` (or `floor`, when it is later): the agent's
/// messages, a notice only new, and a boss's asides ([`DeskMark::is_aside`])
/// and the rows its children hang on ([`DeskMark::is_anchor`]) not at all,
/// though marking it read passes them. `more` says older messages remain
/// beyond the page.
///
/// A point is kept to the microsecond, as Postgres keeps time, and a
/// message in the live session is stamped to the nanosecond: it is
/// compared at the microsecond, or the message a point was set at would
/// read as after it.
pub(crate) fn unread_of(
    page: &Page,
    point: Option<&ReadPoint>,
    floor: DateTime<Utc>,
) -> ConversationUnread {
    let from = point.map_or(floor, |p| p.at.max(floor));
    let theirs: Vec<_> = page
        .messages
        .iter()
        .filter(|m| m.from == Author::Agent)
        .collect();
    let unread: Vec<_> = theirs
        .iter()
        .filter(|m| {
            m.at.trunc_subsecs(6) > from
                && !m
                    .mark
                    .as_ref()
                    .is_some_and(|mark: &DeskMark| mark.is_aside() || mark.is_anchor())
        })
        .rev()
        .take(UNREAD_CAP as usize)
        .collect();
    let notice = |m: &&&workforce_desk::Said| {
        m.mark
            .as_ref()
            .is_some_and(|mark| mark.delivery == Some(DeliveryKind::Notice))
    };
    let reached_start = page
        .messages
        .first()
        .is_none_or(|m| m.at.trunc_subsecs(6) <= from);
    ConversationUnread {
        count: unread.len() as i64,
        for_you: unread.iter().filter(|m| !notice(m)).count() as i64,
        first: unread.last().map(|m| m.id.clone()),
        last: theirs.last().map(|m| ConversationRead {
            at: m.at,
            message_id: Some(m.id.clone()),
        }),
        capped: unread.len() as i64 >= UNREAD_CAP || (page.more && !reached_start),
    }
}

/// `said`, a thread's messages, with those of `answers` it hasn't already,
/// both oldest first: each before the first message said after it, so
/// `said` keeps its order.
pub(crate) fn with_answers(mut said: Vec<Said>, answers: &[Said]) -> Vec<Said> {
    for answer in answers {
        if said.iter().any(|m| m.id == answer.id) {
            continue;
        }
        let at = said
            .iter()
            .position(|m| m.at > answer.at)
            .unwrap_or(said.len());
        said.insert(at, answer.clone());
    }
    said
}

/// What is unread in a thread whose newest messages are `page`, after
/// `point` as [`unread_of`] has it, with `answers`, those its DM holds,
/// oldest first. An answer is in both places, so one read in the DM
/// (`in_dm`) is read here too; marking the thread read passes them all.
pub(crate) fn thread_unread(
    page: &Page,
    answers: &[Said],
    point: Option<&ReadPoint>,
    in_dm: Option<&ReadPoint>,
    floor: DateTime<Utc>,
) -> ConversationUnread {
    if answers.is_empty() {
        return unread_of(page, point, floor);
    }
    // One older than the page is counted no more than the thread's own
    // messages from then are: the count says it is capped.
    let from = page.messages.first().filter(|_| page.more).map(|m| m.at);
    let fresh: Vec<Said> = answers
        .iter()
        .filter(|m| from.is_none_or(|from| m.at >= from))
        .filter(|m| in_dm.is_none_or(|p| m.at.trunc_subsecs(6) > p.at))
        .cloned()
        .collect();
    let whole = Page {
        messages: with_answers(page.messages.clone(), &fresh),
        more: page.more,
        ..Page::default()
    };
    let unread = unread_of(&whole, point, floor);
    let newest = answers.last().map(|m| ConversationRead {
        at: m.at,
        message_id: Some(m.id.clone()),
    });
    ConversationUnread {
        last: match (unread.last, newest) {
            (Some(own), Some(answer)) if own.at >= answer.at => Some(own),
            (own, answer) => answer.or(own),
        },
        ..unread
    }
}

/// How many messages a count reads back at most: enough for the cap, the
/// person's own between the agent's.
const COUNT_READ: usize = 200;

/// `owner`'s point on their DM with `agent` in `store`, and what is unread
/// after it, or after `floor` when it is later.
pub(crate) fn dm_unread(
    store: &dyn SessionStore,
    agent: &str,
    owner: &str,
    floor: DateTime<Utc>,
) -> eyre::Result<(Option<ConversationRead>, ConversationUnread)> {
    unread_on(store, agent, owner, DESK_CHANNEL, floor)
}

/// [`dm_unread`] on `channel`, one of `owner`'s Desk conversations with
/// `agent`: their DM, or a thread of it.
pub(crate) fn unread_on(
    store: &dyn SessionStore,
    agent: &str,
    owner: &str,
    channel: &str,
    floor: DateTime<Utc>,
) -> eyre::Result<(Option<ConversationRead>, ConversationUnread)> {
    let point = store.desk_read(owner, channel)?;
    let page = crate::desk_conversations::page(
        store,
        &Speaker::agent(agent, agent),
        owner,
        channel,
        Cursor::Newest,
        COUNT_READ,
    )
    .map_err(|e| eyre::eyre!("{e}"))?;
    Ok((
        point.as_ref().map(ConversationRead::of),
        unread_of(&page, point.as_ref(), floor),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-30T10:00:00Z")
            .unwrap()
            .to_utc()
            + chrono::Duration::seconds(s)
    }

    fn said(id: &str, from: Author, s: i64, delivery: Option<DeliveryKind>) -> Said {
        Said {
            id: id.into(),
            from,
            author: Speaker::agent("allan", "Allan"),
            text: "a line".into(),
            at: at(s),
            desk: None,
            mark: delivery.map(|d| DeskMark {
                delivery: Some(d),
                ..DeskMark::default()
            }),
            attachments: Vec::new(),
            client_id: None,
            seq: None,
        }
    }

    /// A point is kept to the microsecond and a live message is stamped to
    /// the nanosecond: reading through a message leaves nothing after it.
    #[test]
    fn a_message_is_read_by_a_point_kept_to_the_microsecond() {
        let mut m = said("a1", Author::Agent, 1, None);
        m.at += chrono::Duration::nanoseconds(1_234_567);
        let page = Page {
            messages: vec![m.clone()],
            more: false,
            ..Page::default()
        };
        let point = ReadPoint {
            at: m.at.trunc_subsecs(6),
            message: Some("a1".into()),
        };
        assert!(
            point.at < m.at,
            "the point is kept shorter than the message"
        );
        let unread = unread_of(&page, Some(&point), at(0));
        assert_eq!((unread.count, unread.for_you), (0, 0));
    }

    #[test]
    fn a_dms_unread_is_the_agents_messages_after_the_point_a_notice_only_new() {
        let page = Page {
            messages: vec![
                said("a1", Author::Agent, 1, None),
                said("u1", Author::User, 2, None),
                said("a2", Author::Agent, 3, None),
                said("a3", Author::Agent, 4, Some(DeliveryKind::Notice)),
                said("a4", Author::Agent, 5, Some(DeliveryKind::Reminder)),
                said("u2", Author::User, 6, None),
            ],
            more: false,
            ..Page::default()
        };
        let point = ReadPoint {
            at: at(1),
            message: Some("a1".into()),
        };
        let unread = unread_of(&page, Some(&point), at(0));
        assert_eq!(
            (
                unread.count,
                unread.for_you,
                unread.first.as_deref(),
                unread.capped
            ),
            (3, 2, Some("a2"), false)
        );
        assert_eq!(
            unread.last,
            Some(ConversationRead {
                at: at(5),
                message_id: Some("a4".into())
            }),
            "marking it read moves to the agent's newest"
        );
        assert_eq!(
            unread_of(&page, None, at(4)).count,
            1,
            "counted from the floor"
        );
        let read = ReadPoint {
            at: at(9),
            message: None,
        };
        assert_eq!(unread_of(&page, Some(&read), at(0)).count, 0);
    }

    /// `aside`, said after the point, is unread in no way, and marking the
    /// DM read passes it.
    fn is_never_new(aside: DeskMark) {
        let page = Page {
            messages: vec![
                said("a1", Author::Agent, 1, None),
                Said {
                    mark: Some(aside),
                    ..said("a2", Author::Agent, 2, None)
                },
            ],
            more: false,
            ..Page::default()
        };
        let point = ReadPoint {
            at: at(1),
            message: Some("a1".into()),
        };
        let unread = unread_of(&page, Some(&point), at(0));
        assert_eq!(
            (unread.count, unread.for_you, unread.first, unread.capped),
            (0, 0, None, false)
        );
        assert_eq!(
            unread.last,
            Some(ConversationRead {
                at: at(2),
                message_id: Some("a2".into())
            })
        );
    }

    #[test]
    fn a_boss_conversations_notice_row_is_never_new() {
        is_never_new(DeskMark {
            delivery: Some(DeliveryKind::Notice),
            noticed: true,
            notice: Some("turn_end".into()),
            ..DeskMark::default()
        });
    }

    #[test]
    fn a_row_a_child_hangs_on_is_never_new() {
        is_never_new(DeskMark {
            noticed: true,
            channel: Some("a-child".into()),
            ..DeskMark::default()
        });
    }

    #[test]
    fn a_boss_conversations_working_note_is_never_new() {
        is_never_new(DeskMark {
            note: true,
            ..DeskMark::default()
        });
    }

    #[test]
    fn a_plain_notice_is_still_new() {
        let page = Page {
            messages: vec![said("a1", Author::Agent, 1, Some(DeliveryKind::Notice))],
            more: false,
            ..Page::default()
        };
        let unread = unread_of(&page, None, at(0));
        assert_eq!(
            (unread.count, unread.for_you, unread.first.as_deref()),
            (1, 0, Some("a1"))
        );
    }

    /// A thread of the DM, a work channel's place, counts what is unread in
    /// it alone, from the floor.
    #[test]
    fn a_threads_unread_is_its_own() {
        use workforce_common::session::{InMemorySessionStore, SessionStore};
        let store = InMemorySessionStore::new();
        let mut dm = store.get_or_create(DESK_CHANNEL, "ann", "scout").unwrap();
        dm.add_assistant_message("in the DM", 1);
        store.save(&dm).unwrap();
        let channel =
            workforce_common::channels::desk::dm_thread_channel(&uuid::Uuid::new_v4().to_string());
        let mut thread = store.get_or_create(&channel, "ann", "scout").unwrap();
        thread.add_user_message("go on", None);
        thread.add_assistant_message("on it", 1);
        thread.add_assistant_message("done", 1);
        store.save(&thread).unwrap();
        for m in &thread.messages {
            store.append_to_archive(&thread.id, m).unwrap();
        }
        let long_ago = Utc::now() - chrono::Duration::days(1);
        let (read, unread) = unread_on(&store, "scout", "ann", &channel, long_ago).unwrap();
        assert_eq!(read, None, "this store keeps no points");
        assert_eq!((unread.count, unread.for_you), (2, 2));
        let (_, none) = unread_on(&store, "scout", "ann", &channel, Utc::now()).unwrap();
        assert_eq!(none.count, 0, "nothing after the floor");
    }

    #[test]
    fn a_count_stops_at_its_cap_or_where_the_page_did() {
        let many = Page {
            messages: (0..150)
                .map(|i| said(&format!("a{i}"), Author::Agent, i + 1, None))
                .collect(),
            more: true,
            ..Page::default()
        };
        let unread = unread_of(&many, None, at(0));
        assert_eq!((unread.count, unread.capped), (UNREAD_CAP, true));
        assert_eq!(unread.first.as_deref(), Some("a50"), "the newest hundred");
        let short = Page {
            messages: vec![said("a1", Author::Agent, 5, None)],
            more: true,
            ..Page::default()
        };
        assert!(
            unread_of(&short, None, at(0)).capped,
            "older messages remain unread"
        );
        assert!(!unread_of(&short, None, at(6)).capped);
    }
}
