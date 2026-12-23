//! Tickets that wait on the person (DW-972 §5.10), read from Desk's own
//! boards, so no provider is called: a board synced with Linear or Jira
//! already carries each issue's assignee, state and due date. A ticket
//! assigned to them on a board in scope waits when it is blocked on them
//! (its state there says so, or open tickets need it) or due by tomorrow.
//! Done settles its item; reassigned, off the boards in scope or waiting
//! no more lets it go.

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{Duration, NaiveDate};
use workforce_desk::board::{Board, Ticket, TicketState};
use workforce_desk::crew::PartyKind;
use workforce_desk::needs_you::{Found, How, NeedsFrom, NeedsKind, Offer, Scope, Settled};
use workforce_desk::open_item::OpenItem;
use workforce_desk::Desk;

use super::{Collector, Looked, Looking, Seen};

/// What a ticket item's key starts with: `ticket:ACM-12`.
pub(super) const KEY: &str = "ticket:";
/// What an issue's state there says when it waits on someone.
const BLOCKED_WORDS: [&str; 3] = ["block", "waiting", "on hold"];

const OFFERS: &[Offer] = &[
    Offer {
        label: "Start it",
        then: "Desk moves it to Doing for you to work on.",
    },
    Offer {
        label: "Hand it to Desk",
        then: "Desk hands it to a session to do.",
    },
    Offer {
        label: "Not now",
        then: "Desk leaves it until it next waits on you.",
    },
];

/// A ticket as the source reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    key: String,
    title: String,
    board: String,
    in_scope: bool,
    mine: bool,
    state: TicketState,
    due: Option<NaiveDate>,
    /// Its issue's state there.
    remote: Option<String>,
    /// How many open tickets need it.
    needed_by: usize,
}

fn open(state: TicketState) -> bool {
    !matches!(state, TicketState::Done | TicketState::Dropped)
}

fn in_scope(board: &Board, scope: &Scope) -> bool {
    scope.boards.is_empty()
        || scope.boards.iter().map(|s| s.trim()).any(|s| {
            s.eq_ignore_ascii_case(&board.name)
                || board
                    .prefix
                    .as_deref()
                    .is_some_and(|p| s.eq_ignore_ascii_case(p))
        })
}

fn cards(boards: &[(Board, Vec<Ticket>)], scope: &Scope) -> Vec<Card> {
    let needs: Vec<uuid::Uuid> = boards
        .iter()
        .flat_map(|(_, tickets)| tickets)
        .filter(|t| open(t.state))
        .flat_map(|t| t.needs.iter().copied())
        .collect();
    boards
        .iter()
        .flat_map(|(b, tickets)| tickets.iter().map(move |t| (b, t)))
        .filter_map(|(b, t)| {
            let details = t.external.as_ref().map(|e| &e.details);
            Some(Card {
                key: t.key(b)?.to_ascii_uppercase(),
                title: t.title.clone(),
                board: b.name.clone(),
                in_scope: in_scope(b, scope),
                mine: t
                    .assignee
                    .as_ref()
                    .is_some_and(|a| a.kind == PartyKind::You),
                state: t.state,
                due: details.and_then(|d| d.due),
                remote: details.and_then(|d| d.facts.remote_state.clone()),
                needed_by: needs.iter().filter(|n| **n == t.id).count(),
            })
        })
        .collect()
}

/// Why `card` waits on the person, in words: none when it doesn't.
fn why(card: &Card, today: NaiveDate) -> Vec<String> {
    let remote = card.remote.as_deref().filter(|r| {
        let r = r.to_lowercase();
        BLOCKED_WORDS.iter().any(|w| r.contains(w))
    });
    let due = card.due.and_then(|due| match due {
        d if d < today => Some(format!("Overdue since {}", d.format("%a %-d %b"))),
        d if d == today => Some("Due today".into()),
        d if d == today + Duration::days(1) => Some("Due tomorrow".into()),
        _ => None,
    });
    let needed = match card.needed_by {
        0 => None,
        1 => Some("A ticket waits on it".to_string()),
        n => Some(format!("{n} tickets wait on it")),
    };
    [remote.map(|r| format!("Marked “{r}” there")), needed, due]
        .into_iter()
        .flatten()
        .collect()
}

fn waits(card: &Card, today: NaiveDate) -> bool {
    card.in_scope && card.mine && open(card.state) && !why(card, today).is_empty()
}

fn found(card: &Card, today: NaiveDate) -> Found {
    Found {
        key: format!("{KEY}{}", card.key),
        kind: NeedsKind::Ticket,
        title: format!("{} {}", card.key, card.title),
        what: format!("{}.", why(card, today).join("; ")),
        source: card.board.clone(),
        offers: OFFERS,
        session: None,
    }
}

/// How the ticket of `item` ended, if it did. One a mail or message was
/// about only ends with its ticket: its own source found it.
fn settled_of(item: &OpenItem, cards: &[Card], today: NaiveDate) -> Option<How> {
    let key = item.dedupe_key.strip_prefix(KEY)?;
    let own = item.needs == Some(NeedsKind::Ticket);
    match cards.iter().find(|c| c.key == key) {
        Some(c) if !open(c.state) => Some(How::Outside("it's done.".into())),
        Some(c) if own && !waits(c, today) => Some(How::Gone("it no longer waits on you.".into())),
        Some(_) => None,
        None => Some(How::Gone("it's no longer on your boards.".into())),
    }
}

/// Every board the main boss sees, with its tickets: a group's own boss
/// has its group's.
pub(super) async fn boards(desk: &Desk) -> Result<Vec<(Board, Vec<Ticket>)>, String> {
    let store = desk.store();
    let seen = desk.seen_by(&workforce_desk::scope::Scope::Ungrouped);
    let mut out = Vec::new();
    for b in store
        .boards()
        .await
        .map_err(|e| format!("the boards couldn't be read: {e:#}"))?
        .into_iter()
        .filter(|b| seen.sees(b.group.as_deref()))
    {
        let tickets = store
            .board_tickets(b.id)
            .await
            .map_err(|e| format!("the board {} couldn't be read: {e:#}", b.name))?;
        out.push((b, tickets));
    }
    Ok(out)
}

/// The keys of the open tickets on the boards in `scope`: what a mail or
/// a message may be about.
pub(super) async fn keys_in_scope(desk: &Desk, scope: &Scope) -> BTreeSet<String> {
    match boards(desk).await {
        Ok(boards) => cards(&boards, scope)
            .into_iter()
            .filter(|c| c.in_scope && open(c.state))
            .map(|c| c.key)
            .collect(),
        Err(why) => {
            tracing::info!(why, "the tickets a found thing may be about weren't read");
            BTreeSet::new()
        }
    }
}

pub(super) struct Tickets<'a>(pub &'a Desk);

#[async_trait]
impl Collector for Tickets<'_> {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Tickets
    }

    fn key(&self) -> &'static str {
        KEY
    }

    fn every(&self) -> chrono::Duration {
        chrono::Duration::minutes(5)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        let today = looking.now.with_timezone(&self.0.timezone()).date_naive();
        let cards = cards(&boards(self.0).await?, &looking.setting.scope);
        let settled = looking
            .open
            .iter()
            .filter_map(|i| settled_of(i, &cards, today).map(|how| Settled { item: i.id, how }))
            .collect();
        let waiting = cards
            .iter()
            .filter(|c| waits(c, today))
            .map(|c| found(c, today))
            .collect();
        let (found, cursor) = Seen::of(looking.cursor).fresh(waiting, |_| false);
        Ok(Looked {
            found,
            settled,
            cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 23).unwrap()
    }

    fn card(key: &str) -> Card {
        Card {
            key: key.into(),
            title: "Fix the login".into(),
            board: "Web".into(),
            in_scope: true,
            mine: true,
            state: TicketState::Todo,
            due: None,
            remote: None,
            needed_by: 0,
        }
    }

    fn item(key: &str, needs: NeedsKind) -> OpenItem {
        let mut i = crate::desk_crew::plan_limit::tests::ask("x", &[]);
        i.dedupe_key = key.into();
        i.needs = Some(needs);
        i
    }

    #[test]
    fn a_ticket_of_the_person_s_waits_when_blocked_on_them_or_due() {
        let plain = card("WEB-1");
        assert!(!waits(&plain, today()), "assigned alone isn't waiting");
        let due = Card {
            due: Some(today() + Duration::days(1)),
            ..card("WEB-2")
        };
        let blocked = Card {
            remote: Some("Waiting for input".into()),
            needed_by: 3,
            ..card("WEB-3")
        };
        assert_eq!(found(&due, today()).what, "Due tomorrow.");
        assert_eq!(
            found(&blocked, today()).what,
            "Marked “Waiting for input” there; 3 tickets wait on it."
        );
        let f = found(&due, today());
        assert_eq!(
            (f.key.as_str(), f.title.as_str(), f.source.as_str(), f.kind),
            (
                "ticket:WEB-2",
                "WEB-2 Fix the login",
                "Web",
                NeedsKind::Ticket
            )
        );
        for not in [
            Card {
                mine: false,
                ..due.clone()
            },
            Card {
                in_scope: false,
                ..due.clone()
            },
            Card {
                state: TicketState::Done,
                ..due.clone()
            },
            Card {
                due: Some(today() + Duration::days(2)),
                ..card("WEB-4")
            },
        ] {
            assert!(!waits(&not, today()), "{not:?}");
        }
        let overdue = Card {
            due: Some(today() - Duration::days(2)),
            ..card("WEB-5")
        };
        assert_eq!(found(&overdue, today()).what, "Overdue since Mon 21 Dec.");
    }

    #[test]
    fn done_settles_it_and_a_ticket_that_waits_no_more_lets_its_own_item_go() {
        let cards = [
            Card {
                state: TicketState::Done,
                ..card("WEB-1")
            },
            card("WEB-2"),
            Card {
                due: Some(today()),
                ..card("WEB-3")
            },
        ];
        let settled = |key: &str, needs| settled_of(&item(key, needs), &cards, today());
        assert_eq!(
            settled("ticket:WEB-1", NeedsKind::Email),
            Some(How::Outside("it's done.".into()))
        );
        assert_eq!(
            settled("ticket:WEB-2", NeedsKind::Ticket),
            Some(How::Gone("it no longer waits on you.".into()))
        );
        assert_eq!(
            settled("ticket:WEB-2", NeedsKind::Email),
            None,
            "a mail about it waits until it is done"
        );
        assert_eq!(settled("ticket:WEB-3", NeedsKind::Ticket), None);
        assert_eq!(
            settled("ticket:WEB-9", NeedsKind::Ticket),
            Some(How::Gone("it's no longer on your boards.".into()))
        );
    }

    #[test]
    fn a_board_is_in_scope_by_its_name_or_prefix() {
        let board = Board {
            id: uuid::Uuid::nil(),
            name: "Web".into(),
            group: None,
            prefix: Some("WEB".into()),
            sync: None,
            next_number: 1,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let scope = |boards: &[&str]| Scope {
            boards: boards.iter().map(|b| b.to_string()).collect(),
            ..Scope::default()
        };
        assert!(in_scope(&board, &scope(&[])));
        assert!(in_scope(&board, &scope(&["web"])));
        assert!(in_scope(&board, &scope(&[" WEB "])));
        assert!(!in_scope(&board, &scope(&["Ops"])));
    }
}
