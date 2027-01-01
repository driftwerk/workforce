//! The steps something reached, each as it was reached, told as how long
//! each took from the one before it.

use std::time::Instant;

use chrono::{DateTime, Utc};

/// A clock steps are marked on: the wall's, where marks are compared with
/// times from elsewhere, or the process's own, where only their spans are.
pub trait Moment: Copy + Ord {
    fn now() -> Self;
    /// The whole milliseconds from `earlier` to it, none when it is before.
    fn millis_since(self, earlier: Self) -> u64;
}

impl Moment for DateTime<Utc> {
    fn now() -> Self {
        Utc::now()
    }

    fn millis_since(self, earlier: Self) -> u64 {
        u64::try_from((self - earlier).num_milliseconds()).unwrap_or(0)
    }
}

impl Moment for Instant {
    fn now() -> Self {
        Instant::now()
    }

    fn millis_since(self, earlier: Self) -> u64 {
        u64::try_from(self.saturating_duration_since(earlier).as_millis()).unwrap_or(u64::MAX)
    }
}

/// The steps something reached, each as it was reached on `At`'s clock.
#[derive(Debug, Clone)]
pub struct Marks<At = DateTime<Utc>>(Vec<(&'static str, At)>);

impl<At> Default for Marks<At> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<At: Moment> Marks<At> {
    /// `steps`, each reached when it says.
    pub fn of(steps: impl IntoIterator<Item = (&'static str, At)>) -> Self {
        Self(steps.into_iter().collect())
    }

    pub fn reached(&mut self, step: &'static str) {
        self.0.push((step, At::now()));
    }

    /// Those reached by `at`, and those after it: all of them while `at`
    /// hasn't come.
    pub fn parted(&self, at: Option<At>) -> [Self; 2] {
        let (by, after) = self
            .0
            .iter()
            .copied()
            .partition(|(_, reached)| at.is_none_or(|at| *reached <= at));
        [Self(by), Self(after)]
    }

    /// How long each took, each from the one before it and the first from
    /// `from`, as `step=ms`.
    pub fn taken(&self, from: At) -> String {
        self.0
            .iter()
            .scan(from, |last, (step, at)| {
                let ms = at.millis_since(std::mem::replace(last, *at));
                Some(format!("{step}={ms}"))
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_step_is_timed_from_the_one_before_it_and_parted_where_asked() {
        let at = |ms| DateTime::UNIX_EPOCH + chrono::Duration::milliseconds(ms);
        let marks = Marks::of([("live", at(120)), ("prompt", at(920)), ("tools", at(900))]);
        assert_eq!(marks.taken(at(0)), "live=120,prompt=800,tools=0");
        assert_eq!(Marks::<DateTime<Utc>>::default().taken(at(0)), "");
        let [by, after] = marks.parted(Some(at(900)));
        assert_eq!(by.taken(at(0)), "live=120,tools=780");
        assert_eq!(after.taken(at(900)), "prompt=20");
        let [all, none] = marks.parted(None);
        assert_eq!(all.taken(at(0)), marks.taken(at(0)));
        assert_eq!(none.taken(at(0)), "");
    }

    #[test]
    fn steps_on_the_process_s_clock_are_timed_alike() {
        let begun = Instant::now();
        let at = |ms| begun + std::time::Duration::from_millis(ms);
        let marks = Marks::of([("worktree", at(120)), ("hold", at(170)), ("late", at(100))]);
        assert_eq!(marks.taken(begun), "worktree=120,hold=50,late=0");
    }
}
