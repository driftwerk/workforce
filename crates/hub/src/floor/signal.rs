//! Telling a person's Desk hub links that their floor or plans' usage
//! changed. Changes come in bursts (a turn begins, waits and ends within a
//! second) and in streams, so each person's are gathered for a moment, sent
//! once, and told again only a little later.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use workforce_common::channels::desk::DeskSignal;

/// How long changes are gathered before they are sent.
const GATHER: Duration = Duration::from_millis(500);

/// The least between two tellings of one change: a stream of them is a few.
const APART: Duration = Duration::from_secs(2);

/// Whose change: a person's, or (none) the holder's of this hub.
type Change = (DeskSignal, Option<String>);

/// Where changes are told, gathered, to every replica's links.
#[derive(Clone)]
pub struct Signals(mpsc::UnboundedSender<Change>);

impl Signals {
    /// Starts gathering changes, sending each batch through the hub's
    /// session push.
    pub fn start() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(gather(rx));
        Self(tx)
    }

    /// `signal` changed for `owner`.
    pub fn send(&self, signal: DeskSignal, owner: Option<&str>) {
        let _ = self.0.send((signal, owner.map(str::to_string)));
    }
}

async fn gather(mut rx: mpsc::UnboundedReceiver<Change>) {
    let mut sent: HashMap<Change, Instant> = HashMap::new();
    let mut due: HashMap<Change, Instant> = HashMap::new();
    loop {
        let next = due.values().min().copied();
        let open = tokio::select! {
            change = rx.recv() => match change {
                Some(change) => {
                    let soon = Instant::now() + GATHER;
                    let at = sent.get(&change).map_or(soon, |at| soon.max(*at + APART));
                    due.entry(change).or_insert(at);
                    continue;
                }
                None => false,
            },
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => true,
        };
        let now = Instant::now();
        let ready: Vec<Change> = due
            .extract_if(|_, at| !open || *at <= now)
            .map(|(change, _)| change)
            .collect();
        sent.retain(|_, at| *at + APART > now);
        if let Some(push) = crate::session_push::installed() {
            for (signal, owner) in &ready {
                push.signal(*signal, owner.as_deref()).await;
            }
        }
        sent.extend(ready.into_iter().map(|change| (change, now)));
        if !open {
            return;
        }
    }
}

/// `signal` changed for `owner`, where this hub keeps a floor.
pub fn changed(signal: DeskSignal, owner: Option<&str>) {
    if let Some(installed) = super::installed() {
        installed.signals.send(signal, owner);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::broadcast::{self, error::TryRecvError};

    use super::*;
    use crate::broadcast::BroadcastMessage;

    /// How often `owner`'s links were told their floor changed.
    fn told(heard: &mut broadcast::Receiver<BroadcastMessage>, owner: &str) -> usize {
        std::iter::from_fn(|| loop {
            match heard.try_recv() {
                Err(TryRecvError::Lagged(_)) => {}
                message => return message.ok(),
            }
        })
        .filter(|m| {
            m.msg_type == DeskSignal::Floor.frame() && m.target_identity.as_deref() == Some(owner)
        })
        .count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_is_told_once_and_a_steady_stream_a_few_times() {
        let mut heard = crate::session_push::subscribe_for_tests();
        let signals = Signals::start();
        let burst = uuid::Uuid::new_v4().to_string();
        for _ in 0..1000 {
            signals.send(DeskSignal::Floor, Some(&burst));
        }
        tokio::time::sleep(GATHER * 2).await;
        assert_eq!(told(&mut heard, &burst), 1);

        let steady = uuid::Uuid::new_v4().to_string();
        for _ in 0..100 {
            signals.send(DeskSignal::Floor, Some(&steady));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(APART * 2).await;
        let times = told(&mut heard, &steady);
        assert!((5..=6).contains(&times), "{times} times in ten seconds");
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_change_is_told_and_one_persons_stream_never_holds_up_anothers() {
        let mut heard = crate::session_push::subscribe_for_tests();
        let signals = Signals::start();
        let [busy, other] = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
        signals.send(DeskSignal::Floor, Some(&busy));
        tokio::time::sleep(GATHER * 2).await;
        assert_eq!(told(&mut heard, &busy), 1);
        signals.send(DeskSignal::Floor, Some(&busy));
        signals.send(DeskSignal::Floor, Some(&other));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(told(&mut heard, &other), 1, "within a moment");
        signals.send(DeskSignal::Floor, Some(&busy));
        tokio::time::sleep(APART).await;
        assert_eq!(told(&mut heard, &busy), 1, "the rest, once");
    }
}
