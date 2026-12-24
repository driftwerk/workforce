use std::time::{Duration, SystemTime};

use tokio::time::Instant;

/// How much further the computer's clock goes than the steady one before it
/// is taken to have slept.
const NOTICED: Duration = Duration::from_secs(5);

/// Notices that the computer slept: its clock went on and the steady one,
/// which every time limit here goes by, stood still.
pub(super) struct Awake {
    wall: fn() -> SystemTime,
    was: (SystemTime, Instant),
}

impl Awake {
    pub(super) fn new(wall: fn() -> SystemTime) -> Self {
        Self {
            wall,
            was: (wall(), Instant::now()),
        }
    }

    /// Waits until it has slept and woken.
    pub(super) async fn woken(&mut self) {
        while !self.slept() {
            tokio::time::sleep(NOTICED).await;
        }
    }

    /// Whether it slept since this was last asked.
    pub(super) fn slept(&mut self) -> bool {
        let now = ((self.wall)(), Instant::now());
        let was = std::mem::replace(&mut self.was, now);
        let by_the_wall = now.0.duration_since(was.0).unwrap_or_default();
        by_the_wall.saturating_sub(now.1.duration_since(was.1)) > NOTICED
    }
}
