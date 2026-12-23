//! Many calendars as one: each read at once, a failing one said beside
//! the rest rather than failing them, and everything in time order.

use serde::Serialize;
use uuid::Uuid;

use super::recur::Occurrence;
use super::sources::{self, Tools};
use super::when::Window;
use super::{Calendar, CalendarStore};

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

/// The busy spans of `combined`: what free time keeps clear of.
pub fn busy(
    combined: &Combined,
    window: &Window,
) -> Vec<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    combined
        .occurrences
        .iter()
        .filter(|o| o.busy)
        .map(|o| o.when.span(window.zone))
        .collect()
}
