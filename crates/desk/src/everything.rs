//! How near a ticket or a session is to what is searched for, and the order
//! of what every place found: the rules of Desk's ⌘K
//! (`src/memory/everything.ts` in Desk), written once more here for the
//! overseer's search of the same places. A change to one is a change to
//! both; the tests hold the same examples. Pure.

use chrono::{DateTime, Utc};

use crate::memory::words::{has_words, names_all, words_of};

/// How near a row is to what was searched for, the nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Near {
    /// The ticket of that key, or the session of that name.
    Named,
    /// Every word is in its title or name.
    Title,
    /// Every word is in what it says.
    Text,
    /// Only near in meaning.
    Related,
}

impl Near {
    pub fn as_str(self) -> &'static str {
        match self {
            Near::Named => "exact",
            Near::Title => "in its title or name",
            Near::Text => "in its text",
            Near::Related => "related only",
        }
    }
}

/// What a row is, as the order needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub near: Near,
    pub ticket: bool,
    pub at: Option<DateTime<Utc>>,
}

/// Orders rows: the nearest first, a ticket before a session of its key,
/// then the newest; otherwise as they were.
pub fn in_order<T>(rows: &mut [T], place: impl Fn(&T) -> Place) {
    rows.sort_by_key(|r| {
        let p = place(r);
        (
            p.near,
            p.near == Near::Named && !p.ticket,
            std::cmp::Reverse(p.at),
        )
    });
}

/// Whether `q` is a ticket's key: `ACM-12`, or GitHub's `web#12`.
pub fn is_key(q: &str) -> bool {
    let q = q.trim();
    crate::board::parse_key(q).is_some()
        || crate::board_sync::parse_issue_key(q).is_some()
        || q.rsplit_once('#').is_some_and(|(repo, n)| {
            !repo.is_empty()
                && !repo.contains(char::is_whitespace)
                && n.parse::<u64>().is_ok_and(|n| n > 0)
        })
}

/// Whether `name` has the key `q` in it, whole: `ACM-8` isn't in `ACM-88`.
fn names_key(q: &str, name: &str) -> bool {
    let (q, name) = (words_of(q), words_of(name));
    !q.is_empty() && name.windows(q.len()).any(|w| w == q)
}

/// How near the ticket of `keys` (the one it shows, and its number on its
/// own board), `title` and `body` is to `q`; none when it is no answer.
pub fn ticket_near(q: &str, keys: &[&str], title: &str, body: &str) -> Option<Near> {
    let words = words_of(q);
    if words.is_empty() {
        return None;
    }
    if keys.iter().any(|k| words_of(k) == words) {
        return Some(Near::Named);
    }
    if is_key(q) {
        return match (names_key(q, title), names_key(q, body)) {
            (true, _) => Some(Near::Title),
            (_, true) => Some(Near::Text),
            _ => None,
        };
    }
    // The key's own words count beside the title's, whole, where the title
    // has one too: a board's letters alone are every ticket of it.
    let of_key: Vec<String> = keys.iter().flat_map(|k| words_of(k)).collect();
    let in_title = |w: &String| has_words(w, title);
    if words.iter().any(in_title) && words.iter().all(|w| in_title(w) || of_key.contains(w)) {
        return Some(Near::Title);
    }
    has_words(q, &format!("{title}\n{body}")).then_some(Near::Text)
}

/// How near the session called `name`, and `before` that was given it, is
/// to `q`; none when it is no answer.
pub fn session_near(q: &str, name: &str, before: &str) -> Option<Near> {
    let key = is_key(q);
    let matches = |n: &str| match key {
        true => names_key(q, n),
        false => has_words(q, n),
    };
    if matches(name) {
        return Some(match key || names_all(q, name) {
            true => Near::Named,
            false => Near::Title,
        });
    }
    matches(before).then_some(Near::Title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_is_as_near_as_desks_search_box_says() {
        let near =
            |q: &str, key: &str, title: &str, body: &str| ticket_near(q, &[key], title, body);
        let list = ("ACM-31", "[Northwind] Go-live checklist", "What is left.");
        for q in [
            "Northwind Checklist",
            "northwind",
            "checklist",
            "check north",
        ] {
            assert_eq!(near(q, list.0, list.1, list.2), Some(Near::Title), "{q}");
        }
        assert_eq!(near("acm-31", list.0, list.1, list.2), Some(Near::Named));
        assert_eq!(near("acm 31", list.0, list.1, list.2), Some(Near::Named));
        assert_eq!(
            near("left northwind", list.0, list.1, list.2),
            Some(Near::Text)
        );
        assert_eq!(near("zeppelin", list.0, list.1, list.2), None);
        // As `everything.test.tsx` has them.
        let redo = |q: &str, body: &str| near(q, "ACM-23", "Redo page", body);
        assert_eq!(redo("acm redo", ""), Some(Near::Title));
        assert_eq!(redo("redo 23", ""), Some(Near::Title));
        assert_eq!(redo("redo 2", ""), None);
        assert_eq!(redo("acm", ""), None);
        assert_eq!(redo("acm-8", "After ACM-88."), None);
        assert_eq!(redo("acm-88", "After ACM-88."), Some(Near::Text));
        assert_eq!(
            near("platform-12", "PLATFORM-12", "Redo", ""),
            Some(Near::Named)
        );
        assert_eq!(
            ticket_near("acm-12", &["ACME-482", "ACM-12"], "Redo", ""),
            Some(Near::Named),
            "its number on its own board"
        );
        assert_eq!(redo("", ""), None);
        assert_eq!(redo("--", ""), None);
    }

    #[test]
    fn a_session_is_found_by_its_name_or_the_one_before() {
        assert_eq!(
            session_near("acme web", "acme-web", "acme-web"),
            Some(Near::Named)
        );
        assert_eq!(
            session_near("acme", "acme-web", "acme-web"),
            Some(Near::Title)
        );
        assert_eq!(
            session_near("acm-88", "ACM-88 filter", "x"),
            Some(Near::Named)
        );
        assert_eq!(session_near("acm-8", "ACM-88 filter", "x"), None);
        assert_eq!(
            session_near("billing import", "Invoice import", "billing-import"),
            Some(Near::Title)
        );
        assert_eq!(session_near("zeppelin", "acme-web", "acme-web"), None);
    }

    #[test]
    fn the_nearest_is_first_then_the_newest() {
        let at = |h: i64| Some(Utc::now() - chrono::Duration::hours(h));
        let place = |near, ticket, at| Place { near, ticket, at };
        let newest = at(0);
        let mut rows = vec![
            ("related", place(Near::Related, false, newest)),
            ("said long ago", place(Near::Text, false, at(90))),
            ("said", place(Near::Text, false, at(1))),
            ("session", place(Near::Named, false, newest)),
            ("ticket", place(Near::Named, true, at(900))),
            ("titled", place(Near::Title, true, at(500))),
        ];
        in_order(&mut rows, |r| r.1);
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            [
                "ticket",
                "session",
                "titled",
                "said",
                "said long ago",
                "related"
            ]
        );
    }
}
