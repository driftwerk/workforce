//! Calendars in this process's memory, for a hub without Postgres.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeDelta, Utc};
use eyre::Result;
use uuid::Uuid;

use super::acts::{Acted, Ended, State};
use super::when::When;
use super::{
    Calendar, CalendarStore, Change, Due, Item, Kept, Mirrored, NewCalendar, OwnedRows, Refused,
    SavedView, Settled, Snapshot, Source, Synced, Write,
};

#[derive(Debug, Clone)]
struct Fetching {
    snapshot: Snapshot,
    lease_until: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct Held {
    calendars: Vec<Calendar>,
    events: Vec<Kept>,
    views: Vec<SavedView>,
    links: HashMap<Uuid, Fetching>,
    acts: Vec<Acted>,
    items: HashMap<Uuid, Vec<Item>>,
    mirrored: HashMap<Uuid, (Synced, Vec<Mirrored>)>,
}

impl Held {
    fn mine(&self, owner: &str, id: Uuid) -> Option<&Calendar> {
        self.calendars
            .iter()
            .find(|c| c.id == id && c.owner == owner)
    }

    fn same_source(&self, owner: &str, source: &Source) -> Option<&Calendar> {
        (*source != Source::Desk)
            .then(|| {
                self.calendars
                    .iter()
                    .find(|c| c.owner == owner && c.source == *source)
            })
            .flatten()
    }

    fn drop_calendars(&mut self, ids: &[Uuid]) {
        let series: Vec<Uuid> = self
            .events
            .iter()
            .filter(|e| ids.contains(&e.calendar))
            .map(|e| e.id)
            .collect();
        self.events
            .retain(|e| !series.contains(&e.id) && !e.series.is_some_and(|s| series.contains(&s)));
        self.links.retain(|id, _| !ids.contains(id));
        self.acts.retain(|a| !ids.contains(&a.calendar()));
        self.items.retain(|id, _| !ids.contains(id));
        self.mirrored.retain(|id, _| !ids.contains(id));
        self.calendars.retain(|c| !ids.contains(&c.id));
        for view in &mut self.views {
            view.calendars.retain(|c| !ids.contains(c));
        }
    }
}

/// Whether `when` may fall within `[from, to)`, a day either side, or it
/// starts a series before `to`.
pub(super) fn may_fall(kept: &Kept, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    let (start, end) = match kept.when {
        When::Timed { start, end, .. } => (start, end),
        When::AllDay { .. } => kept.when.span(super::when::Zone::UTC),
    };
    let day = Duration::days(1);
    match kept.rrule {
        Some(_) => start < to + day,
        None => start < to + day && end > from - day,
    }
}

#[derive(Default)]
pub struct MemoryCalendars(Mutex<Held>);

impl MemoryCalendars {
    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl CalendarStore for MemoryCalendars {
    async fn calendars(&self, owner: &str) -> Result<Vec<Calendar>> {
        let mut found: Vec<Calendar> = self
            .held()
            .calendars
            .iter()
            .filter(|c| c.owner == owner)
            .cloned()
            .collect();
        found.sort_by_key(|c| (c.position, c.created_at));
        Ok(found)
    }

    async fn add(&self, new: &NewCalendar, at: DateTime<Utc>) -> Result<Result<Calendar, Refused>> {
        let mut held = self.held();
        if let Some(was) = held.same_source(&new.owner, &new.source) {
            return Ok(Err(Refused::Already(was.name.clone())));
        }
        let position = held
            .calendars
            .iter()
            .filter(|c| c.owner == new.owner)
            .map(|c| c.position + 1)
            .max()
            .unwrap_or(0);
        let calendar = Calendar {
            id: Uuid::new_v4(),
            owner: new.owner.clone(),
            source: new.source.clone(),
            name: new.name.clone(),
            colour: new.colour,
            shown: true,
            writable: new.writable,
            agent: new.agent.clone(),
            position,
            created_at: at,
            updated_at: at,
        };
        if calendar.source.fetched() {
            held.links.insert(
                calendar.id,
                Fetching {
                    snapshot: Snapshot {
                        calendar: calendar.id,
                        events: None,
                        error: None,
                        failures: 0,
                        fetched_at: None,
                        next_at: at,
                        etag: None,
                        modified: None,
                    },
                    lease_until: None,
                },
            );
        }
        held.calendars.push(calendar.clone());
        Ok(Ok(calendar))
    }

    async fn change(
        &self,
        owner: &str,
        id: Uuid,
        change: &Change,
        at: DateTime<Utc>,
    ) -> Result<Option<Calendar>> {
        let mut held = self.held();
        Ok(held
            .calendars
            .iter_mut()
            .find(|c| c.id == id && c.owner == owner)
            .map(|c| {
                if let Some(name) = &change.name {
                    c.name.clone_from(name);
                }
                if let Some(colour) = change.colour {
                    c.colour = colour;
                }
                if let Some(shown) = change.shown {
                    c.shown = shown;
                }
                if let Some(agent) = &change.agent {
                    c.agent.clone_from(agent);
                }
                c.updated_at = at;
                c.clone()
            }))
    }

    async fn remove(&self, owner: &str, id: Uuid) -> Result<bool> {
        let mut held = self.held();
        let there = held.mine(owner, id).is_some();
        if there {
            held.drop_calendars(&[id]);
        }
        Ok(there)
    }

    async fn events(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Kept>> {
        let held = self.held();
        let masters: Vec<Kept> = held
            .events
            .iter()
            .filter(|e| e.series.is_none() && calendars.contains(&e.calendar))
            .filter(|e| {
                may_fall(e, from, to)
                    || held
                        .events
                        .iter()
                        .any(|o| o.series == Some(e.id) && may_fall(o, from, to))
            })
            .cloned()
            .collect();
        let changed = held
            .events
            .iter()
            .filter(|e| e.series.is_some_and(|s| masters.iter().any(|m| m.id == s)))
            .cloned()
            .collect::<Vec<_>>();
        Ok(masters.into_iter().chain(changed).collect())
    }

    async fn series(&self, calendar: Uuid, id: Uuid) -> Result<Vec<Kept>> {
        Ok(self
            .held()
            .events
            .iter()
            .filter(|e| e.calendar == calendar && (e.id == id || e.series == Some(id)))
            .cloned()
            .collect())
    }

    async fn apply(
        &self,
        owner: &str,
        calendar: Uuid,
        writes: &[Write],
        at: DateTime<Utc>,
    ) -> Result<Result<Vec<Kept>, Refused>> {
        let mut held = self.held();
        if !held
            .mine(owner, calendar)
            .is_some_and(|c| c.source == Source::Desk)
        {
            return Ok(Err(Refused::Missing));
        }
        let mut events = held.events.clone();
        let mut kept = Vec::new();
        let ours = |e: &Kept| e.calendar == calendar;
        for write in writes {
            match write {
                Write::Insert(new) => {
                    let new = Kept {
                        calendar,
                        revision: 1,
                        ..new.clone()
                    };
                    events.push(new.clone());
                    kept.push(new);
                }
                Write::Update(new) => {
                    let Some(was) = events.iter_mut().find(|e| e.id == new.id && ours(e)) else {
                        return Ok(Err(Refused::Missing));
                    };
                    if was.revision != new.revision {
                        return Ok(Err(Refused::Changed));
                    }
                    *was = Kept {
                        calendar,
                        revision: new.revision + 1,
                        ..new.clone()
                    };
                    kept.push(was.clone());
                }
                Write::Delete(id) => {
                    if !events.iter().any(|e| e.id == *id && ours(e)) {
                        return Ok(Err(Refused::Missing));
                    }
                    events.retain(|e| e.id != *id && e.series != Some(*id));
                }
                Write::Check { id, revision } => {
                    match events.iter().find(|e| e.id == *id && ours(e)) {
                        None => return Ok(Err(Refused::Missing)),
                        Some(e) if e.revision != *revision => return Ok(Err(Refused::Changed)),
                        Some(_) => {}
                    }
                }
                Write::Skip { series, key } => {
                    let Some(was) = events.iter_mut().find(|e| e.id == *series && ours(e)) else {
                        return Ok(Err(Refused::Missing));
                    };
                    if !was.skipped.contains(key) {
                        was.skipped.push(*key);
                    }
                    was.revision += 1;
                    events.retain(|e| !(e.series == Some(*series) && e.occurrence == Some(*key)));
                }
            }
        }
        held.events = events;
        if let Some(c) = held.calendars.iter_mut().find(|c| c.id == calendar) {
            c.updated_at = at;
        }
        Ok(Ok(kept))
    }

    async fn views(&self, owner: &str) -> Result<Vec<SavedView>> {
        let mut found: Vec<SavedView> = self
            .held()
            .views
            .iter()
            .filter(|v| v.owner == owner)
            .cloned()
            .collect();
        found.sort_by_key(|v| v.position);
        Ok(found)
    }

    async fn save_view(
        &self,
        owner: &str,
        id: Option<Uuid>,
        name: &str,
        calendars: &[Uuid],
        _at: DateTime<Utc>,
    ) -> Result<Result<SavedView, Refused>> {
        let mut held = self.held();
        if held.views.iter().any(|v| {
            v.owner == owner && v.name.to_lowercase() == name.to_lowercase() && Some(v.id) != id
        }) {
            return Ok(Err(Refused::NameTaken(name.to_string())));
        }
        let calendars: Vec<Uuid> = calendars
            .iter()
            .copied()
            .filter(|c| held.mine(owner, *c).is_some())
            .collect();
        match id {
            None => {
                let position = held
                    .views
                    .iter()
                    .filter(|v| v.owner == owner)
                    .map(|v| v.position + 1)
                    .max()
                    .unwrap_or(0);
                let view = SavedView {
                    id: Uuid::new_v4(),
                    owner: owner.to_string(),
                    name: name.to_string(),
                    calendars,
                    position,
                };
                held.views.push(view.clone());
                Ok(Ok(view))
            }
            Some(id) => Ok(held
                .views
                .iter_mut()
                .find(|v| v.id == id && v.owner == owner)
                .map(|v| {
                    v.name = name.to_string();
                    v.calendars = calendars;
                    v.clone()
                })
                .ok_or(Refused::Missing)),
        }
    }

    async fn remove_view(&self, owner: &str, id: Uuid) -> Result<bool> {
        let mut held = self.held();
        let before = held.views.len();
        held.views.retain(|v| !(v.id == id && v.owner == owner));
        Ok(held.views.len() < before)
    }

    async fn snapshots(&self, calendars: &[Uuid]) -> Result<Vec<Snapshot>> {
        Ok(calendars
            .iter()
            .filter_map(|id| self.held().links.get(id).map(|f| f.snapshot.clone()))
            .collect())
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Due>> {
        let mut held = self.held();
        let mut due: Vec<Uuid> = held
            .links
            .iter()
            .filter(|(_, f)| f.snapshot.next_at <= at && f.lease_until.is_none_or(|l| l <= at))
            .map(|(id, _)| *id)
            .collect();
        due.sort_by_key(|id| held.links[id].snapshot.next_at);
        due.truncate(limit);
        Ok(due
            .into_iter()
            .filter_map(|id| {
                let calendar = held.calendars.iter().find(|c| c.id == id)?.clone();
                let fetching = held.links.get_mut(&id)?;
                fetching.lease_until = Some(at + lease);
                Some(Due {
                    calendar,
                    failures: fetching.snapshot.failures,
                    etag: fetching.snapshot.etag.clone(),
                    modified: fetching.snapshot.modified.clone(),
                })
            })
            .collect())
    }

    async fn settle(&self, calendar: Uuid, settled: &Settled) -> Result<bool> {
        let mut held = self.held();
        let Held { links, items, .. } = &mut *held;
        let Some(fetching) = links.get_mut(&calendar) else {
            return Ok(false);
        };
        fetching.lease_until = None;
        let s = &mut fetching.snapshot;
        Ok(match settled {
            Settled::Fetched {
                events,
                note,
                etag,
                modified,
                items: given,
                at,
                next_at,
            } => {
                let changed = s.events.as_ref() != Some(events) || s.error != *note;
                if let Some(given) = given {
                    items.insert(calendar, given.clone());
                }
                s.events = Some(events.clone());
                s.error.clone_from(note);
                s.failures = 0;
                s.fetched_at = Some(*at);
                s.next_at = *next_at;
                s.etag.clone_from(etag);
                s.modified.clone_from(modified);
                changed
            }
            Settled::Unchanged { at, next_at } => {
                let changed = s.error.is_some();
                s.error = None;
                s.failures = 0;
                s.fetched_at = Some(*at);
                s.next_at = *next_at;
                changed
            }
            Settled::Failed { error, next_at } => {
                let changed = s.error.as_ref() != Some(error);
                s.error = Some(error.clone());
                s.failures += 1;
                s.next_at = *next_at;
                changed
            }
        })
    }

    async fn keep_act(&self, owner: &str, acted: &Acted) -> Result<bool> {
        let mut held = self.held();
        let mine = held.mine(owner, acted.calendar()).is_some();
        if mine {
            held.acts.retain(|a| a.id != acted.id);
            held.acts.push(acted.clone());
        }
        Ok(mine)
    }

    async fn act(&self, owner: &str, id: Uuid) -> Result<Option<Acted>> {
        let held = self.held();
        Ok(held
            .acts
            .iter()
            .find(|a| a.id == id && held.mine(owner, a.calendar()).is_some())
            .cloned())
    }

    async fn end_act(&self, id: Uuid, ended: &Ended, at: DateTime<Utc>) -> Result<bool> {
        let mut held = self.held();
        Ok(held
            .acts
            .iter_mut()
            .find(|a| a.id == id && a.state == State::Asking)
            .map(|a| {
                a.state = ended.state();
                a.inverse = ended.inverse().cloned();
                a.said = ended.said().map(str::to_string);
                a.done_at = Some(at);
            })
            .is_some())
    }

    async fn take_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        _at: DateTime<Utc>,
    ) -> Result<Option<Acted>> {
        let mut held = self.held();
        let mine: Vec<Uuid> = held
            .calendars
            .iter()
            .filter(|c| c.owner == owner)
            .map(|c| c.id)
            .collect();
        Ok(held
            .acts
            .iter_mut()
            .find(|a| {
                a.id == id
                    && mine.contains(&a.calendar())
                    && a.state == State::Done
                    && a.inverse.is_some()
                    && a.done_at.is_some_and(|d| d >= since)
            })
            .map(|a| {
                a.state = State::Undone;
                a.clone()
            }))
    }

    async fn untake_undo(&self, id: Uuid) -> Result<()> {
        self.held()
            .acts
            .iter_mut()
            .filter(|a| a.id == id && a.state == State::Undone)
            .for_each(|a| a.state = State::Done);
        Ok(())
    }

    async fn tidy_acts(
        &self,
        stale: DateTime<Utc>,
        said: &str,
        before: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let mut held = self.held();
        let lapsed: Vec<Uuid> = held
            .acts
            .iter_mut()
            .filter(|a| a.state == State::Asking && a.at < stale)
            .map(|a| {
                a.state = State::Failed;
                a.said = Some(said.to_string());
                a.calendar()
            })
            .collect();
        held.acts.retain(|a| a.at >= before);
        let mut owners: Vec<String> = held
            .calendars
            .iter()
            .filter(|c| lapsed.contains(&c.id))
            .map(|c| c.owner.clone())
            .collect();
        owners.sort();
        owners.dedup();
        Ok(owners)
    }

    async fn due_now(&self, calendar: Uuid, at: DateTime<Utc>) -> Result<()> {
        if let Some(f) = self.held().links.get_mut(&calendar) {
            f.snapshot.next_at = f.snapshot.next_at.min(at);
        }
        Ok(())
    }

    async fn items(&self, calendar: Uuid) -> Result<Vec<Item>> {
        Ok(self
            .held()
            .items
            .get(&calendar)
            .cloned()
            .unwrap_or_default())
    }

    async fn every(&self, kind: &str) -> Result<Vec<Calendar>> {
        Ok(self
            .held()
            .calendars
            .iter()
            .filter(|c| c.source.kind() == kind)
            .cloned()
            .collect())
    }

    async fn mirror(&self, synced: &Synced, events: &[Mirrored]) -> Result<bool> {
        let mut held = self.held();
        if !held.calendars.iter().any(|c| c.id == synced.calendar) {
            return Ok(false);
        }
        let mut events = events.to_vec();
        events.sort_by_key(Mirrored::key);
        events.dedup_by_key(|m| m.key());
        let changed = held
            .mirrored
            .get(&synced.calendar)
            .is_none_or(|(_, was)| *was != events);
        held.mirrored.insert(synced.calendar, (*synced, events));
        Ok(changed)
    }

    async fn mirrored(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, Mirrored)>> {
        let day = Duration::days(1);
        let held = self.held();
        Ok(calendars
            .iter()
            .filter_map(|id| held.mirrored.get(id).map(|(_, events)| (*id, events)))
            .flat_map(|(id, events)| {
                events
                    .iter()
                    .filter(|m| {
                        let (start, end) = m.event.when.span(super::when::Zone::UTC);
                        start < to + day && end > from - day
                    })
                    .map(move |m| (id, m.clone()))
            })
            .collect())
    }

    async fn mirrored_at(&self, calendar: Uuid, key: &str) -> Result<Option<Mirrored>> {
        Ok(self
            .held()
            .mirrored
            .get(&calendar)
            .and_then(|(_, events)| events.iter().find(|m| m.key() == key).cloned()))
    }

    async fn synced(&self, calendars: &[Uuid]) -> Result<Vec<Synced>> {
        let held = self.held();
        Ok(calendars
            .iter()
            .filter_map(|id| held.mirrored.get(id).map(|(s, _)| *s))
            .collect())
    }
}

#[async_trait]
impl OwnedRows for MemoryCalendars {
    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let held = self.held();
        let mut counts: HashMap<String, u64> = HashMap::new();
        for owner in held
            .calendars
            .iter()
            .map(|c| &c.owner)
            .chain(held.views.iter().map(|v| &v.owner))
        {
            *counts.entry(owner.clone()).or_default() += 1;
        }
        let mut people: Vec<(String, u64)> = counts.into_iter().collect();
        people.sort();
        Ok(people)
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let held = self.held();
        Ok((held.calendars.iter().filter(|c| c.owner == owner).count()
            + held.views.iter().filter(|v| v.owner == owner).count()) as u64)
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut held = self.held();
        let same: HashMap<Uuid, Uuid> = held
            .calendars
            .iter()
            .filter(|c| c.owner == from)
            .filter_map(|c| Some((c.id, held.same_source(into, &c.source)?.id)))
            .collect();
        for v in held.views.iter_mut().filter(|v| v.owner == from) {
            for c in &mut v.calendars {
                *c = same.get(c).copied().unwrap_or(*c);
            }
        }
        held.drop_calendars(&same.keys().copied().collect::<Vec<_>>());
        let next = |positions: &mut dyn Iterator<Item = i32>| positions.max().map_or(0, |p| p + 1);
        let calendars_from = next(
            &mut held
                .calendars
                .iter()
                .filter(|c| c.owner == into)
                .map(|c| c.position),
        );
        for c in held.calendars.iter_mut().filter(|c| c.owner == from) {
            c.owner = into.to_string();
            c.position += calendars_from;
        }
        let mut names: Vec<String> = held
            .views
            .iter()
            .filter(|v| v.owner == into)
            .map(|v| v.name.clone())
            .collect();
        let mut position = next(
            &mut held
                .views
                .iter()
                .filter(|v| v.owner == into)
                .map(|v| v.position),
        );
        let mut moving: Vec<&mut SavedView> =
            held.views.iter_mut().filter(|v| v.owner == from).collect();
        moving.sort_by_key(|v| v.position);
        for v in moving {
            v.name = crate::library::free_name(&v.name, &names);
            names.push(v.name.clone());
            v.owner = into.to_string();
            v.position = position;
            position += 1;
        }
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut held = self.held();
        let ids: Vec<Uuid> = held
            .calendars
            .iter()
            .filter(|c| c.owner == owner)
            .map(|c| c.id)
            .collect();
        held.drop_calendars(&ids);
        held.views.retain(|v| v.owner != owner);
        Ok(())
    }
}
