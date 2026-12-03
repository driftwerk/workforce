//! Loads of a built-in skill onto an agent's tools as one person, one at a
//! time per skill and person, and what each came to, remembered for a while
//! so the same load is not tried on every turn or poll that finds a tool of
//! the skill missing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// How long a load that succeeded is answered from memory.
pub const REMEMBERED_FOR: Duration = Duration::from_secs(300);

/// How long a load that failed is: what failed (a vault read, a network
/// blip) may well not fail again.
pub const FAILURE_REMEMBERED_FOR: Duration = Duration::from_secs(30);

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

/// What one load came to, when, and the skill's tools it left absent.
#[derive(Debug)]
struct Tried {
    at: Instant,
    outcome: Outcome,
    left: Vec<String>,
}

impl Tried {
    fn answers(&self, missing: &[String]) -> bool {
        missing.iter().all(|tool| self.left.contains(tool))
    }
}

/// The skill loads one agent's tools have had, by skill and person.
#[derive(Debug)]
pub struct SkillLoads {
    tried: Mutex<HashMap<Key, Tried>>,
    /// One lock per skill and person, held across a load of it, so only
    /// callers loading the same skill as the same person wait on each other.
    loading: Mutex<HashMap<Key, Arc<Mutex<()>>>>,
    remembered_for: Duration,
    failure_remembered_for: Duration,
}

impl Default for SkillLoads {
    fn default() -> Self {
        Self {
            tried: Mutex::default(),
            loading: Mutex::default(),
            remembered_for: REMEMBERED_FOR,
            failure_remembered_for: FAILURE_REMEMBERED_FOR,
        }
    }
}

impl SkillLoads {
    /// Loads remembered for `remembered_for`, failed or not.
    pub fn remembering_for(remembered_for: Duration) -> Self {
        Self {
            remembered_for,
            failure_remembered_for: remembered_for,
            ..Self::default()
        }
    }

    /// What loading `skill` as `owner` lately came to, if that load left
    /// every tool in `missing` absent too: loading again would add none.
    pub fn remembered(&self, skill: &str, owner: &str, missing: &[String]) -> Option<Outcome> {
        let mut tried = self.tried.lock();
        tried.retain(|_, done| {
            done.at.elapsed()
                < match done.outcome {
                    Ok(_) => self.remembered_for,
                    Err(_) => self.failure_remembered_for,
                }
        });
        tried
            .get(&key(skill, owner))
            .filter(|done| done.answers(missing))
            .map(|done| done.outcome.clone())
    }

    /// Remember that loading `skill` as `owner` came to `outcome`, leaving
    /// `left` of the skill's tools absent.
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
    /// `missing`, or a remembered load as them left all of those absent too.
    /// What the load came to is remembered with what of the skill is
    /// `absent` after it, whatever this caller wanted, so callers wanting
    /// different tools of a skill answer each other. Loads of one skill as
    /// one person run one at a time, and the second finds what the first
    /// loaded; any other load goes ahead. The wait and the load block their
    /// thread, never a runtime worker's turn.
    pub fn settle(
        &self,
        skill: &str,
        owner: &str,
        missing: impl Fn() -> Vec<String>,
        absent: impl FnOnce() -> Vec<String>,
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
        let gate = {
            let mut loading = self.loading.lock();
            loading.retain(|_, gate| Arc::strong_count(gate) > 1);
            Arc::clone(loading.entry(key(skill, owner)).or_default())
        };
        blocking(|| {
            let _loading = gate.lock();
            answered().unwrap_or_else(|| {
                let outcome = load();
                self.remember(skill, owner, outcome.clone(), absent());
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

    fn tools(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn read() -> Vec<String> {
        tools(&["email.read"])
    }

    fn inbox() -> Vec<String> {
        tools(&["email.inbox"])
    }

    /// What a load with no account leaves of email.
    fn but_setup() -> Vec<String> {
        tools(&["email.inbox", "email.read"])
    }

    #[test]
    fn a_load_is_tried_once_per_person_while_remembered_and_again_after() {
        let loads = SkillLoads::remembering_for(Duration::from_millis(50));
        let runs = AtomicUsize::new(0);
        let load = || {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        };

        assert_eq!(
            loads.settle("email", "bob", read, but_setup, load),
            Settled::Tried(Ok(None))
        );
        assert_eq!(
            loads.settle("email", "bob", read, but_setup, load),
            Settled::Remembered(Ok(None))
        );
        assert_eq!(
            loads.settle("email", "ann", read, but_setup, load),
            Settled::Tried(Ok(None)),
            "another person's load is their own"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(loads.remembered("email", "bob", &read()), None);
        assert!(matches!(
            loads.settle("email", "bob", read, but_setup, load),
            Settled::Tried(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    /// Callers wanting different tools of one skill (a poll its inbox, a
    /// turn its reads) answer each other from one load, which is
    /// remembered for all it left absent, not just what its caller wanted.
    #[test]
    fn callers_wanting_different_tools_of_a_skill_answer_each_other() {
        let loads = SkillLoads::default();
        let runs = AtomicUsize::new(0);
        let load = || {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(Some("No email accounts configured.".into()))
        };
        for wanted in [inbox, read, inbox, read] {
            loads.settle("email", "bob", wanted, but_setup, load);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A tool a remembered load registered, gone since, is loaded again.
    #[test]
    fn a_tool_the_load_registered_going_missing_loads_again() {
        let loads = SkillLoads::default();
        let runs = AtomicUsize::new(0);
        let load = || {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        };
        let setup = || tools(&["email.setup"]);
        assert_eq!(
            loads.settle("email", "bob", setup, setup, load),
            Settled::Tried(Ok(None))
        );
        assert_eq!(
            loads.settle("email", "bob", setup, setup, load),
            Settled::Remembered(Ok(None))
        );
        assert_eq!(
            loads.settle("email", "bob", read, setup, load),
            Settled::Tried(Ok(None))
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// A failure is answered from memory for a short while only.
    #[test]
    fn a_failure_is_remembered_for_less_long_than_a_success() {
        let loads = SkillLoads::default();
        loads.remember("email", "bob", Err("vault down".into()), read());
        loads.remember("jira", "bob", Ok(None), tools(&["jira.search"]));
        assert_eq!(
            loads.remembered("email", "bob", &read()),
            Some(Err("vault down".into()))
        );
        let stale = Instant::now() - FAILURE_REMEMBERED_FOR;
        loads
            .tried
            .lock()
            .values_mut()
            .for_each(|done| done.at = stale);
        assert_eq!(loads.remembered("email", "bob", &read()), None);
        assert_eq!(
            loads.remembered("jira", "bob", &tools(&["jira.search"])),
            Some(Ok(None))
        );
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
                loads.settle("google", "ann", read, read, || {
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
                done.send(loads.settle(skill, owner, read, read, || Ok(None)))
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
        loads.settle("jira", "bob", read, read, || Ok(None));
        assert_eq!(
            loads.loading.lock().len(),
            1,
            "a load's lock goes once no one holds it"
        );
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
                loads.settle("email", "bob", read, read, || {
                    started.wait();
                    std::thread::sleep(Duration::from_millis(50));
                    runs.fetch_add(1, Ordering::SeqCst);
                    Err("no account".to_string())
                })
            })
        };
        started.wait();
        assert_eq!(
            loads.settle("email", "bob", read, read, || {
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
            loads.settle("email", "bob", Vec::new, Vec::new, || unreachable!()),
            Settled::Present
        );
        assert_eq!(loads.remembered("email", "bob", &[]), None);
    }
}
