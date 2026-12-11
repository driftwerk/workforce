//! What a CLI run reads on stdin: one payload, or a first line held open for
//! the follow-ups written into it while it runs.
//!
//! A held stdin closes once the CLI has taken every line it was written. With
//! `--replay-user-messages` Claude Code echoes each user message it takes
//! from stdin, before the result of the turn that took it, so the lines
//! written are counted against the echoes seen at each result. One task, the
//! keeper, writes the follow-ups and decides the close, so no write races
//! it.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};

/// How long a CLI that has said all it will may linger before its run is
/// ended for it. The CLI normally exits within a second of its stdin
/// closing; one that does not is held open by a background child, and the
/// round is over.
pub(crate) const EXIT_GRACE: Duration = Duration::from_secs(10);

/// Lines the keeper may have written ahead of the transport: a CLI this far
/// behind has stopped reading its stdin.
const BACKLOG: usize = 64;

/// What a CLI run reads on stdin.
pub enum Stdin {
    /// Written whole, then closed.
    Once(String),
    /// The first line, then each line the round writes into `intake` while
    /// the CLI runs, until the keeper closes it.
    Held { first: String, intake: Intake },
}

#[cfg(test)]
impl Stdin {
    /// What the CLI reads first.
    pub(crate) fn first(&self) -> &str {
        match self {
            Self::Once(first) | Self::Held { first, .. } => first,
        }
    }
}

/// Where a round writes into the stdin of the CLI running it.
pub struct Feed(mpsc::UnboundedSender<Fed>);

/// The lines a round writes into a held stdin, for its keeper.
pub struct Intake(mpsc::UnboundedReceiver<Fed>);

/// A line for a held stdin.
enum Fed {
    /// A user message.
    Message(String),
    /// A request that the CLI end the turn it is running.
    Interrupt(String),
}

impl Fed {
    fn interrupts(&self) -> bool {
        matches!(self, Self::Interrupt(_))
    }
}

/// A held stdin's two ends.
pub fn feed() -> (Feed, Intake) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Feed(tx), Intake(rx))
}

impl Feed {
    /// Write a user message of `content` into the running CLI; false once
    /// its stdin no longer takes one.
    pub fn send(&self, content: &[Value]) -> bool {
        !content.is_empty() && self.0.send(Fed::Message(user_line(content))).is_ok()
    }

    /// Ask the running CLI to end its turn; false once its stdin no longer
    /// takes the request.
    pub fn interrupt(&self) -> bool {
        let request = json!({
            "type": "control_request",
            "request_id": uuid::Uuid::new_v4().to_string(),
            "request": { "subtype": "interrupt" },
        });
        self.0.send(Fed::Interrupt(format!("{request}\n"))).is_ok()
    }
}

/// A user message of `content` as one stream-json line.
pub(crate) fn user_line(content: &[Value]) -> String {
    let message = json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    });
    format!("{message}\n")
}

/// Where a CLI's stream stands, as a keeper reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Standing {
    /// The results it has reported.
    pub results: usize,
    /// The stdin user messages it has echoed as taken.
    pub taken: usize,
    /// Its last result reported a failed turn.
    pub failed: bool,
}

/// How a run's stdin is kept once its payload is written.
pub(crate) enum Keeper {
    /// Closed with the payload: the run is over at its first result.
    Once,
    /// Held for the follow-ups `intake` carries.
    Held(Intake),
}

impl Stdin {
    /// The payload a transport writes first, and the keeper of the rest.
    pub(crate) fn split(self) -> (String, Keeper) {
        match self {
            Self::Once(payload) => (payload, Keeper::Once),
            Self::Held { first, intake } => (first, Keeper::Held(intake)),
        }
    }

    pub(crate) fn held(&self) -> bool {
        matches!(self, Self::Held { .. })
    }
}

impl Keeper {
    /// Where the transport reads the lines written after the payload, for a
    /// held stdin, and the keeper's end of it.
    pub(crate) fn input(&self) -> (Option<mpsc::Sender<String>>, Option<mpsc::Receiver<String>>) {
        match self {
            Self::Once => (None, None),
            Self::Held(_) => {
                let (tx, rx) = mpsc::channel(BACKLOG);
                (Some(tx), Some(rx))
            }
        }
    }

    /// Keep the stdin until the run's end is decided, then say on `ending`
    /// how long the CLI may linger before it is ended. `standing` follows
    /// the stream; `sink` takes the lines written after the payload, and
    /// dropping it closes stdin.
    pub(crate) async fn keep(
        self,
        sink: Option<mpsc::Sender<String>>,
        mut standing: watch::Receiver<Standing>,
        ending: watch::Sender<Option<Duration>>,
    ) {
        let grace = match (self, sink) {
            (Self::Held(intake), Some(sink)) => hold(intake, sink, standing).await,
            _ => standing
                .wait_for(|now| now.results > 0)
                .await
                .ok()
                .map(|_| EXIT_GRACE),
        };
        if let Some(grace) = grace {
            let _ = ending.send(Some(grace));
        }
    }
}

/// Write what `intake` carries into `sink` until a result settles the run:
/// how long the CLI may then linger, or `None` when its stream ended first.
///
/// A result ends the run once every line written was taken, or when the
/// turn failed, was interrupted, or the CLI echoes nothing it takes. Lines
/// still untaken then would run as turns of their own, so the CLI is ended
/// at once; with none, stdin closes and it may exit on its own. A result
/// with lines untaken and nothing failed waits for the turn that takes them.
/// A CLI that stops reading its stdin is ended at once.
async fn hold(
    mut intake: Intake,
    sink: mpsc::Sender<String>,
    mut standing: watch::Receiver<Standing>,
) -> Option<Duration> {
    let mut written = 1;
    let mut stopping = false;
    let mut open = true;
    let mut results = 0;
    loop {
        // Lines written before a result are read before it is judged.
        tokio::select! {
            biased;
            fed = intake.0.recv(), if open => match fed {
                Some(fed) => {
                    stopping |= fed.interrupts();
                    match write(&sink, fed) {
                        Ok(count) => written += count,
                        Err(TrySendError::Closed(_)) => {
                            intake.0.close();
                            open = false;
                        }
                        Err(TrySendError::Full(_)) => return Some(Duration::ZERO),
                    }
                }
                None => open = false,
            },
            changed = standing.changed() => {
                changed.ok()?;
                let now = *standing.borrow_and_update();
                if now.results == results {
                    continue;
                }
                results = now.results;
                let settled = now.taken.max(1) >= written;
                let ends = stopping || now.failed || now.taken == 0;
                if !ends && !settled {
                    continue;
                }
                intake.0.close();
                open = false;
                let late: Vec<Fed> = std::iter::from_fn(|| intake.0.try_recv().ok()).collect();
                if ends || late.is_empty() || late.iter().any(Fed::interrupts) {
                    return Some(if settled { EXIT_GRACE } else { Duration::ZERO });
                }
                for fed in late {
                    match write(&sink, fed) {
                        Ok(count) => written += count,
                        Err(TrySendError::Closed(_)) => break,
                        Err(TrySendError::Full(_)) => return Some(Duration::ZERO),
                    }
                }
            }
        }
    }
}

/// Write `fed` into `sink` without waiting on it: how many user messages
/// that adds.
fn write(sink: &mpsc::Sender<String>, fed: Fed) -> Result<usize, TrySendError<String>> {
    let (line, count) = match fed {
        Fed::Message(line) => (line, 1),
        Fed::Interrupt(line) => (line, 0),
    };
    sink.try_send(line).map(|()| count)
}

/// Resolves once `ending` has said the run is over and its grace has passed;
/// never, if it never says so.
pub(crate) async fn ended(mut ending: watch::Receiver<Option<Duration>>) {
    match ending
        .wait_for(Option::is_some)
        .await
        .map(|grace| grace.unwrap_or_default())
    {
        Ok(grace) => tokio::time::sleep(grace).await,
        Err(_) => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held stdin's keeper at work: what it was written, and its verdict.
    struct Kept {
        feed: Feed,
        lines: mpsc::Receiver<String>,
        standing: watch::Sender<Standing>,
        ending: watch::Receiver<Option<Duration>>,
    }

    fn kept() -> Kept {
        let (feed, intake) = super::feed();
        let keeper = Keeper::Held(intake);
        let (sink, lines) = keeper.input();
        let (standing, watched) = watch::channel(Standing::default());
        let (ended, ending) = watch::channel(None);
        tokio::spawn(keeper.keep(sink, watched, ended));
        Kept {
            feed,
            lines: lines.unwrap(),
            standing,
            ending,
        }
    }

    fn text(text: &str) -> Vec<Value> {
        vec![json!({ "type": "text", "text": text })]
    }

    impl Kept {
        fn stand(&self, results: usize, taken: usize, failed: bool) {
            self.standing.send_replace(Standing {
                results,
                taken,
                failed,
            });
        }

        async fn verdict(&mut self) -> Option<Duration> {
            tokio::time::timeout(
                Duration::from_secs(5),
                self.ending.wait_for(Option::is_some),
            )
            .await
            .ok()
            .and_then(|seen| seen.ok().and_then(|grace| *grace))
        }

        async fn undecided(&mut self) -> bool {
            tokio::time::timeout(
                Duration::from_millis(100),
                self.ending.wait_for(Option::is_some),
            )
            .await
            .is_err()
        }
    }

    #[tokio::test]
    async fn a_result_with_every_line_taken_closes_stdin_with_a_grace() {
        let mut kept = kept();
        kept.stand(1, 1, false);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
        assert!(kept.lines.recv().await.is_none(), "stdin is closed");
        assert!(!kept.feed.send(&text("late")), "nothing more is taken");
    }

    #[tokio::test]
    async fn a_follow_up_not_yet_taken_holds_the_run_for_the_turn_that_takes_it() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        let line = kept.lines.recv().await.unwrap();
        let written: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(written["message"]["content"][0]["text"], "also staging");
        kept.stand(1, 1, false);
        assert!(kept.undecided().await, "a result with a line untaken waits");
        kept.stand(2, 2, false);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn a_failed_turn_ends_the_run_at_once_when_a_line_is_untaken() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        kept.lines.recv().await.unwrap();
        kept.stand(1, 1, true);
        assert_eq!(kept.verdict().await, Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn a_failed_turn_that_took_every_line_closes_stdin() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        kept.lines.recv().await.unwrap();
        kept.stand(1, 2, true);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn an_interrupt_is_written_and_ends_the_run_at_the_next_result() {
        let mut kept = kept();
        assert!(kept.feed.interrupt());
        let line: Value = serde_json::from_str(&kept.lines.recv().await.unwrap()).unwrap();
        assert_eq!(line["type"], "control_request");
        assert_eq!(line["request"]["subtype"], "interrupt");
        kept.stand(1, 1, false);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn an_interrupt_arriving_with_the_result_ends_the_run() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        assert!(kept.feed.interrupt());
        kept.stand(1, 1, false);
        assert_eq!(
            kept.verdict().await,
            Some(Duration::ZERO),
            "the run is not left waiting"
        );
    }

    #[tokio::test]
    async fn an_interrupt_after_an_unsettled_result_ends_the_run_at_the_next_result() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        kept.stand(1, 1, false);
        assert!(kept.undecided().await);
        assert!(kept.feed.interrupt());
        kept.stand(2, 2, false);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn a_cli_that_stops_reading_its_stdin_is_ended_at_once() {
        let mut kept = kept();
        for _ in 0..=BACKLOG {
            assert!(kept.feed.send(&text("more")));
        }
        assert_eq!(kept.verdict().await, Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn a_cli_that_echoes_nothing_takes_no_follow_up_and_is_ended_at_its_result() {
        let mut kept = kept();
        assert!(kept.feed.send(&text("also staging")));
        kept.lines.recv().await.unwrap();
        kept.stand(1, 0, false);
        assert_eq!(kept.verdict().await, Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn a_cli_that_echoes_nothing_and_was_written_nothing_more_closes_as_before() {
        let mut kept = kept();
        kept.stand(1, 0, false);
        assert_eq!(kept.verdict().await, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn a_once_stdin_is_over_at_its_first_result() {
        let (standing, watched) = watch::channel(Standing::default());
        let (ended, mut ending) = watch::channel(None);
        tokio::spawn(Keeper::Once.keep(None, watched, ended));
        standing.send_replace(Standing {
            results: 1,
            ..Standing::default()
        });
        let grace = ending.wait_for(Option::is_some).await.unwrap();
        assert_eq!(*grace, Some(EXIT_GRACE));
    }

    #[tokio::test]
    async fn an_empty_message_is_never_written() {
        let (feed, _intake) = super::feed();
        assert!(!feed.send(&[]));
    }
}
