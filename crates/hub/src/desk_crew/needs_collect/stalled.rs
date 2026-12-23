//! Sessions the person left with work waiting on them (DW-972 §5.9), found
//! from Desk's own state, no provider and no model: a session no boss
//! runs that waits on their answer, or holds a ticket in Doing while it
//! sits stopped, and that they haven't been in for [`STALLED_AFTER`].
//! Only the main boss's sessions: a group's own boss has its group's.
//! Going back to it settles its item; it carrying on, a boss taking it,
//! or it closing lets the item go.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;
use workforce_desk::board::TicketState;
use workforce_desk::crew::PartyKind;
use workforce_desk::model::SessionState;
use workforce_desk::needs_you::{Found, How, NeedsFrom, NeedsKind, Offer, Settled};
use workforce_desk::open_item::{OpenItem, LEFT_KEY};
use workforce_desk::Desk;

use super::{Collector, Looked, Looking, Seen};

/// How long a session waits on the person, unvisited, before it is theirs
/// to pick up.
const STALLED_AFTER: Duration = Duration::hours(3);

const OFFERS: &[Offer] = &[
    Offer {
        label: "Carry on with it",
        then: "Desk resumes the session where it stopped.",
    },
    Offer {
        label: "Hand it to Desk",
        then: "Desk runs the session for you from here.",
    },
    Offer {
        label: "Drop it",
        then: "Desk leaves the session as it is and stops asking.",
    },
];

/// A session as the source reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Session {
    id: Uuid,
    name: String,
    state: SessionState,
    /// A boss drives it now.
    boss_drives: bool,
    /// When the person was last in it, or it last changed.
    quiet_since: DateTime<Utc>,
    /// The tickets it holds in Doing, by key.
    doing: Vec<String>,
    /// Something of it is in the person's list already.
    asked: bool,
}

impl Session {
    fn waits_on_answer(&self) -> bool {
        matches!(self.state, SessionState::Asking | SessionState::Blocked)
    }

    /// Whether work of it waits on the person, however long.
    fn left(&self) -> bool {
        !self.boss_drives
            && (self.waits_on_answer()
                || (!self.state.busy()
                    && self.state != SessionState::Closed
                    && !self.doing.is_empty()))
    }

    fn stalled(&self, now: DateTime<Utc>) -> bool {
        self.left() && !self.asked && now - self.quiet_since >= STALLED_AFTER
    }
}

fn key_of(id: Uuid) -> String {
    format!("{LEFT_KEY}{id}")
}

fn hours(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    match (now - since).num_hours() {
        1 => "an hour".to_string(),
        h => format!("{h} hours"),
    }
}

fn found(s: &Session, now: DateTime<Utc>) -> Found {
    let quiet = hours(s.quiet_since, now);
    let what = match (s.waits_on_answer(), s.doing.as_slice()) {
        (true, _) => format!("{} has waited on your answer for {quiet}.", s.name),
        (false, [one]) => format!(
            "{} holds {one} in Doing and has sat stopped for {quiet}.",
            s.name
        ),
        (false, many) => format!(
            "{} holds {} in Doing and has sat stopped for {quiet}.",
            s.name,
            many.join(", ")
        ),
    };
    Found {
        key: key_of(s.id),
        kind: NeedsKind::Stalled,
        title: format!("{} waits on you", s.name),
        what,
        source: s.name.clone(),
        offers: OFFERS,
        session: Some(s.id),
    }
}

/// How the session of `item` moved on, if it did; `back` is when the
/// person last took part in it.
fn settled_of(
    item: &OpenItem,
    sessions: &[Session],
    back: impl Fn(Uuid) -> Option<DateTime<Utc>>,
) -> Option<How> {
    let id: Uuid = item.dedupe_key.strip_prefix(LEFT_KEY)?.parse().ok()?;
    match sessions.iter().find(|s| s.id == id) {
        None => Some(How::Gone(
            "the session closed, or a group's own boss has it now.".into(),
        )),
        Some(_) if back(id).is_some_and(|at| at > item.opened_at) => {
            Some(How::Outside("you went back to it.".into()))
        }
        Some(s) if s.boss_drives => Some(How::Gone("a boss runs it now.".into())),
        Some(s) if !s.left() => Some(How::Gone("it carried on.".into())),
        Some(_) => None,
    }
}

pub(super) struct Stalled<'a>(pub &'a Desk);

impl Stalled<'_> {
    async fn sessions(&self) -> Result<Vec<Session>, String> {
        let desk = self.0;
        let store = desk.store();
        let asked: Vec<Uuid> = store
            .items_not_closed(None)
            .await
            .map_err(|e| format!("the list couldn't be read: {e:#}"))?
            .into_iter()
            .filter(|i| i.needs.is_some() && !i.dedupe_key.starts_with(LEFT_KEY))
            .filter_map(|i| i.session)
            .collect();
        let doing: Vec<(String, String)> = super::tickets::boards(desk)
            .await?
            .iter()
            .flat_map(|(b, tickets)| tickets.iter().map(move |t| (b, t)))
            .filter(|(_, t)| t.state == TicketState::Doing)
            .filter_map(|(b, t)| {
                let holder = t
                    .assignee
                    .as_ref()
                    .filter(|a| a.kind == PartyKind::Session)?;
                Some((holder.id.clone(), t.key(b)?))
            })
            .collect();
        let seen = desk.seen_by(&workforce_desk::scope::Scope::Ungrouped);
        Ok(desk
            .list()
            .into_iter()
            .filter(|v| {
                seen.sees(
                    desk.group_of_member(&workforce_desk::session_item(v.id))
                        .as_deref(),
                )
            })
            .map(|v| Session {
                id: v.id,
                name: v.label().to_string(),
                state: v.state,
                boss_drives: desk.wheel_of(v.id).is_some_and(|w| !w.person()),
                quiet_since: desk
                    .person_input_at(v.id)
                    .map_or(v.updated_at, |at| at.max(v.updated_at)),
                doing: doing
                    .iter()
                    .filter(|(holder, _)| *holder == v.id.to_string())
                    .map(|(_, key)| key.clone())
                    .collect(),
                asked: asked.contains(&v.id),
            })
            .collect())
    }
}

#[async_trait]
impl Collector for Stalled<'_> {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Sessions
    }

    fn key(&self) -> &'static str {
        LEFT_KEY
    }

    fn every(&self) -> Duration {
        Duration::minutes(5)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        let sessions = self.sessions().await?;
        let settled = looking
            .open
            .iter()
            .filter_map(|i| {
                settled_of(i, &sessions, |id| self.0.person_input_at(id))
                    .map(|how| Settled { item: i.id, how })
            })
            .collect();
        let waiting = sessions
            .iter()
            .filter(|s| s.stalled(looking.now))
            .map(|s| found(s, looking.now))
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

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn session(state: SessionState, quiet_hours: i64) -> Session {
        Session {
            id: Uuid::new_v4(),
            name: "acme-web".into(),
            state,
            boss_drives: false,
            quiet_since: now() - Duration::hours(quiet_hours),
            doing: Vec::new(),
            asked: false,
        }
    }

    #[test]
    fn a_session_left_waiting_on_the_person_past_the_threshold_is_found() {
        let asking = session(SessionState::Asking, 4);
        assert!(asking.stalled(now()));
        let f = found(&asking, now());
        assert_eq!(f.key, format!("left:{}", asking.id));
        assert_eq!(
            (f.kind, f.title.as_str(), f.session),
            (NeedsKind::Stalled, "acme-web waits on you", Some(asking.id))
        );
        assert_eq!(f.what, "acme-web has waited on your answer for 4 hours.");

        let holding = Session {
            doing: vec!["WEB-3".into()],
            ..session(SessionState::Stopped, 3)
        };
        assert!(holding.stalled(now()));
        assert_eq!(
            found(&holding, now()).what,
            "acme-web holds WEB-3 in Doing and has sat stopped for 3 hours."
        );

        for not in [
            session(SessionState::Asking, 2),
            session(SessionState::Idle, 9),
            Session {
                doing: vec!["WEB-3".into()],
                ..session(SessionState::Working, 9)
            },
            Session {
                boss_drives: true,
                ..session(SessionState::Asking, 9)
            },
            Session {
                asked: true,
                ..session(SessionState::Asking, 9)
            },
        ] {
            assert!(!not.stalled(now()), "{not:?}");
        }
    }

    #[test]
    fn going_back_settles_it_and_moving_on_lets_it_go() {
        let left = session(SessionState::Asking, 4);
        let item_of = |s: &Session| {
            let mut i = crate::desk_crew::plan_limit::tests::ask("x", &[]);
            i.dedupe_key = key_of(s.id);
            i.opened_at = now() - Duration::hours(1);
            i
        };
        let none = |_| None;
        assert_eq!(
            settled_of(&item_of(&left), std::slice::from_ref(&left), none),
            None
        );
        assert_eq!(
            settled_of(
                &item_of(&left),
                std::slice::from_ref(&left),
                |_| Some(now())
            ),
            Some(How::Outside("you went back to it.".into()))
        );
        assert_eq!(
            settled_of(&item_of(&left), &[], none),
            Some(How::Gone(
                "the session closed, or a group's own boss has it now.".into()
            ))
        );
        let working = Session {
            state: SessionState::Working,
            ..left.clone()
        };
        assert_eq!(
            settled_of(&item_of(&left), &[working], none),
            Some(How::Gone("it carried on.".into()))
        );
        let taken = Session {
            boss_drives: true,
            ..left.clone()
        };
        assert_eq!(
            settled_of(&item_of(&left), &[taken], none),
            Some(How::Gone("a boss runs it now.".into()))
        );
    }
}
