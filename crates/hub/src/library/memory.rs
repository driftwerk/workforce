//! The Library in this process's memory, for a hub without Postgres.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::Value;
use uuid::Uuid;

use super::builtin::EDITION;
use super::dashboard::Follow;
use super::feed::{self, Refresh};
use super::frame::fingerprint;
use super::{
    free_name, ops, ActionLog, Call, Clash, Dashboard, Draft, Due, Entry, Filter, Kind,
    LibraryStore, Placed, Plan, Refused, Renew, Settled, Snapshot, Version,
};
use crate::identity_lifecycle::OwnedRows;

#[derive(Debug, Clone)]
struct Row {
    snapshot: Snapshot,
    lease_until: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct Kept {
    entries: Vec<Entry>,
    versions: HashMap<(Uuid, i32), Version>,
    snapshots: HashMap<Uuid, Row>,
    watches: HashMap<(Uuid, String), DateTime<Utc>>,
    actions: Vec<(ActionLog, Option<DateTime<Utc>>)>,
    dashboards: Vec<Dashboard>,
    /// Whoever was ever kept a dashboard, as they stand with the built-in
    /// ones.
    started: HashMap<String, Started>,
    /// The Overviews the hub gave, the only dashboards renewed.
    given: HashSet<Uuid>,
}

#[derive(Debug, Clone, Copy)]
struct Started {
    edition: i32,
    given: bool,
}

impl Started {
    const NEW: Self = Self {
        edition: EDITION,
        given: false,
    };

    fn with(self, other: Self) -> Self {
        Self {
            edition: self.edition.max(other.edition),
            given: self.given || other.given,
        }
    }
}

impl Kept {
    fn taken(&self, owner: &str, kind: Kind, name: &str, other_than: Option<Uuid>) -> bool {
        self.entries.iter().any(|e| {
            e.owner == owner
                && e.kind == kind
                && e.name.to_lowercase() == name.to_lowercase()
                && Some(e.id) != other_than
        })
    }

    fn due_again(&mut self, entry: &Entry, at: DateTime<Utc>) {
        if entry.kind != Kind::Feed {
            return;
        }
        let row = self.snapshots.entry(entry.id).or_insert_with(|| Row {
            snapshot: Snapshot {
                feed: entry.id,
                version: entry.live(),
                frame: None,
                fingerprint: None,
                error: None,
                needs_grant: None,
                failures: 0,
                sealed_scopes: Vec::new(),
                fetched_at: None,
                next_at: at,
            },
            lease_until: None,
        });
        let moved = row.snapshot.version != entry.live();
        if moved || row.snapshot.fetched_at.is_none() {
            row.snapshot.version = entry.live();
            row.snapshot.next_at = at;
            row.snapshot.failures = 0;
            if moved {
                row.lease_until = None;
            }
        }
    }

    fn live_spec(&self, id: Uuid, follow: Follow) -> Option<(&Entry, &Value)> {
        let entry = self.entries.iter().find(|e| e.id == id)?;
        let version = match follow {
            Follow::Published => entry.live(),
            Follow::Version(v) => v,
        };
        Some((entry, &self.versions.get(&(id, version))?.spec))
    }

    /// The feeds on a schedule that a dashboard here shows, and those they
    /// read through.
    fn placed(&self) -> Vec<Uuid> {
        let shown: Vec<Uuid> = self
            .dashboards
            .iter()
            .flat_map(|d| {
                d.placements
                    .iter()
                    .filter(|p| p.here())
                    .filter_map(move |p| self.live_spec(p.item, p.follow))
                    .filter(move |(e, _)| e.kind != Kind::Feed && e.readable_by(&d.owner))
                    .flat_map(|(e, spec)| ops::reads(e.kind, spec))
            })
            .collect();
        let all = (0..feed::MAX_DEPTH).fold(shown, |mut all, _| {
            let next: Vec<Uuid> = all
                .iter()
                .filter_map(|id| self.live_spec(*id, Follow::Published))
                .flat_map(|(_, spec)| feed::inputs_of(spec))
                .filter(|id| !all.contains(id))
                .collect();
            all.extend(next);
            all.sort();
            all.dedup();
            all
        });
        all.into_iter()
            .filter(|id| {
                self.live_spec(*id, Follow::Published)
                    .and_then(|(_, spec)| feed::parse(spec).ok())
                    .is_some_and(|spec| matches!(spec.refresh, Refresh::Every { .. }))
            })
            .collect()
    }

    fn save_dashboard(
        &mut self,
        owner: &str,
        at_revision: Option<(Uuid, i32)>,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Dashboard, Clash> {
        let was = match at_revision {
            None => None,
            Some((id, revision)) => {
                match self
                    .dashboards
                    .iter()
                    .find(|d| d.id == id && d.owner == owner)
                {
                    None => return Err(Clash::Missing),
                    Some(d) if d.revision != revision => {
                        return Err(Clash::Stale(Box::new(d.clone())))
                    }
                    Some(d) => Some(d.clone()),
                }
            }
        };
        let id = was.as_ref().map(|d| d.id);
        if self.dashboards.iter().any(|d| {
            d.owner == owner
                && d.name.to_lowercase() == plan.name.to_lowercase()
                && Some(d.id) != id
        }) {
            return Err(Clash::NameTaken(plan.name.clone()));
        }
        let saved = Dashboard {
            id: id.unwrap_or_else(Uuid::new_v4),
            owner: owner.to_string(),
            name: plan.name.clone(),
            areas: plan.areas.clone(),
            placements: plan.placements.clone(),
            theme: plan.theme.clone(),
            revision: was.as_ref().map_or(1, |d| d.revision + 1),
            created_at: was.as_ref().map_or(at, |d| d.created_at),
            updated_at: at,
        };
        self.dashboards.retain(|d| d.id != saved.id);
        self.dashboards.push(saved.clone());
        self.started
            .entry(owner.to_string())
            .or_insert(Started::NEW);
        Ok(saved)
    }

    fn forget_gone(&mut self) {
        let dashboards = &self.dashboards;
        self.given
            .retain(|id| dashboards.iter().any(|d| d.id == *id));
    }

    fn remove(&mut self, ids: &[Uuid]) {
        self.entries.retain(|e| !ids.contains(&e.id));
        self.versions.retain(|(id, _), _| !ids.contains(id));
        self.snapshots.retain(|id, _| !ids.contains(id));
        self.watches.retain(|(id, _), _| !ids.contains(id));
        self.actions.retain(|(log, _)| !ids.contains(&log.app));
    }
}

#[derive(Default)]
pub struct MemoryLibrary(Mutex<Kept>);

impl MemoryLibrary {
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl LibraryStore for MemoryLibrary {
    async fn save(&self, draft: &Draft, at: DateTime<Utc>) -> Result<Result<Entry, Refused>> {
        let mut kept = self.kept();
        if kept.taken(&draft.owner, draft.kind, &draft.name, draft.id) {
            return Ok(Err(Refused::NameTaken(draft.name.clone())));
        }
        let entry = match draft.id {
            None => Entry {
                id: Uuid::new_v4(),
                owner: draft.owner.clone(),
                kind: draft.kind,
                name: draft.name.clone(),
                description: draft.description.clone(),
                shared: draft.shared,
                agent: draft.agent.clone(),
                head: 1,
                published: None,
                created_at: at,
                updated_at: at,
            },
            Some(id) => {
                let Some(was) = kept
                    .entries
                    .iter()
                    .find(|e| e.id == id && e.owner == draft.owner && e.kind == draft.kind)
                else {
                    return Ok(Err(Refused::Missing));
                };
                Entry {
                    name: draft.name.clone(),
                    description: draft.description.clone(),
                    shared: draft.shared,
                    agent: draft.agent.clone(),
                    head: was.head + 1,
                    updated_at: at,
                    ..was.clone()
                }
            }
        };
        kept.entries.retain(|e| e.id != entry.id);
        kept.entries.push(entry.clone());
        kept.versions.insert(
            (entry.id, entry.head),
            Version {
                entry: entry.id,
                version: entry.head,
                spec: draft.spec.clone(),
                note: draft.note.clone(),
                agent: draft.agent.clone(),
                made_at: at,
            },
        );
        kept.due_again(&entry, at);
        Ok(Ok(entry))
    }

    async fn entry(&self, id: Uuid) -> Result<Option<Entry>> {
        Ok(self.kept().entries.iter().find(|e| e.id == id).cloned())
    }

    async fn live(&self, ids: &[Uuid]) -> Result<Vec<(Entry, Value)>> {
        let kept = self.kept();
        Ok(kept
            .entries
            .iter()
            .filter(|e| ids.contains(&e.id))
            .filter_map(|e| {
                kept.versions
                    .get(&(e.id, e.live()))
                    .map(|v| (e.clone(), v.spec.clone()))
            })
            .collect())
    }

    async fn version(&self, id: Uuid, version: i32) -> Result<Option<Version>> {
        Ok(self.kept().versions.get(&(id, version)).cloned())
    }

    async fn list(&self, reader: &str, filter: &Filter, limit: usize) -> Result<Vec<Entry>> {
        let kept = self.kept();
        let mut found: Vec<Entry> = kept
            .entries
            .iter()
            .filter(|e| e.readable_by(reader))
            .filter(|e| {
                kept.versions
                    .get(&(e.id, e.live()))
                    .is_some_and(|v| filter.holds(e, &v.spec))
            })
            .cloned()
            .collect();
        found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
        found.truncate(limit);
        Ok(found)
    }

    async fn publish(
        &self,
        owner: &str,
        id: Uuid,
        version: Option<i32>,
        at: DateTime<Utc>,
    ) -> Result<Option<Entry>> {
        let mut kept = self.kept();
        let Some(entry) = kept
            .entries
            .iter_mut()
            .find(|e| e.id == id && e.owner == owner)
        else {
            return Ok(None);
        };
        if version.is_some_and(|v| v < 1 || v > entry.head) {
            return Ok(None);
        }
        entry.published = version;
        entry.updated_at = at;
        let entry = entry.clone();
        kept.due_again(&entry, at);
        Ok(Some(entry))
    }

    async fn delete(&self, owner: &str, id: Uuid, _at: DateTime<Utc>) -> Result<bool> {
        let mut kept = self.kept();
        let there = kept.entries.iter().any(|e| e.id == id && e.owner == owner);
        if there {
            kept.remove(&[id]);
        }
        Ok(there)
    }

    async fn snapshots(&self, feeds: &[Uuid]) -> Result<Vec<Snapshot>> {
        let kept = self.kept();
        Ok(feeds
            .iter()
            .filter_map(|id| kept.snapshots.get(id).map(|r| r.snapshot.clone()))
            .collect())
    }

    async fn watch(&self, feeds: &[Uuid], person: &str, until: DateTime<Utc>) -> Result<()> {
        let mut kept = self.kept();
        let live: Vec<Uuid> = feeds
            .iter()
            .copied()
            .filter(|id| kept.entries.iter().any(|e| e.id == *id))
            .collect();
        for id in live {
            let was = kept
                .watches
                .entry((id, person.to_string()))
                .or_insert(until);
            *was = (*was).max(until);
        }
        Ok(())
    }

    async fn watchers(&self, feed: Uuid, at: DateTime<Utc>) -> Result<Vec<String>> {
        let mut people: Vec<String> = self
            .kept()
            .watches
            .iter()
            .filter(|((id, _), until)| *id == feed && **until > at)
            .map(|((_, person), _)| person.clone())
            .collect();
        people.sort();
        Ok(people)
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Due>> {
        let mut kept = self.kept();
        let placed = kept.placed();
        let watched = |kept: &Kept, id: Uuid| {
            placed.contains(&id)
                || kept
                    .watches
                    .iter()
                    .any(|((feed, _), until)| *feed == id && *until > at)
        };
        let fetched = |kept: &Kept, id: Uuid| {
            kept.entries
                .iter()
                .find(|e| e.id == id)
                .and_then(|e| kept.versions.get(&(id, e.live())))
                .is_some_and(|v| feed::linked(&v.spec).is_none())
        };
        let mut due: Vec<(DateTime<Utc>, Uuid)> = kept
            .snapshots
            .values()
            .filter(|r| r.snapshot.next_at <= at && r.lease_until.is_none_or(|l| l <= at))
            .filter(|r| watched(&kept, r.snapshot.feed) && fetched(&kept, r.snapshot.feed))
            .map(|r| (r.snapshot.next_at, r.snapshot.feed))
            .collect();
        due.sort();
        let taken: Vec<Due> = due
            .into_iter()
            .take(limit)
            .filter_map(|(_, id)| {
                let entry = kept.entries.iter().find(|e| e.id == id)?.clone();
                let spec = kept.versions.get(&(id, entry.live()))?.spec.clone();
                let failures = kept.snapshots.get(&id)?.snapshot.failures;
                Some(Due {
                    entry,
                    spec,
                    failures,
                })
            })
            .collect();
        for due in &taken {
            if let Some(row) = kept.snapshots.get_mut(&due.entry.id) {
                row.lease_until = Some(at + lease);
            }
        }
        Ok(taken)
    }

    async fn settle(&self, feed: Uuid, version: i32, settled: &Settled) -> Result<bool> {
        let mut kept = self.kept();
        let Some(row) = kept
            .snapshots
            .get_mut(&feed)
            .filter(|r| r.snapshot.version == version)
        else {
            return Ok(false);
        };
        row.lease_until = None;
        let snapshot = &mut row.snapshot;
        Ok(match settled {
            Settled::Fetched {
                frame,
                sealed_scopes,
                fetched_at,
                next_at,
            } => {
                let print = fingerprint(frame);
                let changed = snapshot.fingerprint.as_deref() != Some(print.as_str())
                    || snapshot.error.is_some();
                snapshot.frame = Some(frame.clone());
                snapshot.fingerprint = Some(print);
                snapshot.error = None;
                snapshot.needs_grant = None;
                snapshot.failures = 0;
                snapshot.sealed_scopes.clone_from(sealed_scopes);
                snapshot.fetched_at = Some(*fetched_at);
                snapshot.next_at = *next_at;
                changed
            }
            Settled::Failed { error, next_at, .. } | Settled::Waiting { error, next_at } => {
                let needs_grant = settled.needs_grant().map(str::to_string);
                let changed = snapshot.error.as_deref() != Some(error.as_str())
                    || snapshot.needs_grant != needs_grant;
                snapshot.error = Some(error.clone());
                snapshot.needs_grant = needs_grant;
                snapshot.failures += i32::from(matches!(settled, Settled::Failed { .. }));
                snapshot.next_at = *next_at;
                changed
            }
        })
    }

    async fn due_now(&self, feeds: &[Uuid], at: DateTime<Utc>) -> Result<()> {
        self.kept()
            .snapshots
            .iter_mut()
            .filter(|(id, _)| feeds.contains(id))
            .for_each(|(_, row)| row.snapshot.next_at = row.snapshot.next_at.min(at));
        Ok(())
    }

    async fn log_action(&self, log: &ActionLog) -> Result<()> {
        self.kept().actions.push((log.clone(), None));
        Ok(())
    }

    async fn claim_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<ActionLog>> {
        let mut kept = self.kept();
        Ok(kept
            .actions
            .iter_mut()
            .find(|(log, undone)| {
                log.id == id
                    && log.owner == owner
                    && undone.is_none()
                    && log.done_at > since
                    && !log.undo.is_empty()
            })
            .map(|(log, undone)| {
                *undone = Some(at);
                log.clone()
            }))
    }

    async fn undo_left(&self, id: Uuid, left: &[Call]) -> Result<()> {
        if left.is_empty() {
            return Ok(());
        }
        let mut kept = self.kept();
        if let Some((log, undone)) = kept.actions.iter_mut().find(|(log, _)| log.id == id) {
            log.undo = left.to_vec();
            *undone = None;
        }
        Ok(())
    }

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut kept = self.kept();
        let was = kept.watches.len() + kept.actions.len();
        kept.watches.retain(|_, until| *until >= before);
        kept.actions.retain(|(log, _)| log.done_at >= before);
        Ok(u64::try_from(was - kept.watches.len() - kept.actions.len()).unwrap_or(u64::MAX))
    }

    async fn granted(&self, skill: &str, owner: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        let mut kept = self.kept();
        let Kept {
            entries, snapshots, ..
        } = &mut *kept;
        let waiting = snapshots.values_mut().filter(|row| {
            row.snapshot.needs_grant.as_deref() == Some(skill)
                && entries.iter().any(|e| {
                    e.id == row.snapshot.feed && owner.is_none_or(|owner| e.owner == owner)
                })
        });
        Ok(waiting.fold(0, |made, row| {
            row.snapshot.next_at = at;
            row.snapshot.failures = 0;
            made + 1
        }))
    }

    async fn dashboards(&self, owner: &str) -> Result<Vec<Dashboard>> {
        let mut theirs: Vec<Dashboard> = self
            .kept()
            .dashboards
            .iter()
            .filter(|d| d.owner == owner)
            .cloned()
            .collect();
        theirs.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.id.cmp(&b.id))
        });
        Ok(theirs)
    }

    async fn dashboard(&self, owner: &str, id: Uuid) -> Result<Option<Dashboard>> {
        Ok(self
            .kept()
            .dashboards
            .iter()
            .find(|d| d.id == id && d.owner == owner)
            .cloned())
    }

    async fn save_dashboard(
        &self,
        owner: &str,
        at_revision: Option<(Uuid, i32)>,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Result<Dashboard, Clash>> {
        Ok(self.kept().save_dashboard(owner, at_revision, plan, at))
    }

    async fn start_dashboards(
        &self,
        owner: &str,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        let mut kept = self.kept();
        if kept.started.get(owner).is_some_and(|s| s.given) {
            return Ok(None);
        }
        let started = kept.save_dashboard(owner, None, plan, at).ok();
        kept.given.extend(started.iter().map(|d| d.id));
        let had = kept.started.get(owner).copied().unwrap_or(Started::NEW);
        kept.started.insert(
            owner.to_string(),
            had.with(Started {
                edition: EDITION,
                given: true,
            }),
        );
        Ok(started)
    }

    async fn renew_dashboards(
        &self,
        owner: &str,
        edition: i32,
        renew: Renew,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        let mut kept = self.kept();
        let Some(had) = kept
            .started
            .get(owner)
            .map(|s| s.edition)
            .filter(|had| *had < edition)
        else {
            return Ok(None);
        };
        let theirs: Vec<Dashboard> = kept
            .dashboards
            .iter()
            .filter(|d| d.owner == owner && kept.given.contains(&d.id))
            .cloned()
            .collect();
        let renewed = renew(&theirs, had).and_then(|r| {
            kept.save_dashboard(owner, Some((r.id, r.revision)), &r.plan, at)
                .ok()
        });
        if let Some(s) = kept.started.get_mut(owner) {
            s.edition = edition;
        }
        Ok(renewed)
    }

    async fn delete_dashboard(&self, owner: &str, id: Uuid) -> Result<bool> {
        let mut kept = self.kept();
        let was = kept.dashboards.len();
        kept.dashboards
            .retain(|d| !(d.id == id && d.owner == owner));
        kept.forget_gone();
        Ok(kept.dashboards.len() < was)
    }

    async fn placing(&self, items: &[Uuid]) -> Result<Vec<Placed>> {
        Ok(self
            .kept()
            .dashboards
            .iter()
            .flat_map(|d| {
                d.placements
                    .iter()
                    .filter(|p| p.here() && items.contains(&p.item))
                    .map(|p| Placed {
                        item: p.item,
                        dashboard: d.id,
                        owner: d.owner.clone(),
                        name: d.name.clone(),
                    })
            })
            .collect())
    }
}

#[async_trait]
impl OwnedRows for MemoryLibrary {
    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let kept = self.kept();
        let mut held: HashMap<String, u64> = HashMap::new();
        kept.entries
            .iter()
            .map(|e| &e.owner)
            .chain(kept.watches.keys().map(|(_, person)| person))
            .chain(kept.actions.iter().map(|(log, _)| &log.owner))
            .chain(kept.dashboards.iter().map(|d| &d.owner))
            .for_each(|person| *held.entry(person.clone()).or_default() += 1);
        let mut people: Vec<(String, u64)> = held.into_iter().collect();
        people.sort();
        Ok(people)
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let kept = self.kept();
        let entries = kept.entries.iter().filter(|e| e.owner == owner).count();
        let watches = kept.watches.keys().filter(|(_, p)| p == owner).count();
        let actions = kept
            .actions
            .iter()
            .filter(|(log, _)| log.owner == owner)
            .count();
        let dashboards = kept.dashboards.iter().filter(|d| d.owner == owner).count();
        Ok(u64::try_from(entries + watches + actions + dashboards).unwrap_or(u64::MAX))
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut kept = self.kept();
        let moving: Vec<Uuid> = kept
            .entries
            .iter()
            .filter(|e| e.owner == from)
            .map(|e| e.id)
            .collect();
        for id in moving {
            let Some(at) = kept.entries.iter().position(|e| e.id == id) else {
                continue;
            };
            let kind = kept.entries[at].kind;
            let taken: Vec<String> = kept
                .entries
                .iter()
                .filter(|e| e.owner == into && e.kind == kind)
                .map(|e| e.name.clone())
                .collect();
            let entry = &mut kept.entries[at];
            entry.name = free_name(&entry.name, &taken);
            entry.owner = into.to_string();
        }
        let watches: Vec<((Uuid, String), DateTime<Utc>)> = kept
            .watches
            .iter()
            .filter(|((_, p), _)| p == from)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for ((feed, _), until) in watches {
            kept.watches.remove(&(feed, from.to_string()));
            let was = kept
                .watches
                .entry((feed, into.to_string()))
                .or_insert(until);
            *was = (*was).max(until);
        }
        kept.actions
            .iter_mut()
            .filter(|(log, _)| log.owner == from)
            .for_each(|(log, _)| log.owner = into.to_string());
        let moving: Vec<Uuid> = kept
            .dashboards
            .iter()
            .filter(|d| d.owner == from)
            .map(|d| d.id)
            .collect();
        for id in moving {
            let taken: Vec<String> = kept
                .dashboards
                .iter()
                .filter(|d| d.owner == into)
                .map(|d| d.name.clone())
                .collect();
            if let Some(d) = kept.dashboards.iter_mut().find(|d| d.id == id) {
                d.name = free_name(&d.name, &taken);
                d.owner = into.to_string();
            }
        }
        if let Some(had) = kept.started.remove(from) {
            let merged = kept
                .started
                .get(into)
                .map_or(had, |theirs| had.with(*theirs));
            kept.started.insert(into.to_string(), merged);
        }
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut kept = self.kept();
        let theirs: Vec<Uuid> = kept
            .entries
            .iter()
            .filter(|e| e.owner == owner)
            .map(|e| e.id)
            .collect();
        kept.remove(&theirs);
        kept.watches.retain(|(_, p), _| p != owner);
        kept.actions.retain(|(log, _)| log.owner != owner);
        kept.dashboards.retain(|d| d.owner != owner);
        kept.forget_gone();
        kept.started.remove(owner);
        Ok(())
    }
}
