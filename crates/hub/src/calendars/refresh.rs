//! Fetching calendar links on every replica: each pass takes the links
//! that are due, one taker per link, reads them, keeps what they gave, and
//! tells their owners when that changed. Each hour it also tidies the
//! changes made on the screen.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::ics::{self, Fetch, Fetched};
use super::{changed, CalendarStore, Due, Settled, Source};
use crate::agent_registry::AgentRegistry;

pub const DEFAULT_EVERY_SECS: i32 = 3600;
/// How often a link may be checked: every 15 minutes, hour or day.
pub const EVERY: [i32; 3] = [900, 3600, 86_400];
const MAX_BACKOFF: TimeDelta = TimeDelta::days(1);
const PASS: Duration = Duration::from_secs(30);
const TIDY_EVERY: Duration = Duration::from_secs(3600);
const LEASE: TimeDelta = TimeDelta::minutes(2);
const BATCH: usize = 8;

/// When a link that failed `failures` times before this one is tried again.
pub fn retry_at(every_secs: i32, failures: i32, at: DateTime<Utc>) -> DateTime<Utc> {
    let wait = TimeDelta::seconds(i64::from(every_secs))
        .checked_mul(1_i32 << failures.clamp(0, 20))
        .unwrap_or(MAX_BACKOFF);
    at + wait.min(MAX_BACKOFF)
}

/// Starts fetching this hub's calendar links until `cancel`, and readies
/// the agents' tools calendars read with.
pub fn start(store: Arc<dyn CalendarStore>, agents: Arc<AgentRegistry>, cancel: CancellationToken) {
    super::sources::keep_tools(agents);
    let fetch: Arc<dyn Fetch> = Arc::new(ics::Internet::default());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(PASS);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut tidied: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            if let Err(e) = pass(store.as_ref(), fetch.as_ref()).await {
                tracing::warn!(target: "calendars", error = %format!("{e:#}"), "calendar links couldn't be fetched");
            }
            if tidied.is_none_or(|at| at.elapsed() >= TIDY_EVERY) {
                super::acts::tidy(store.as_ref(), Utc::now()).await;
                tidied = Some(std::time::Instant::now());
            }
        }
    });
}

/// Fetches every link due now, a batch at a time; how many.
pub async fn pass(store: &dyn CalendarStore, fetch: &dyn Fetch) -> Result<usize> {
    let mut fetched = 0;
    loop {
        let taken = store.take_due(Utc::now(), LEASE, BATCH).await?;
        let n = taken.len();
        futures::stream::iter(taken)
            .for_each_concurrent(BATCH, |due| async move {
                let (id, owner) = (due.calendar.id, due.calendar.owner.clone());
                match refresh(store, fetch, due).await {
                    Ok(true) => changed(&owner).await,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(target: "calendars", error = %format!("{e:#}"), calendar = %id, "a calendar link couldn't be fetched");
                    }
                }
            })
            .await;
        fetched += n;
        if n < BATCH {
            return Ok(fetched);
        }
    }
}

/// Fetches `due` and keeps how it ended; whether what it shows changed.
pub async fn refresh(store: &dyn CalendarStore, fetch: &dyn Fetch, due: Due) -> Result<bool> {
    let at = Utc::now();
    let Source::Ics { url, every_secs } = &due.calendar.source else {
        return Ok(false);
    };
    let read = async {
        let link = ics::link(url)?;
        match fetch
            .fetch(&link, due.etag.as_deref(), due.modified.as_deref())
            .await?
        {
            Fetched::Unchanged => Ok(None),
            Fetched::Body {
                text,
                etag,
                modified,
            } => {
                let (events, unknown) = ics::parse(&text)?;
                let note = (!unknown.is_empty()).then(|| {
                    format!(
                        "It names time zones Desk doesn't know ({}), so their times are read as \
                         UTC.",
                        unknown.join(", ")
                    )
                });
                Ok(Some((events, note, etag, modified)))
            }
        }
    };
    let settled = match read.await {
        Ok(Some((events, note, etag, modified))) => Settled::Fetched {
            events,
            note,
            etag,
            modified,
            at,
            next_at: at + TimeDelta::seconds(i64::from(*every_secs)),
        },
        Ok(None) => Settled::Unchanged {
            at,
            next_at: at + TimeDelta::seconds(i64::from(*every_secs)),
        },
        Err(error) => Settled::Failed {
            error,
            next_at: retry_at(*every_secs, due.failures, at),
        },
    };
    store.settle(due.calendar.id, &settled).await
}
