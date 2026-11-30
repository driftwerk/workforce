//! Loads of a built-in skill onto an agent's tools as one person, one at a
//! time per skill and person, and what each came to, remembered for a while
//! so the same load is not tried on every turn or poll that finds a tool of
//! the skill missing.

use std::collections::HashMap;
use std::sync::Arc;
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

type Key = (String, String);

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
    tried: Mutex<HashMap<Key, Tried>>,
    /// One lock per skill and person, held across a load of it, so only
    /// callers loading the same skill as the same person wait on each other.
    loading: Mutex<HashMap<Key, Arc<Mutex<()>>>>,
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
            loading: Mutex::default(),
            remembered_for,
        }
    }

    /// What loading `skill` as `owner` lately came to, if that load left
    /// every tool in `missing` missing too: loading again would add none.
    pub fn remembered(&self, skill: &str, owner: &str, missing: &[String]) -> Option<Outcome> {
        let mut tried = self.tried.lock();
        tried.retain(|_, done| done.at.elapsed() < self.remembered_for);
        tried
            .get(&key(skill, owner))
            .filter(|done| missing.iter().all(|tool| done.left.contains(tool)))
            .map(|done| done.outcome.clone())
    }

    /// Remember that loading `skill` as `owner` came to `outcome`, leaving
    /// `left` missing.
    pub fn remember(&self, skill: &str, owner: &str, outcome: Outcome, left: Vec<String>) {
        self.tried.lock().insert(
            key(skill, owner),
            Tried {
                at: Instant::now(),
                outcome,
                left,
            },
        );
    }

    /// Load `skill` as `owner` with `load` unless no wanted tool is
    /// `missing`, or a remembered load as them left all of those missing too.
    /// Loads of one skill as one person run one at a time, and the second
    /// finds what the first loaded; any other load goes ahead. The wait and
    /// the load block their thread, never a runtime worker's turn.
    pub fn settle(
        &self,
        skill: &str,
        owner: &str,
        missing: impl Fn() -> Vec<String>,
        load: impl FnOnce() -> Outcome,
    ) -> Settled {
        let answered = || {
            let lacking = missing();
            match lacking.is_empty() {
                true => Some(Settled::Present),
                false => self
                    .remembered(skill, owner, &lacking)
                    .map(Settled::Remembered),
            }
        };
        if let Some(settled) = answered() {
            return settled;
        }
        let gate = Arc::clone(self.loading.lock().entry(key(skill, owner)).or_default());
        blocking(|| {
            let _loading = gate.lock();
            answered().unwrap_or_else(|| {
                let outcome = load();
                self.remember(skill, owner, outcome.clone(), missing());
                Settled::Tried(outcome)
            })
        })
    }
}

fn key(skill: &str, owner: &str) -> Key {
    (skill.to_string(), owner.to_string())
}

/// Run `f`, which blocks, handing a multi-threaded runtime's worker's other
/// tasks on first.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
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

    /// A slow load holds up only callers loading the same skill as the
    /// same person: another skill, or the same skill as someone else, goes
    /// ahead meanwhile.
    #[test]
    fn a_slow_load_holds_up_only_its_own_skill_and_person() {
        let loads = Arc::new(SkillLoads::default());
        let (started, release) = (
            Arc::new(std::sync::Barrier::new(2)),
            Arc::new(std::sync::Barrier::new(2)),
        );
        let slow = {
            let (loads, started, release) = (
                Arc::clone(&loads),
                Arc::clone(&started),
                Arc::clone(&release),
            );
            std::thread::spawn(move || {
                loads.settle("google", "ann", read, || {
                    started.wait();
                    release.wait();
                    Ok(None)
                })
            })
        };
        started.wait();

        let (done, finished) = std::sync::mpsc::channel();
        for (skill, owner) in [("email", "bob"), ("google", "bob")] {
            let (loads, done) = (Arc::clone(&loads), done.clone());
            std::thread::spawn(move || {
                done.send(loads.settle(skill, owner, read, || Ok(None)))
                    .unwrap()
            });
        }
        for _ in 0..2 {
            assert_eq!(
                finished.recv_timeout(Duration::from_secs(5)),
                Ok(Settled::Tried(Ok(None))),
                "held up by another skill's or person's load"
            );
        }

        release.wait();
        assert_eq!(slow.join().unwrap(), Settled::Tried(Ok(None)));
    }

    /// A load waiting on the same skill and person finds what the first
    /// one came to instead of loading again.
    #[test]
    fn a_second_load_of_the_same_skill_and_person_waits_and_is_answered() {
        let loads = Arc::new(SkillLoads::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(std::sync::Barrier::new(2));
        let first = {
            let (loads, runs, started) =
                (Arc::clone(&loads), Arc::clone(&runs), Arc::clone(&started));
            std::thread::spawn(move || {
                loads.settle("email", "bob", read, || {
                    started.wait();
                    std::thread::sleep(Duration::from_millis(50));
                    runs.fetch_add(1, Ordering::SeqCst);
                    Err("no account".to_string())
                })
            })
        };
        started.wait();
        assert_eq!(
            loads.settle("email", "bob", read, || {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }),
            Settled::Remembered(Err("no account".into()))
        );
        assert_eq!(
            first.join().unwrap(),
            Settled::Tried(Err("no account".into()))
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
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
