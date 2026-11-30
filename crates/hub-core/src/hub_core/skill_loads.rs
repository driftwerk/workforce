//! Loads of a built-in skill onto an agent's tools as one person, one at a
//! time, and what each came to, remembered for a while so the same load is
//! not tried on every turn or poll that finds a tool of the skill missing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// How long what a load came to is answered from memory.
pub const REMEMBERED_FOR: Duration = Duration::from_secs(300);

/// What a load said about itself (its hint), or why it failed.
pub type Outcome = Result<Option<String>, String>;

/// What asking for a skill's tools came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// What was wanted was there.
    Present,
    /// The skill was loaded now, to this outcome.
    Tried(Outcome),
    /// A load as this person was tried lately, to this outcome.
    Remembered(Outcome),
}

/// What one load came to, when, and the wanted tools it left missing.
#[derive(Debug)]
struct Tried {
    at: Instant,
    outcome: Outcome,
    left: Vec<String>,
}

/// The skill loads one agent's tools have had, by skill and person.
#[derive(Debug)]
pub struct SkillLoads {
    tried: Mutex<HashMap<(String, String), Tried>>,
    remembered_for: Duration,
}

impl Default for SkillLoads {
    fn default() -> Self {
        Self::remembering_for(REMEMBERED_FOR)
    }
}

impl SkillLoads {
    pub fn remembering_for(remembered_for: Duration) -> Self {
        Self {
            tried: Mutex::default(),
            remembered_for,
        }
    }

    /// What loading `skill` as `owner` lately came to, if that load left
    /// every tool in `missing` missing too: loading again would add none.
    pub fn remembered(&self, skill: &str, owner: &str, missing: &[String]) -> Option<Outcome> {
        let mut tried = self.tried.lock();
        self.forget_stale(&mut tried);
        tried
            .get(&(skill.to_string(), owner.to_string()))
            .filter(|done| missing.iter().all(|tool| done.left.contains(tool)))
            .map(|done| done.outcome.clone())
    }

    /// Remember that loading `skill` as `owner` came to `outcome`, leaving
    /// `left` missing.
    pub fn remember(&self, skill: &str, owner: &str, outcome: Outcome, left: Vec<String>) {
        self.tried.lock().insert(
            (skill.to_string(), owner.to_string()),
            Tried {
                at: Instant::now(),
                outcome,
                left,
            },
        );
    }

    /// Load `skill` as `owner` with `load` unless no wanted tool is
    /// `missing`, or a remembered load as them left all of those missing too.
    /// One lock is held across, so two callers never load a skill at once
    /// and the second finds what the first loaded.
    pub fn settle(
        &self,
        skill: &str,
        owner: &str,
        missing: impl Fn() -> Vec<String>,
        load: impl FnOnce() -> Outcome,
    ) -> Settled {
        if missing().is_empty() {
            return Settled::Present;
        }
        let mut tried = self.tried.lock();
        let lacking = missing();
        if lacking.is_empty() {
            return Settled::Present;
        }
        self.forget_stale(&mut tried);
        let key = (skill.to_string(), owner.to_string());
        if let Some(done) = tried
            .get(&key)
            .filter(|done| lacking.iter().all(|tool| done.left.contains(tool)))
        {
            return Settled::Remembered(done.outcome.clone());
        }
        let outcome = load();
        tried.insert(
            key,
            Tried {
                at: Instant::now(),
                outcome: outcome.clone(),
                left: missing(),
            },
        );
        Settled::Tried(outcome)
    }

    fn forget_stale(&self, tried: &mut HashMap<(String, String), Tried>) {
        tried.retain(|_, done| done.at.elapsed() < self.remembered_for);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn read() -> Vec<String> {
        vec!["email.read".to_string()]
    }

    #[test]
    fn a_load_is_tried_once_per_person_while_remembered_and_again_after() {
        let loads = SkillLoads::remembering_for(Duration::from_millis(50));
        let runs = AtomicUsize::new(0);
        let load = || {
            runs.fetch_add(1, Ordering::SeqCst);
            Err("no account".to_string())
        };

        assert_eq!(
            loads.settle("email", "bob", read, load),
            Settled::Tried(Err("no account".into()))
        );
        assert_eq!(
            loads.settle("email", "bob", read, load),
            Settled::Remembered(Err("no account".into()))
        );
        assert_eq!(
            loads.remembered("email", "bob", &read()),
            Some(Err("no account".into()))
        );
        assert_eq!(
            loads.settle("email", "ann", read, load),
            Settled::Tried(Err("no account".into())),
            "another person's load is their own"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(loads.remembered("email", "bob", &read()), None);
        assert!(matches!(
            loads.settle("email", "bob", read, load),
            Settled::Tried(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    /// A load that left only a tool this configuration never registers is
    /// not repeated for it, but a tool it did register going missing since
    /// is loaded again.
    #[test]
    fn a_load_is_remembered_only_for_what_it_left_missing() {
        let loads = SkillLoads::default();
        let runs = AtomicUsize::new(0);
        let load = || {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        };
        let setup = || vec!["email.setup".to_string()];
        let both = || vec!["email.setup".to_string(), "email.read".to_string()];

        assert_eq!(
            loads.settle("email", "bob", setup, load),
            Settled::Tried(Ok(None))
        );
        assert_eq!(
            loads.settle("email", "bob", setup, load),
            Settled::Remembered(Ok(None))
        );
        assert_eq!(loads.remembered("email", "bob", &both()), None);
        assert_eq!(
            loads.settle("email", "bob", both, load),
            Settled::Tried(Ok(None))
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn what_is_present_is_never_loaded() {
        let loads = SkillLoads::default();
        assert_eq!(
            loads.settle("email", "bob", Vec::new, || unreachable!()),
            Settled::Present
        );
        assert_eq!(loads.remembered("email", "bob", &[]), None);
    }
}
