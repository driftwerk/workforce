//! Many calendars as one: each read at once, a failing one said beside
//! the rest rather than failing them, an event the Mac also has shown once
//! from where it comes, and everything in time order.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::free::Slot;
use super::recur::Occurrence;
use super::sources::{self, Tools};
use super::when::Window;
use super::{Calendar, CalendarStore, Source};

/// What an event shown once says of its copy on the Mac.
pub const ALSO_ON_MAC: &str = "Also on this Mac";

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
    combined.occurrences = one_each(std::mem::take(&mut combined.occurrences), calendars);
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

/// `occurrences` with each a Mac calendar shares with one read directly
/// (the same iCalendar UID and start) shown once, from the direct one,
/// which says so.
fn one_each(occurrences: Vec<Occurrence>, calendars: &[Calendar]) -> Vec<Occurrence> {
    let mac: HashSet<Uuid> = calendars
        .iter()
        .filter(|c| matches!(c.source, Source::Mac { .. }))
        .map(|c| c.id)
        .collect();
    let named = |o: &Occurrence| o.uid.clone().map(|uid| (uid, o.when.key()));
    let (on_mac, direct): (Vec<Occurrence>, Vec<Occurrence>) = occurrences
        .into_iter()
        .partition(|o| mac.contains(&o.calendar));
    let direct_names: HashSet<(String, DateTime<Utc>)> = direct.iter().filter_map(named).collect();
    let doubled: HashSet<(String, DateTime<Utc>)> = on_mac
        .iter()
        .filter_map(named)
        .filter(|n| direct_names.contains(n))
        .collect();
    let shared = |o: &Occurrence| named(o).is_some_and(|n| doubled.contains(&n));
    direct
        .into_iter()
        .map(|o| match shared(&o) {
            true => Occurrence {
                also: Some(ALSO_ON_MAC.into()),
                ..o
            },
            false => o,
        })
        .chain(on_mac.into_iter().filter(|o| !shared(o)))
        .collect()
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
