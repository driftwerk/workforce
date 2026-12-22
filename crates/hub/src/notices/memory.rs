//! Notifications in this process's memory, for a hub without Postgres: one
//! process, so its lock is every taker's.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_core::desk::Importance;

use super::{
    Action, Admitted, Filter, Held, Limits, Made, NewNotice, NewPromise, Notice, NoticePrefs,
    NoticeStore, Promise, PromiseState, State, KEPT, LIMIT_WINDOW,
};

type Pair = (String, String);

#[derive(Default)]
struct Kept {
    notices: Vec<Notice>,
    keys: HashMap<(String, String, String), (Uuid, DateTime<Utc>)>,
    prefs: HashMap<Pair, NoticePrefs>,
    promises: Vec<Promise>,
}

impl Kept {
    /// How many notifications, and of them important ones, `agent_id` sent
    /// `owner` in the hour to `at`: every promise it made them, and those
    /// the ledger counts but a promise's ending, which its making counted.
    fn sent(&self, owner: &str, agent_id: &str, at: DateTime<Utc>) -> (u64, u64) {
        let since = at - LIMIT_WINDOW;
        let notices = self
            .notices
            .iter()
            .filter(|n| n.counted() && !self.promises.iter().any(|p| p.notice_id == Some(n.id)))
            .map(|n| (&n.owner, &n.agent_id, n.created_at, n.importance));
        let promises = self
            .promises
            .iter()
            .map(|p| (&p.owner, &p.agent_id, p.created_at, p.importance));
        notices
            .chain(promises)
            .filter(|(o, a, created, _)| *o == owner && *a == agent_id && *created > since)
            .fold((0, 0), |(sent, important), (.., importance)| {
                (
                    sent + 1,
                    important + u64::from(importance == Importance::Important),
                )
            })
    }

    /// Ends waiting promise `id`, when `whose` is it, as `state` says.
    fn end(
        &mut self,
        id: Uuid,
        whose: impl Fn(&Promise) -> bool,
        state: PromiseState,
        outcome: &str,
        notice_id: Option<Uuid>,
        at: DateTime<Utc>,
    ) -> Option<Promise> {
        let p = self
            .promises
            .iter_mut()
            .find(|p| p.id == id && p.waiting() && whose(p))?;
        p.state = state;
        p.outcome = Some(outcome.to_string());
        p.notice_id = notice_id;
        p.lease_until = None;
        p.ended_at = Some(at);
        Some(p.clone())
    }
}

#[derive(Default)]
pub struct MemoryNotices(Mutex<Kept>);

impl MemoryNotices {
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl NoticeStore for MemoryNotices {
    async fn admit(&self, new: &NewNotice, limits: Limits) -> Result<Admitted> {
        let mut kept = self.kept();
        let key = (new.owner.clone(), new.agent_id.clone(), new.key.clone());
        if let Some((id, _)) = kept.keys.get(&key).filter(|(_, until)| *until > new.at) {
            return Ok(Admitted::Duplicate(*id));
        }
        let (sent, important) = kept.sent(&new.owner, &new.agent_id, new.at);
        let held = new.held_after(limits, sent, important);
        let notice = new.kept(held);
        if held.is_none_or(Held::keyed) {
            kept.keys.insert(key, (notice.id, new.at + new.holds));
        }
        kept.notices.push(notice.clone());
        Ok(Admitted::Taken(Box::new(notice)))
    }

    async fn record(&self, notice: &Notice) -> Result<()> {
        let mut kept = self.kept();
        if !kept.notices.iter().any(|n| n.id == notice.id) {
            kept.notices.push(notice.clone());
        }
        Ok(())
    }

    async fn placed(&self, id: Uuid, session_id: &str, message_id: &str) -> Result<()> {
        if let Some(n) = self.kept().notices.iter_mut().find(|n| n.id == id) {
            n.session_id = Some(session_id.to_string());
            n.message_id = Some(message_id.to_string());
        }
        Ok(())
    }

    async fn withdraw(&self, owner: &str, id: Uuid) -> Result<()> {
        let mut kept = self.kept();
        kept.notices.retain(|n| !(n.id == id && n.owner == owner));
        kept.keys
            .retain(|(o, _, _), (taken, _)| !(o == owner && *taken == id));
        Ok(())
    }

    async fn open_items(&self, owner: &str) -> Result<Vec<(Uuid, Uuid)>> {
        Ok(self
            .kept()
            .notices
            .iter()
            .filter(|n| n.owner == owner && matches!(n.state, State::Unseen | State::Seen))
            .filter_map(|n| n.item.map(|item| (n.id, item)))
            .collect())
    }

    async fn states(&self, owner: &str, ids: &[Uuid]) -> Result<Vec<Notice>> {
        Ok(self
            .kept()
            .notices
            .iter()
            .filter(|n| n.owner == owner && n.listed() && ids.contains(&n.id))
            .cloned()
            .collect())
    }

    async fn list(&self, owner: &str, filter: &Filter) -> Result<Vec<Notice>> {
        let mut theirs: Vec<Notice> = self
            .kept()
            .notices
            .iter()
            .filter(|n| n.owner == owner && filter.holds(n))
            .cloned()
            .collect();
        theirs.sort_by(|a, b| (b.created_at, b.id).cmp(&(a.created_at, a.id)));
        theirs.truncate(filter.limit);
        Ok(theirs)
    }

    async fn unseen(&self, owner: &str, agent: Option<&str>) -> Result<u64> {
        Ok(self
            .kept()
            .notices
            .iter()
            .filter(|n| n.owner == owner && agent.is_none_or(|a| n.agent_id == a) && n.unseen())
            .count() as u64)
    }

    async fn act(
        &self,
        owner: &str,
        id: Uuid,
        action: Action,
        on: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<(Notice, bool)>> {
        let mut kept = self.kept();
        let Some(notice) = kept
            .notices
            .iter_mut()
            .find(|n| n.id == id && n.owner == owner && n.listed())
        else {
            return Ok(None);
        };
        let moved = notice.state.after(action).map(|state| {
            notice.state = state;
            notice.acted_at = Some(at);
            notice.acted_on = on.map(str::to_string);
        });
        Ok(Some((notice.clone(), moved.is_some())))
    }

    async fn seen_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        let mut kept = self.kept();
        Ok(kept
            .notices
            .iter_mut()
            .filter(|n| {
                n.owner == owner
                    && agent.is_none_or(|a| a == n.agent_id)
                    && n.listed()
                    && n.state == State::Unseen
            })
            .map(|n| {
                n.state = State::Seen;
                n.acted_at = Some(at);
            })
            .count() as u64)
    }

    async fn remove(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .kept()
            .notices
            .iter_mut()
            .find(|n| n.id == id && n.owner == owner && n.listed())
            .map(|n| n.removed_at = Some(at))
            .is_some())
    }

    async fn remove_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        Ok(self
            .kept()
            .notices
            .iter_mut()
            .filter(|n| n.owner == owner && agent.is_none_or(|a| a == n.agent_id) && n.listed())
            .map(|n| n.removed_at = Some(at))
            .count() as u64)
    }

    async fn prefs(&self, owner: &str, agent_id: &str) -> Result<NoticePrefs> {
        Ok(self
            .kept()
            .prefs
            .get(&(owner.to_string(), agent_id.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn set_prefs(&self, owner: &str, agent_id: &str, prefs: &NoticePrefs) -> Result<()> {
        self.kept().prefs.insert(
            (owner.to_string(), agent_id.to_string()),
            prefs.clone().clamped(),
        );
        Ok(())
    }

    async fn prune(&self, now: DateTime<Utc>) -> Result<u64> {
        let mut kept = self.kept();
        let had = kept.notices.len();
        kept.notices.retain(|n| n.created_at >= now - KEPT);
        kept.keys.retain(|_, (_, until)| *until > now);
        kept.promises
            .retain(|p| p.ended_at.is_none_or(|ended| ended >= now - KEPT));
        Ok((had - kept.notices.len()) as u64)
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let kept = self.kept();
        let mut people: HashMap<String, u64> = HashMap::new();
        kept.notices
            .iter()
            .map(|n| &n.owner)
            .chain(kept.prefs.keys().map(|(owner, _)| owner))
            .chain(kept.promises.iter().map(|p| &p.owner))
            .for_each(|owner| *people.entry(owner.clone()).or_default() += 1);
        Ok(people.into_iter().collect())
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let kept = self.kept();
        Ok((kept.notices.iter().filter(|n| n.owner == owner).count()
            + kept.prefs.keys().filter(|(o, _)| o == owner).count()
            + kept.promises.iter().filter(|p| p.owner == owner).count()) as u64)
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<Vec<String>> {
        let mut kept = self.kept();
        kept.notices
            .iter_mut()
            .filter(|n| n.owner == from)
            .for_each(|n| n.owner = into.to_string());
        let moved: Vec<(Pair, NoticePrefs)> = kept
            .prefs
            .iter()
            .filter(|((owner, _), _)| owner == from)
            .map(|(k, p)| (k.clone(), p.clone()))
            .collect();
        for ((_, agent), prefs) in moved {
            kept.prefs.remove(&(from.to_string(), agent.clone()));
            kept.prefs.entry((into.to_string(), agent)).or_insert(prefs);
        }
        kept.keys.retain(|(owner, _, _), _| owner != from);
        let theirs: Vec<Promise> = kept
            .promises
            .iter()
            .filter(|p| p.owner == into && p.waiting())
            .cloned()
            .collect();
        let doubled: Vec<(Uuid, Option<String>)> = kept
            .promises
            .iter()
            .filter(|p| p.owner == from && p.waiting() && theirs.iter().any(|t| t.waits_alike(p)))
            .map(|p| (p.id, p.job_id.clone()))
            .collect();
        kept.promises
            .retain(|p| !doubled.iter().any(|(id, _)| *id == p.id));
        kept.promises
            .iter_mut()
            .filter(|p| p.owner == from)
            .for_each(|p| p.owner = into.to_string());
        Ok(doubled.into_iter().filter_map(|(_, job)| job).collect())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut kept = self.kept();
        kept.notices.retain(|n| n.owner != owner);
        kept.prefs.retain(|(o, _), _| o != owner);
        kept.keys.retain(|(o, _, _), _| o != owner);
        kept.promises.retain(|p| p.owner != owner);
        Ok(())
    }

    async fn make(&self, new: &NewPromise, most: usize, limits: Limits) -> Result<Made> {
        let mut kept = self.kept();
        let waiting = || {
            kept.promises
                .iter()
                .filter(|p| p.waiting() && p.owner == new.owner && p.agent_id == new.agent_id)
        };
        if let Some(same) = waiting().find(|p| p.same(new)) {
            return Ok(Made::Exists(Box::new(same.clone())));
        }
        if waiting().count() >= most {
            return Ok(Made::Full);
        }
        let (sent, important) = kept.sent(&new.owner, &new.agent_id, new.at);
        if limits.exceeded(new.importance, sent, important) {
            return Ok(Made::Limited);
        }
        let promise = new.promise();
        kept.promises.push(promise.clone());
        Ok(Made::New(Box::new(promise)))
    }

    async fn promise(&self, owner: &str, id: Uuid) -> Result<Option<Promise>> {
        Ok(self
            .kept()
            .promises
            .iter()
            .find(|p| p.id == id && p.owner == owner)
            .cloned())
    }

    async fn promises(
        &self,
        owner: &str,
        agent: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Promise>> {
        let mut theirs: Vec<Promise> = self
            .kept()
            .promises
            .iter()
            .filter(|p| p.owner == owner && agent.is_none_or(|a| a == p.agent_id))
            .cloned()
            .collect();
        theirs.sort_by_key(|p| {
            (
                !p.waiting(),
                std::cmp::Reverse(p.ended_at.unwrap_or(p.created_at)),
                p.id,
            )
        });
        theirs.truncate(limit);
        Ok(theirs)
    }

    async fn checked_by(&self, id: Uuid, job_id: &str) -> Result<()> {
        if let Some(p) = self.kept().promises.iter_mut().find(|p| p.id == id) {
            p.job_id = Some(job_id.to_string());
        }
        Ok(())
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Promise>> {
        let mut kept = self.kept();
        let mut due: Vec<&mut Promise> = kept
            .promises
            .iter_mut()
            .filter(|p| p.waiting() && p.next_at <= at && p.lease_until.is_none_or(|l| l <= at))
            .collect();
        due.sort_by_key(|p| p.next_at);
        Ok(due
            .into_iter()
            .take(limit)
            .map(|p| {
                p.lease_until = Some(at + lease);
                p.clone()
            })
            .collect())
    }

    async fn again(&self, id: Uuid, failures: i32, next_at: DateTime<Utc>) -> Result<()> {
        if let Some(p) = self
            .kept()
            .promises
            .iter_mut()
            .find(|p| p.id == id && p.waiting())
        {
            p.failures = failures;
            p.next_at = next_at;
            p.lease_until = None;
        }
        Ok(())
    }

    async fn end_promise(
        &self,
        id: Uuid,
        state: PromiseState,
        outcome: &str,
        notice_id: Option<Uuid>,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>> {
        Ok(self.kept().end(id, |_| true, state, outcome, notice_id, at))
    }

    async fn cancel_promise(
        &self,
        owner: &str,
        agent: Option<&str>,
        id: Uuid,
        outcome: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>> {
        Ok(self.kept().end(
            id,
            |p| p.owner == owner && agent.is_none_or(|a| a == p.agent_id),
            PromiseState::Cancelled,
            outcome,
            None,
            at,
        ))
    }
}
