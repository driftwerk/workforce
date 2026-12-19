//! Whether a CLI turn is still getting anywhere: when its progress last
//! said anything, and how many of its tools run now, which answer to their
//! own timeouts.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::time::Instant;
use workforce_agent::runner::ProgressEvent;

/// How long a turn's CLI may go with no word of its model while none of its
/// tools runs before its round is cut as stalled: well past the longest a
/// model call goes before its first token, or between the beats of its
/// thinking, and the waits of the CLI's own retries.
pub(crate) const SILENCE: Duration = Duration::from_secs(10 * 60);

/// How many progress events wait on their way on from a tap.
const RELAYED: usize = 64;

/// When a turn was last heard, and how many of its tools run now: kept from
/// the progress it taps.
#[derive(Clone, Default)]
pub(crate) struct Pulse {
    beat: Arc<Mutex<Beat>>,
}

struct Beat {
    at: Instant,
    tools: usize,
}

impl Default for Beat {
    fn default() -> Self {
        Self {
            at: Instant::now(),
            tools: 0,
        }
    }
}

impl Pulse {
    /// Where progress is sent to be heard on its way on to `sink`, when
    /// there is one, for as long as it is held.
    pub(crate) fn tap(
        &self,
        sink: Option<mpsc::Sender<ProgressEvent>>,
    ) -> mpsc::Sender<ProgressEvent> {
        let (tap, mut events) = mpsc::channel(RELAYED);
        let pulse = self.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                pulse.heard(&event);
                if let Some(sink) = &sink {
                    let _ = sink.send(event).await;
                }
            }
        });
        tap
    }

    /// Hears `event`: the turn is heard now, and a tool it starts or ends
    /// counted.
    pub(crate) fn heard(&self, event: &ProgressEvent) {
        self.beat.lock().heard(event);
    }

    /// A round begins: heard now, and running none of its tools, as any a
    /// round before it left were abandoned with it.
    pub(crate) fn round(&self) {
        *self.beat.lock() = Beat::default();
    }

    /// Resolves once the turn has gone `window` unheard with none of its
    /// tools running.
    pub(crate) async fn stalled(&self, window: Duration) {
        loop {
            let (at, tools) = {
                let beat = self.beat.lock();
                (beat.at, beat.tools)
            };
            let now = Instant::now();
            let due = at + window;
            match (tools, due <= now) {
                (0, true) => return,
                (0, false) => tokio::time::sleep_until(due).await,
                _ => tokio::time::sleep_until(now + window).await,
            }
        }
    }
}

impl Beat {
    fn heard(&mut self, event: &ProgressEvent) {
        self.at = Instant::now();
        match event {
            ProgressEvent::ToolStart { .. } => self.tools += 1,
            ProgressEvent::ToolEnd { .. } => self.tools = self.tools.saturating_sub(1),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(60);

    async fn settled() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    async fn stalls_within(pulse: &Pulse, wait: Duration) -> bool {
        tokio::time::timeout(wait, pulse.stalled(WINDOW))
            .await
            .is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_unheard_for_its_window_stalls_and_every_beat_puts_that_off() {
        let (watcher, mut watched) = mpsc::channel(8);
        let pulse = Pulse::default();
        let progress = pulse.tap(Some(watcher));
        tokio::time::advance(WINDOW / 2).await;
        progress.send(ProgressEvent::Thinking).await.unwrap();
        settled().await;
        assert!(
            matches!(watched.recv().await, Some(ProgressEvent::Thinking)),
            "what it hears goes on to its sink"
        );
        assert!(
            !stalls_within(&pulse, WINDOW / 2 + Duration::from_secs(1)).await,
            "the beat put the stall off"
        );
        assert!(
            stalls_within(&pulse, WINDOW).await,
            "unheard for its window"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_running_holds_the_stall_off_until_it_ends_and_a_round_forgets_it() {
        let pulse = Pulse::default();
        let progress = pulse.tap(None);
        let tool = ProgressEvent::ToolStart {
            name: "crew.read".into(),
            round: 0,
            detail: String::new(),
        };
        progress.send(tool.clone()).await.unwrap();
        settled().await;
        assert!(
            !stalls_within(&pulse, 5 * WINDOW).await,
            "a tool answers to its own timeout"
        );

        progress
            .send(ProgressEvent::ToolEnd {
                name: "crew.read".into(),
                success: true,
                duration_ms: 1,
                round: 0,
            })
            .await
            .unwrap();
        settled().await;
        assert!(stalls_within(&pulse, WINDOW + Duration::from_secs(1)).await);

        progress.send(tool).await.unwrap();
        settled().await;
        pulse.round();
        assert!(
            stalls_within(&pulse, WINDOW + Duration::from_secs(1)).await,
            "a tool a round before left running is the next round's no longer"
        );
    }
}
