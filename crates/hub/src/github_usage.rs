//! What this hub asked of GitHub, said in its log every [`EVERY`]: each
//! caller's requests (sent, answered unchanged, shared, held) and the
//! least left of each allowance, from the process's
//! [`Ledger`](workforce_skills::adapters::github::allowance::Ledger). Each
//! replica says its own.

use std::collections::BTreeMap;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use workforce_skills::adapters::github::allowance::{Count, Ledger};

/// How often the totals are said.
const EVERY: Duration = Duration::from_secs(15 * 60);

/// Says the totals every [`EVERY`] until `cancel`.
pub fn spawn(cancel: CancellationToken) {
    tokio::spawn(async move {
        let ledger = Ledger::shared();
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            if let Some((callers, left)) = said(&ledger.take_counts(), &ledger.lowest()) {
                tracing::info!(callers = %callers, left = %left, "GitHub requests by caller");
            }
        }
    });
}

/// The totals in words, none when nothing was asked: each caller's, and
/// what is left of each allowance.
fn said(
    counts: &BTreeMap<&'static str, Count>,
    lowest: &BTreeMap<&'static str, (u64, u64)>,
) -> Option<(String, String)> {
    if counts.is_empty() {
        return None;
    }
    let callers = counts
        .iter()
        .map(|(caller, c)| {
            format!(
                "{caller}: {} sent, {} unchanged, {} shared, {} held",
                c.sent, c.unchanged, c.shared, c.held
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let left = lowest
        .iter()
        .map(|(resource, (remaining, limit))| format!("{resource} {remaining}/{limit}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some((callers, left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_callers_requests_and_whats_left_are_said() {
        let counts = BTreeMap::from([
            (
                "watches",
                Count {
                    sent: 40,
                    unchanged: 200,
                    shared: 12,
                    held: 0,
                },
            ),
            (
                "agents",
                Count {
                    sent: 9,
                    ..Count::default()
                },
            ),
        ]);
        let lowest = BTreeMap::from([("core", (3_100, 5_000)), ("graphql", (4_900, 5_000))]);
        assert_eq!(
            said(&counts, &lowest),
            Some((
                "agents: 9 sent, 0 unchanged, 0 shared, 0 held; watches: 40 sent, 200 unchanged, 12 shared, 0 held".into(),
                "core 3100/5000, graphql 4900/5000".into()
            ))
        );
        assert_eq!(said(&BTreeMap::new(), &lowest), None, "nothing asked");
    }
}
