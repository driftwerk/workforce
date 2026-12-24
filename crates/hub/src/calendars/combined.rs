//! Many calendars as one: each read at once, a failing one said beside
//! the rest rather than failing them, an event several calendars have
//! shown once, and everything in time order.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::free::Slot;
use super::recur::Occurrence;
use super::sources::{self, Tools};
use super::when::{When, Window, Zone};
use super::{Calendar, CalendarStore, Source};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub calendar: Uuid,
    pub said: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Combined {
    pub occurrences: Vec<Occurrence>,
    pub problems: Vec<Problem>,
    pub cut: bool,
}

/// What `calendars` show in `window`, together.
pub async fn read(
    store: &dyn CalendarStore,
    tools: &dyn Tools,
    calendars: &[Calendar],
    window: &Window,
) -> Combined {
    let reads = futures::future::join_all(calendars.iter().map(|calendar| async move {
        let read = tokio::time::timeout(
            sources::READ_FOR,
            sources::read(store, tools, calendar, window),
        )
        .await
        .unwrap_or_else(|_| Err(format!("{} didn't answer in time.", calendar.name)));
        (calendar.id, read)
    }))
    .await;
    let mut combined = reads
        .into_iter()
        .fold(Combined::default(), |mut all, (calendar, read)| {
            match read {
                Ok(read) => {
                    all.cut |= read.cut;
                    all.occurrences.extend(read.occurrences);
                    all.problems.extend(
                        read.problems
                            .into_iter()
                            .map(|said| Problem { calendar, said }),
                    );
                }
                Err(said) => all.problems.push(Problem { calendar, said }),
            }
            all
        });
    combined.occurrences = one_each(
        std::mem::take(&mut combined.occurrences),
        calendars,
        window.zone,
    );
    combined.occurrences.sort_by(|a, b| {
        let (sa, ea) = a.when.span(window.zone);
        let (sb, eb) = b.when.span(window.zone);
        sa.cmp(&sb)
            .then(b.when.all_day().cmp(&a.when.all_day()))
            .then(ea.cmp(&eb))
            .then(a.title.cmp(&b.title))
            .then(a.key.cmp(&b.key))
    });
    combined
}

/// What names an occurrence as the same event in another calendar: its
/// iCalendar UID and start, or its title, time and guests (where it is
/// organised alike).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Name {
    Uid(String, DateTime<Utc>),
    Seen(String, DateTime<Utc>, DateTime<Utc>, BTreeSet<String>),
}

fn names(o: &Occurrence, zone: Zone) -> Vec<Name> {
    let (start, end) = o.when.span(zone);
    let guests = o
        .attendees
        .iter()
        .map(|a| a.email.trim().to_lowercase())
        .collect();
    o.uid
        .iter()
        .map(|uid| Name::Uid(uid.clone(), start))
        .chain([Name::Seen(
            o.title.trim().to_lowercase(),
            start,
            end,
            guests,
        )])
        .collect()
}

/// Whether two look-alikes are organised alike: by the same person, or
/// with one organiser unknown where guests or a whole day (a holiday, a
/// meeting) tell the event from someone's own block of time.
fn organised_alike(a: &Occurrence, b: &Occurrence) -> bool {
    match (a.organizer.as_deref(), b.organizer.as_deref()) {
        (Some(x), Some(y)) => x == y,
        _ => !a.attendees.is_empty() || matches!(a.when, When::AllDay { .. }),
    }
}

/// `occurrences` with an event several calendars have (the same UID and
/// start, or the same title, time and guests, organised alike) shown
/// once: from a calendar you can write to before one you can't, then one
/// read directly before the Mac's, then in the calendars' order; it names
/// the others.
fn one_each(occurrences: Vec<Occurrence>, calendars: &[Calendar], zone: Zone) -> Vec<Occurrence> {
    let by_id: HashMap<Uuid, &Calendar> = calendars.iter().map(|c| (c.id, c)).collect();
    let rank = |o: &Occurrence| {
        by_id.get(&o.calendar).map_or((true, true, i32::MAX), |c| {
            (
                !c.writable,
                matches!(c.source, Source::Mac { .. }),
                c.position,
            )
        })
    };
    let mut ordered = occurrences;
    ordered.sort_by_key(rank);
    let (kept, _) = ordered.into_iter().fold(
        (Vec::<Occurrence>::new(), HashMap::<Name, Vec<usize>>::new()),
        |(mut kept, mut seen), o| {
            let named = names(&o, zone);
            let same = named.iter().find_map(|n| {
                seen.get(n)?.iter().copied().find(|&i| {
                    let k = &kept[i];
                    k.calendar != o.calendar
                        && !k.elsewhere.contains(&o.calendar)
                        && (matches!(n, Name::Uid(..)) || organised_alike(k, &o))
                })
            });
            let at = same.unwrap_or(kept.len());
            named.into_iter().for_each(|n| {
                let at_name = seen.entry(n).or_default();
                if !at_name.contains(&at) {
                    at_name.push(at);
                }
            });
            match same {
                Some(i) => kept[i].elsewhere.push(o.calendar),
                None => kept.push(o),
            }
            (kept, seen)
        },
    );
    kept.into_iter()
        .map(|o| match o.elsewhere.is_empty() {
            true => o,
            false => Occurrence {
                also: Some(also_on(&o.elsewhere, &by_id)),
                ..o
            },
        })
        .collect()
}

/// "Also on Home, Work": the other calendars an event shows once for.
fn also_on(elsewhere: &[Uuid], by_id: &HashMap<Uuid, &Calendar>) -> String {
    let names: Vec<&str> = elsewhere
        .iter()
        .filter_map(|id| by_id.get(id).map(|c| c.name.as_str()))
        .collect();
    format!("Also on {}", names.join(", "))
}

/// The busy occurrences of `combined`, each with the span it keeps busy in
/// `window`'s zone: what free time keeps clear of.
pub fn busy_occurrences<'a>(
    combined: &'a Combined,
    window: &'a Window,
) -> impl Iterator<Item = (&'a Occurrence, Slot)> + 'a {
    combined.occurrences.iter().filter(|o| o.busy).map(|o| {
        let (start, end) = o.when.span(window.zone);
        (o, Slot { start, end })
    })
}

/// The busy spans of `combined`.
pub fn busy(combined: &Combined, window: &Window) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    busy_occurrences(combined, window)
        .map(|(_, s)| (s.start, s.end))
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDate, TimeZone};

    use super::super::recur::{Attendee, Event};
    use super::*;

    fn calendar(name: &str, source: Source, writable: bool, position: i32) -> Calendar {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        Calendar {
            id: Uuid::new_v4(),
            owner: "owner".into(),
            source,
            name: name.into(),
            colour: 1,
            shown: true,
            writable,
            agent: String::new(),
            position,
            created_at: now,
            updated_at: now,
        }
    }

    fn mac(name: &str, position: i32) -> Calendar {
        calendar(
            name,
            Source::Mac {
                source: "iCloud".into(),
                calendar: name.into(),
            },
            true,
            position,
        )
    }

    fn google(name: &str, writable: bool, position: i32) -> Calendar {
        calendar(
            name,
            Source::Google {
                account: "work".into(),
                calendar: name.into(),
            },
            writable,
            position,
        )
    }

    fn at(hour: u32) -> When {
        let start = Utc.with_ymd_and_hms(2026, 12, 22, hour, 0, 0).unwrap();
        When::Timed {
            start,
            end: start + Duration::minutes(30),
            zone: None,
        }
    }

    fn on(calendar: &Calendar, title: &str, when: When, uid: Option<&str>) -> Occurrence {
        let event = Event {
            id: format!("{}-{title}", calendar.name),
            title: title.into(),
            notes: String::new(),
            location: String::new(),
            link: None,
            when,
            busy: true,
            rule: None,
            changed: Vec::new(),
            attendees: Vec::new(),
            revision: None,
        };
        Occurrence::of(calendar.id, &event, None, None, calendar.writable)
            .with_uid(uid.map(str::to_string))
    }

    fn guests(o: Occurrence, emails: &[&str]) -> Occurrence {
        Occurrence {
            attendees: emails
                .iter()
                .map(|e| Attendee {
                    email: (*e).into(),
                    name: None,
                    response: None,
                })
                .collect(),
            ..o
        }
    }

    fn shown(occurrences: &[Occurrence]) -> Vec<(&str, Uuid, Vec<Uuid>, Option<&str>)> {
        let mut all: Vec<_> = occurrences
            .iter()
            .map(|o| {
                (
                    o.title.as_str(),
                    o.calendar,
                    o.elsewhere.clone(),
                    o.also.as_deref(),
                )
            })
            .collect();
        all.sort_by_key(|(title, ..)| *title);
        all
    }

    #[test]
    fn an_event_two_calendars_share_by_uid_shows_once_from_the_direct_one() {
        let home = mac("Home", 0);
        let work = google("Work", true, 1);
        let read = one_each(
            vec![
                on(&home, "Review", at(9), Some("u1")),
                on(&work, "Review (copy)", at(9), Some("u1")),
            ],
            &[home.clone(), work.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [(
                "Review (copy)",
                work.id,
                vec![home.id],
                Some("Also on Home")
            )]
        );
    }

    #[test]
    fn two_mac_calendars_with_the_same_event_show_it_once_from_the_first() {
        let personal = mac("Personal", 0);
        let team = mac("Team", 1);
        let read = one_each(
            vec![
                on(&team, "Planning", at(10), Some("u2")),
                on(&personal, "Planning", at(10), Some("u2")),
            ],
            &[personal.clone(), team.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [("Planning", personal.id, vec![team.id], Some("Also on Team"))]
        );
    }

    #[test]
    fn the_same_title_time_and_guests_without_a_shared_uid_show_once() {
        let holidays = google("Holidays", false, 0);
        let more = google("More holidays", false, 1);
        let day = When::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            until: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
        };
        let read = one_each(
            vec![
                on(&more, "Winter Holiday ", day, Some("h2")),
                on(&holidays, "winter holiday", day, Some("h1")),
            ],
            &[holidays.clone(), more.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [(
                "winter holiday",
                holidays.id,
                vec![more.id],
                Some("Also on More holidays")
            )]
        );
    }

    #[test]
    fn a_calendar_you_can_write_to_is_kept_before_one_you_cannot() {
        let shared = google("Shared", false, 0);
        let mine = google("Mine", true, 1);
        let read = one_each(
            vec![
                guests(on(&shared, "Sync", at(11), None), &["ann@example.com"]),
                guests(on(&mine, "Sync", at(11), None), &["ann@example.com"]),
            ],
            &[shared.clone(), mine.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [("Sync", mine.id, vec![shared.id], Some("Also on Shared"))]
        );
    }

    #[test]
    fn events_that_differ_in_time_guests_or_calendar_stay_apart() {
        let work = google("Work", true, 0);
        let team = google("Team", true, 1);
        let read = one_each(
            vec![
                on(&work, "Standup", at(9), None),
                on(&team, "Standup", at(10), None),
                guests(on(&work, "Lunch", at(12), None), &["ann@example.com"]),
                guests(on(&team, "Lunch", at(12), None), &["bob@example.com"]),
                on(&work, "Focus", at(14), None),
                on(&work, "Focus", at(14), None),
            ],
            &[work.clone(), team.clone()],
            Zone::UTC,
        );
        assert_eq!(read.len(), 6);
        assert!(read
            .iter()
            .all(|o| o.elsewhere.is_empty() && o.also.is_none()));
    }

    #[test]
    fn events_alike_but_organised_by_different_people_stay_apart() {
        let mine = google("Mine", true, 0);
        let theirs = google("Theirs", false, 1);
        let home = mac("Home", 2);
        let away = |c: &Calendar, by: Option<&str>| {
            on(c, "Out of office", at(13), None).with_organizer(by.map(str::to_string))
        };
        let read = one_each(
            vec![
                away(&mine, Some("me@example.com")),
                away(&theirs, Some("Them@example.com")),
                away(&home, None),
            ],
            &[mine.clone(), theirs.clone(), home.clone()],
            Zone::UTC,
        );
        assert_eq!(
            read.len(),
            3,
            "an unknown organiser and no guests stay apart"
        );
        let read = one_each(
            vec![
                away(&mine, Some("me@example.com")),
                away(&theirs, Some("ME@example.com ")),
            ],
            &[mine.clone(), theirs.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [(
                "Out of office",
                mine.id,
                vec![theirs.id],
                Some("Also on Theirs")
            )]
        );
    }

    #[test]
    fn an_unknown_organiser_merges_where_guests_tell_the_event_apart() {
        let mine = google("Mine", true, 0);
        let home = mac("Home", 1);
        let review = |c: &Calendar, by: Option<&str>| {
            guests(on(c, "Review", at(15), None), &["ann@example.com"])
                .with_organizer(by.map(str::to_string))
        };
        let read = one_each(
            vec![review(&home, None), review(&mine, Some("me@example.com"))],
            &[mine.clone(), home.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [("Review", mine.id, vec![home.id], Some("Also on Home"))]
        );
    }

    #[test]
    fn copies_of_an_event_another_organiser_made_still_find_each_other() {
        let mine = google("Mine", true, 0);
        let theirs = google("Theirs", true, 1);
        let shared = google("Shared", true, 2);
        let away = |c: &Calendar, by: &str| {
            on(c, "Out of office", at(13), None).with_organizer(Some(by.into()))
        };
        let read = one_each(
            vec![
                away(&mine, "me@example.com"),
                away(&theirs, "them@example.com"),
                away(&shared, "them@example.com"),
            ],
            &[mine.clone(), theirs.clone(), shared.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [
                ("Out of office", mine.id, Vec::new(), None),
                (
                    "Out of office",
                    theirs.id,
                    vec![shared.id],
                    Some("Also on Shared")
                )
            ]
        );
    }

    #[test]
    fn a_copy_you_can_change_on_the_mac_is_kept_before_a_read_only_direct_one() {
        let home = mac("Home", 0);
        let shared = google("Shared", false, 1);
        let read = one_each(
            vec![
                on(&shared, "Board", at(16), Some("u4")),
                on(&home, "Board", at(16), Some("u4")),
            ],
            &[home.clone(), shared.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [("Board", home.id, vec![shared.id], Some("Also on Shared"))]
        );
    }

    #[test]
    fn each_occurrence_of_a_repeating_event_shows_once() {
        let home = mac("Home", 0);
        let work = google("Work", true, 1);
        let next_day = |hour| {
            let When::Timed { start, end, zone } = at(hour) else {
                unreachable!()
            };
            When::Timed {
                start: start + Duration::days(1),
                end: end + Duration::days(1),
                zone,
            }
        };
        let read = one_each(
            vec![
                on(&home, "Standup", at(9), Some("u5")),
                on(&home, "Standup", next_day(9), Some("u5")),
                on(&work, "Standup", at(9), Some("u5")),
                on(&work, "Standup", next_day(9), Some("u5")),
            ],
            &[home.clone(), work.clone()],
            Zone::UTC,
        );
        assert_eq!(read.len(), 2);
        assert!(read
            .iter()
            .all(|o| o.calendar == work.id && o.elsewhere == [home.id]));
    }

    #[test]
    fn an_event_three_calendars_share_names_both_others() {
        let a = google("A", true, 0);
        let b = mac("B", 1);
        let c = mac("C", 2);
        let read = one_each(
            vec![
                on(&c, "Offsite", at(8), Some("u3")),
                on(&b, "Offsite", at(8), Some("u3")),
                on(&a, "Offsite", at(8), Some("u3")),
            ],
            &[a.clone(), b.clone(), c.clone()],
            Zone::UTC,
        );
        assert_eq!(
            shown(&read),
            [("Offsite", a.id, vec![b.id, c.id], Some("Also on B, C"))]
        );
    }
}
