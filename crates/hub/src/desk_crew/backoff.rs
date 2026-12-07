//! How long a step that keeps failing waits before it is tried again.

use std::time::Duration;

/// The wait after `failures` failures in a row: `first`, twice as long
/// each failure after, never past `most`.
pub(crate) fn after(failures: u32, first: Duration, most: Duration) -> Duration {
    first
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(most)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failure_waits_twice_as_long_up_to_the_most() {
        let (first, most) = (Duration::from_secs(20), Duration::from_secs(120));
        let waits: Vec<u64> = (0..=6)
            .map(|n| after(n, first, most).as_secs())
            .collect();
        assert_eq!(waits, [20, 20, 40, 80, 120, 120, 120]);
        assert_eq!(after(u32::MAX, first, most), most);
    }
}
