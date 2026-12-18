//! Notifications in this process's memory, for a hub without Postgres: one
//! process, so its lock is every taker's.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_core::desk::Importance;

use super::{
    Action, Admitted, Filter, Held, Limits, NewNotice, Notice, NoticePrefs, NoticeStore, State,
    LIMIT_WINDOW,
};

type Pair = (String, String);

#[derive(Default)]
struct Kept {
    notices: Vec<Notice>,
    keys: HashMap<(String, String, String), (Uuid, DateTime<Utc>)>,
    prefs: HashMap<Pair, NoticePrefs>,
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
        let since = new.at - LIMIT_WINDOW;
        let (sent, important) = kept
            .notices
            .iter()
            .filter(|n| {
                n.owner == new.owner
                    && n.agent_id == new.agent_id
                    && n.created_at > since
                    && n.counted()
            })
            .fold((0, 0), |(sent, important), n| {
                (
                    sent + 1,
                    important + u64::from(n.importance == Importance::Important),
                )
            });
        let held = new.held.or_else(|| {
            limits
                .exceeded(new.importance, sent, important)
                .then_some(Held::Limited)
        });
        let notice = Notice {
            id: Uuid::new_v4(),
            owner: new.owner.clone(),
            agent_id: new.agent_id.clone(),
            title: new.title.clone(),
            body: new.body.clone(),
            open: new.open.clone(),
            importance: new.importance,
            held,
            state: State::Unseen,
            acted_at: None,
            acted_on: None,
            session_id: None,
            message_id: None,
            created_at: new.at,
        };
        kept.keys.insert(key, (notice.id, new.at + new.holds));
        kept.notices.push(notice.clone());
        Ok(Admitted::Taken(Box::new(notice)))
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

    async fn states(&self, owner: &str, ids: &[Uuid]) -> Result<Vec<Notice>> {
        Ok(self
            .kept()
            .notices
            .iter()
            .filter(|n| n.owner == owner && ids.contains(&n.id))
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
            .find(|n| n.id == id && n.owner == owner)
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
                    && n.state == State::Unseen
            })
            .map(|n| {
                n.state = State::Seen;
                n.acted_at = Some(at);
            })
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

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut kept = self.kept();
        let had = kept.notices.len();
        kept.notices.retain(|n| n.created_at >= before);
        kept.keys.retain(|_, (_, until)| *until > before);
        Ok((had - kept.notices.len()) as u64)
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let kept = self.kept();
        let mut people: HashMap<String, u64> = HashMap::new();
        kept.notices
            .iter()
            .map(|n| &n.owner)
            .chain(kept.prefs.keys().map(|(owner, _)| owner))
            .for_each(|owner| *people.entry(owner.clone()).or_default() += 1);
        Ok(people.into_iter().collect())
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let kept = self.kept();
        Ok((kept.notices.iter().filter(|n| n.owner == owner).count()
            + kept.prefs.keys().filter(|(o, _)| o == owner).count()) as u64)
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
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
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut kept = self.kept();
        kept.notices.retain(|n| n.owner != owner);
        kept.prefs.retain(|(o, _), _| o != owner);
        kept.keys.retain(|(o, _, _), _| o != owner);
        Ok(())
    }
}
