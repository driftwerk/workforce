//! How long each sentence a phone asks for takes, and how it ends, as the log
//! has it: never its words, whose agent's they are, or in which voice.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::response::Response;
use parking_lot::Mutex;
use uuid::Uuid;

tokio::task_local! {
    /// The sentence that what runs here is for, if one.
    static SENTENCE: Arc<Mutex<Times>>;
}

#[derive(Default)]
struct Times {
    /// How often the phone wasn't read in time, and was let in as last read.
    kept: u32,
    standing: Duration,
    voices: Duration,
    counted: Duration,
    provider: Duration,
    asked: Option<(&'static str, usize)>,
}

/// What a sentence waits for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Part {
    /// What the phone may do.
    Standing,
    /// The voices there are.
    Voices,
    /// What the phone had spoken today.
    Counted,
    Provider,
}

/// One part of a sentence under way, counted once dropped.
struct Waits {
    part: Part,
    since: Instant,
    times: Arc<Mutex<Times>>,
}

impl Drop for Waits {
    fn drop(&mut self) {
        let mut times = self.times.lock();
        let took = match self.part {
            Part::Standing => &mut times.standing,
            Part::Voices => &mut times.voices,
            Part::Counted => &mut times.counted,
            Part::Provider => &mut times.provider,
        };
        *took += self.since.elapsed();
    }
}

/// Runs `waits`, the `part` of the sentence under way.
pub(super) async fn during<T>(part: Part, waits: impl Future<Output = T>) -> T {
    let _counted = SENTENCE.try_with(|times| Waits {
        part,
        since: Instant::now(),
        times: Arc::clone(times),
    });
    waits.await
}

/// The phone wasn't read in time, and is let in as it was last read.
pub(super) fn goes_by_kept() {
    let _ = SENTENCE.try_with(|times| times.lock().kept += 1);
}

/// `provider` is to say `bytes` of text.
pub(super) fn asks(provider: &'static str, bytes: usize) {
    let _ = SENTENCE.try_with(|times| times.lock().asked = Some((provider, bytes)));
}

/// A sentence under way, logged once it is over: answered, though the phone
/// may yet leave before it has the sound, or dropped. That is when the phone
/// gave it up, or its link ended.
struct Sentence {
    phone: Uuid,
    since: Instant,
    status: Option<u16>,
    times: Arc<Mutex<Times>>,
}

impl Drop for Sentence {
    fn drop(&mut self) {
        let ms = |took: Duration| u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        let times = self.times.lock();
        tracing::info!(
            phone = %self.phone,
            provider = times.asked.map(|(provider, _)| provider),
            bytes = times.asked.map(|(_, bytes)| bytes),
            kept = times.kept,
            standing_ms = ms(times.standing),
            voices_ms = ms(times.voices),
            counted_ms = ms(times.counted),
            provider_ms = ms(times.provider),
            total_ms = ms(self.since.elapsed()),
            gave_up = self.status.is_none(),
            status = self.status,
            "a sentence for a phone"
        );
    }
}

/// Runs `answers`, which answer `phone` a sentence, and logs how that went;
/// within another of these, as part of it.
pub async fn timed(phone: Uuid, answers: impl Future<Output = Response>) -> Response {
    if SENTENCE.try_with(|_| ()).is_ok() {
        return answers.await;
    }
    let mut sentence = Sentence {
        phone,
        since: Instant::now(),
        status: None,
        times: Arc::default(),
    };
    let answer = SENTENCE.scope(Arc::clone(&sentence.times), answers).await;
    sentence.status = Some(answer.status().as_u16());
    answer
}
