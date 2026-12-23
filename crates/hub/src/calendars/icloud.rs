//! iCloud calendars by CalDAV, for a hub that isn't on the Mac: each of the
//! person's Apple IDs and its app-specific password kept in their own vault
//! tier, never in Postgres and never in an agent's hands; each Apple ID's
//! calendars; each calendar kept fresh in the background as calendar links
//! are, by sync token where iCloud gives one and by each resource's
//! version otherwise; and changes written back only over the version read.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use icalendar::{CalendarComponent, CalendarDateTime, Component, DatePerhapsTime, EventLike};
use serde::Serialize;
use uuid::Uuid;
use workforce_common::settings::{VaultActor, VaultSource};

use super::caldav::{self, Dav, Expect, Failed, Login, Resource};
use super::ops::{self, nearest_colour, Fields, Refusal, Scope};
use super::recur::Event;
use super::refresh::retry_at;
use super::when::{When, Zone};
use super::{Calendar, CalendarStore, Due, Item, Kept, Settled, Source, Write};
use crate::agent_registry::AgentRegistry;
use crate::vault::{Vault, VaultOp};

/// How often an iCloud calendar is read again.
pub const EVERY_SECS: i32 = 900;
const BACK: TimeDelta = TimeDelta::days(90);
const AHEAD: TimeDelta = TimeDelta::days(400);

/// Where each Apple ID's app-specific password is kept, under its Apple ID.
pub const KEPT_UNDER: &str = "calendars/icloud/";

const NO_LOGIN: &str = "Your iCloud app-specific password isn't in your vault. Add it in Desk: \
     Calendars › Add a calendar › iCloud by password.";

/// Where each person's Apple IDs and app-specific passwords are kept:
/// their own tier of this hub's vault, or a test's.
pub trait Keys: Send + Sync {
    /// The owner's logins, one for each Apple ID.
    fn logins(&self, owner: &str) -> Vec<Login>;
    /// Keeps `login` as the owner's, beside any other Apple ID's.
    fn keep(&self, owner: &str, login: &Login) -> Result<(), String>;
    /// Forgets the owner's login for `apple_id`.
    fn forget(&self, owner: &str, apple_id: &str) -> Result<(), String>;
}

/// The person's own tier of this hub's vault.
pub struct VaultKeys(pub Arc<AgentRegistry>);

impl VaultKeys {
    /// The hub's vault, with any other replica's writes picked up.
    fn vault(&self) -> Option<Arc<Vault>> {
        let vault = self.0.default_agent()?.global_vault.clone()?;
        if let Err(e) = vault.sync() {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), "the vault couldn't be brought up to date");
        }
        Some(vault)
    }

    fn write(&self, owner: &str, op: VaultOp<'_>) -> Result<(), String> {
        let vault = self
            .vault()
            .ok_or_else(|| "This hub keeps no vault, so it can't keep a password.".to_string())?;
        vault
            .apply(&[op], VaultActor::User(owner))
            .map(|_| ())
            .map_err(|e| {
                tracing::warn!(target: "calendars", error = %format!("{e:#}"), "an iCloud password couldn't be kept");
                "Your vault couldn't keep it just now; try again in a moment.".to_string()
            })
    }
}

/// Where the owner's password for `apple_id` is kept.
fn kept_at(owner: &str, apple_id: &str) -> String {
    crate::desk_connections::key_at(
        VaultSource::GlobalPerUser,
        owner,
        &format!("{KEPT_UNDER}{}", apple_id.to_lowercase()),
    )
}

impl Keys for VaultKeys {
    fn logins(&self, owner: &str) -> Vec<Login> {
        let Some(vault) = self.vault() else {
            return Vec::new();
        };
        let under = kept_at(owner, "");
        vault
            .list(Some(&under))
            .into_iter()
            .filter_map(|path| {
                let apple_id = path
                    .strip_prefix(&under)
                    .filter(|id| !id.is_empty() && !id.contains('/'))?;
                Some(Login {
                    apple_id: apple_id.to_string(),
                    password: vault.get(&path)?,
                })
            })
            .collect()
    }

    fn keep(&self, owner: &str, login: &Login) -> Result<(), String> {
        let path = kept_at(owner, &login.apple_id);
        self.write(
            owner,
            VaultOp::Set {
                path: &path,
                value: &login.password,
            },
        )
    }

    fn forget(&self, owner: &str, apple_id: &str) -> Result<(), String> {
        let path = kept_at(owner, apple_id);
        self.write(owner, VaultOp::Delete { path: &path })
    }
}

/// iCloud's CalDAV, and where each person's logins are kept.
pub struct Icloud {
    pub dav: Dav,
    pub keys: Arc<dyn Keys>,
}

/// One of an Apple ID's calendars, as Desk offers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offered {
    pub id: String,
    pub name: String,
    pub colour: i16,
    pub writable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<Uuid>,
}

/// One Apple ID the person connected, and its calendars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    pub calendars: Vec<Offered>,
}

/// Every Apple ID the person connected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Accounts {
    pub accounts: Vec<Account>,
}

fn offered(remote: Vec<caldav::Remote>, added: &[Calendar], apple_id: &str) -> Vec<Offered> {
    remote
        .into_iter()
        .map(|r| Offered {
            added: added
                .iter()
                .find(|c| {
                    matches!(&c.source, Source::Caldav { account, calendar }
                        if account.eq_ignore_ascii_case(apple_id) && *calendar == r.href)
                })
                .map(|c| c.id),
            colour: r.colour.as_deref().map_or(1, nearest_colour),
            id: r.href,
            name: r.name,
            writable: r.writable,
        })
        .collect()
}

fn refused(failed: &Failed) -> Refusal {
    match failed {
        Failed::Refused => Refusal::Invalid(caldav::REFUSED.into()),
        other => Refusal::Invalid(other.said()),
    }
}

/// The login `apple_id` and `password` make, checked to be one.
pub fn login_of(apple_id: &str, password: &str) -> Result<Login, Refusal> {
    let apple_id = apple_id.trim();
    let password: String = password.chars().filter(|c| !c.is_whitespace()).collect();
    match (apple_id, password.as_str()) {
        ("", _) => Err(Refusal::Invalid(
            "Give the Apple ID's email address.".into(),
        )),
        (id, _) if !id.contains('@') || id.contains('/') || id.chars().any(char::is_whitespace) => {
            Err(Refusal::Invalid(
                "An Apple ID is an email address, like name@icloud.com.".into(),
            ))
        }
        (_, "") => Err(Refusal::Invalid(
            "Paste the app-specific password you made for Desk.".into(),
        )),
        (id, _) => Ok(Login {
            apple_id: id.to_lowercase(),
            password,
        }),
    }
}

/// The owner's Apple IDs and their calendars, as iCloud lists them now.
pub async fn accounts(
    icloud: &Icloud,
    store: &dyn CalendarStore,
    owner: &str,
) -> Result<Accounts, Refusal> {
    let logins = icloud.keys.logins(owner);
    if logins.is_empty() {
        return Ok(Accounts::default());
    }
    let added = store
        .calendars(owner)
        .await
        .map_err(|e| Refusal::Broken(super::sources::unread(&e)))?;
    let listed = futures::future::join_all(logins.iter().map(|l| icloud.dav.calendars(l))).await;
    Ok(Accounts {
        accounts: logins
            .into_iter()
            .zip(listed)
            .map(|(login, listed)| match listed {
                Ok(remote) => Account {
                    calendars: offered(remote, &added, &login.apple_id),
                    account: login.apple_id,
                    problem: None,
                },
                Err(failed) => Account {
                    account: login.apple_id,
                    problem: Some(failed.said()),
                    calendars: Vec::new(),
                },
            })
            .collect(),
    })
}

/// Checks `login` with iCloud, then keeps it beside the owner's other Apple
/// IDs; all their calendars.
pub async fn connect(
    icloud: &Icloud,
    store: &dyn CalendarStore,
    owner: &str,
    login: Login,
) -> Result<Accounts, Refusal> {
    icloud
        .dav
        .calendars(&login)
        .await
        .map_err(|f| refused(&f))?;
    icloud.keys.keep(owner, &login).map_err(Refusal::Broken)?;
    super::changed(owner).await;
    accounts(icloud, store, owner).await
}

/// Forgets the owner's password for `apple_id`; its calendars stay, and
/// say they need it again.
pub fn forget(icloud: &Icloud, owner: &str, apple_id: &str) -> Result<(), Refusal> {
    icloud
        .keys
        .forget(owner, apple_id.trim())
        .map_err(Refusal::Broken)
}

/// The owner's login for `apple_id`.
fn login_for(icloud: &Icloud, owner: &str, apple_id: &str) -> Result<Login, String> {
    icloud
        .keys
        .logins(owner)
        .into_iter()
        .find(|l| l.apple_id.eq_ignore_ascii_case(apple_id))
        .ok_or_else(|| {
            format!(
                "This calendar is the Apple ID {apple_id}'s, and your vault holds no password \
                 for it. Connect {apple_id} again in Desk: Calendars › Add a calendar › iCloud \
                 by password."
            )
        })
}

/// The owner's iCloud calendar `wanted` (its address or its name), of the
/// Apple ID `account` when said, else of any they connected; to add.
pub async fn calendar_of(
    icloud: &Icloud,
    owner: &str,
    account: Option<&str>,
    wanted: &str,
) -> Result<(Login, caldav::Remote), Refusal> {
    let logins: Vec<Login> = icloud
        .keys
        .logins(owner)
        .into_iter()
        .filter(|l| account.is_none_or(|a| l.apple_id.eq_ignore_ascii_case(a.trim())))
        .collect();
    if logins.is_empty() {
        return Err(Refusal::Invalid(match account {
            Some(a) => format!("{a} isn't connected. {NO_LOGIN}"),
            None => NO_LOGIN.into(),
        }));
    }
    for login in &logins {
        let found = icloud
            .dav
            .calendars(login)
            .await
            .map_err(|f| refused(&f))?
            .into_iter()
            .find(|r| r.href == wanted || r.name.eq_ignore_ascii_case(wanted.trim()));
        if let Some(found) = found {
            return Ok((login.clone(), found));
        }
    }
    Err(Refusal::Missing(format!(
        "Your iCloud ({}) has no calendar called \"{wanted}\".",
        logins
            .iter()
            .map(|l| l.apple_id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// The UID the first event of the iCalendar `text` has.
fn uid_in(text: &str) -> Option<String> {
    icalendar::Calendar::from_str(text)
        .ok()?
        .events()
        .find_map(|e| e.get_uid().map(str::to_string))
}

/// `events` and `items` once `read` (resources read again) and `removed`
/// (resources gone) are taken into account.
fn merged(
    events: Vec<Event>,
    items: Vec<Item>,
    read: Vec<Resource>,
    removed: &[String],
) -> (Vec<Event>, Vec<Item>) {
    let gone: HashSet<&str> = removed
        .iter()
        .map(String::as_str)
        .chain(read.iter().map(|r| r.href.as_str()))
        .collect();
    let parsed: Vec<(Item, Vec<Event>)> = read
        .iter()
        .filter_map(|r| {
            let text = r.text.as_deref()?;
            let (events, unknown) = super::ics::parse(text).ok()?;
            Some((
                Item {
                    href: r.href.clone(),
                    etag: r.etag.clone(),
                    uid: uid_in(text)?,
                    unknown,
                },
                events,
            ))
        })
        .collect();
    let gone_uids: Vec<String> = items
        .iter()
        .filter(|i| gone.contains(i.href.as_str()))
        .map(|i| i.uid.clone())
        .chain(parsed.iter().map(|(i, _)| i.uid.clone()))
        .collect();
    let kept_items = items
        .into_iter()
        .filter(|i| !gone.contains(i.href.as_str()));
    let (new_items, new_events): (Vec<Item>, Vec<Vec<Event>>) = parsed.into_iter().unzip();
    (
        events
            .into_iter()
            .filter(|e| !gone_uids.iter().any(|uid| super::ics::of_uid(&e.id, uid)))
            .chain(new_events.into_iter().flatten())
            .collect(),
        kept_items.chain(new_items).collect(),
    )
}

/// What the time zones `items` name that Desk doesn't know say.
fn unknown_in(items: &[Item]) -> Option<String> {
    let mut unknown: Vec<String> = items.iter().flat_map(|i| i.unknown.clone()).collect();
    unknown.sort();
    unknown.dedup();
    super::ics::unknown_note(&unknown)
}

/// What a read of a CalDAV calendar found.
enum Found {
    Same,
    Changed {
        events: Vec<Event>,
        items: Vec<Item>,
        token: Option<String>,
        ctag: Option<String>,
    },
}

async fn whole(dav: &Dav, login: &Login, href: &str, at: DateTime<Utc>) -> Result<Found, Failed> {
    let (token, ctag) = dav.versions(login, href).await?;
    let read = dav.within(login, href, at - BACK, at + AHEAD, true).await?;
    let (events, items) = merged(Vec::new(), Vec::new(), read, &[]);
    Ok(Found::Changed {
        events,
        items,
        token,
        ctag,
    })
}

async fn found(
    icloud: &Icloud,
    store: &dyn CalendarStore,
    due: &Due,
    at: DateTime<Utc>,
) -> Result<Found, String> {
    let Source::Caldav { account, calendar } = &due.calendar.source else {
        return Ok(Found::Same);
    };
    let login = login_for(icloud, &due.calendar.owner, account)?;
    let dav = &icloud.dav;
    let id = due.calendar.id;
    let kept = store
        .snapshots(&[id])
        .await
        .map_err(|e| super::sources::unread(&e))?
        .into_iter()
        .next()
        .and_then(|s| s.events);
    let items = store
        .items(id)
        .await
        .map_err(|e| super::sources::unread(&e))?;
    let Some(events) = kept else {
        return whole(dav, &login, calendar, at).await.map_err(|f| f.said());
    };
    let read_again = |listed: Vec<Resource>| {
        listed
            .into_iter()
            .filter(|r| !items.iter().any(|i| i.href == r.href && i.etag == r.etag))
            .map(|r| r.href)
            .collect::<Vec<_>>()
    };
    let delta = match (&due.etag, &due.modified) {
        (Some(token), _) => match dav.since(&login, calendar, token).await {
            Ok(delta) => Some((
                read_again(delta.changed),
                delta.removed,
                delta.token,
                due.modified.clone(),
            )),
            Err(Failed::Stale) => None,
            Err(failed) => return Err(failed.said()),
        },
        (None, Some(ctag)) => {
            let (token, now) = dav.versions(&login, calendar).await.map_err(|f| f.said())?;
            if now.as_deref() == Some(ctag.as_str()) && token.is_none() {
                return Ok(Found::Same);
            }
            let listed = dav
                .within(&login, calendar, at - BACK, at + AHEAD, false)
                .await
                .map_err(|f| f.said())?;
            let removed: Vec<String> = items
                .iter()
                .filter(|i| !listed.iter().any(|r| r.href == i.href))
                .map(|i| i.href.clone())
                .collect();
            Some((read_again(listed), removed, token, now))
        }
        (None, None) => None,
    };
    let Some((again, removed, token, ctag)) = delta else {
        return whole(dav, &login, calendar, at).await.map_err(|f| f.said());
    };
    let read = dav
        .read(&login, calendar, &again)
        .await
        .map_err(|f| f.said())?;
    let (events, items) = merged(events, items, read, &removed);
    Ok(Found::Changed {
        events,
        items,
        token,
        ctag,
    })
}

/// How reading `due`, an iCloud calendar, ends.
pub async fn settled(
    icloud: &Icloud,
    store: &dyn CalendarStore,
    due: &Due,
    at: DateTime<Utc>,
) -> Settled {
    let next_at = at + TimeDelta::seconds(i64::from(EVERY_SECS));
    match found(icloud, store, due, at).await {
        Ok(Found::Same) => Settled::Unchanged { at, next_at },
        Ok(Found::Changed {
            events,
            items,
            token,
            ctag,
        }) => Settled::Fetched {
            events,
            note: unknown_in(&items),
            etag: token,
            modified: ctag,
            items: Some(items),
            at,
            next_at,
        },
        Err(error) => Settled::Failed {
            error,
            next_at: retry_at(EVERY_SECS, due.failures, at),
        },
    }
}

/// A change to an iCloud event an agent asks for, once the person let it
/// go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Create(Fields),
    Update {
        event: String,
        fields: Fields,
        scope: Scope,
        occurrence: Option<DateTime<Utc>>,
    },
    Delete {
        event: String,
        scope: Scope,
        occurrence: Option<DateTime<Utc>>,
    },
}

/// The form `key` takes beside a start written `like`.
fn written(key: DateTime<Utc>, like: &DatePerhapsTime) -> DatePerhapsTime {
    match like {
        DatePerhapsTime::Date(_) => DatePerhapsTime::Date(key.date_naive()),
        DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone { tzid, .. }) => {
            match tzid.parse::<Zone>() {
                Ok(zone) => DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone {
                    date_time: key.with_timezone(&zone.0).naive_local(),
                    tzid: tzid.clone(),
                }),
                Err(_) => DatePerhapsTime::DateTime(CalendarDateTime::Utc(key)),
            }
        }
        DatePerhapsTime::DateTime(CalendarDateTime::Floating(_)) => {
            DatePerhapsTime::DateTime(CalendarDateTime::Floating(key.naive_utc()))
        }
        DatePerhapsTime::DateTime(CalendarDateTime::Utc(_)) => {
            DatePerhapsTime::DateTime(CalendarDateTime::Utc(key))
        }
    }
}

/// The first start of `vevent`, the form its times are written in.
fn form_of(vevent: &icalendar::Event) -> DatePerhapsTime {
    vevent
        .get_start()
        .unwrap_or_else(|| DatePerhapsTime::DateTime(CalendarDateTime::Utc(Utc::now())))
}

/// `vevent` given what `kept` says of it, its times in `like`'s form.
fn given(vevent: &mut icalendar::Event, kept: &Kept, like: &DatePerhapsTime, at: DateTime<Utc>) {
    let (start, end) = match kept.when {
        When::AllDay { date, until } => (DatePerhapsTime::Date(date), DatePerhapsTime::Date(until)),
        When::Timed { start, end, .. } => {
            let like = match like {
                DatePerhapsTime::Date(_) => {
                    &DatePerhapsTime::DateTime(CalendarDateTime::Utc(start))
                }
                timed => timed,
            };
            (written(start, like), written(end, like))
        }
    };
    vevent.remove_property("DURATION");
    vevent.starts(start).ends(end);
    vevent.summary(&kept.title);
    match kept.notes.is_empty() {
        true => vevent.remove_description(),
        false => vevent.description(&kept.notes),
    };
    match kept.location.is_empty() {
        true => vevent.remove_location(),
        false => vevent.location(&kept.location),
    };
    vevent.add_property("TRANSP", if kept.busy { "OPAQUE" } else { "TRANSPARENT" });
    vevent.remove_property("RRULE");
    vevent.remove_multi_property("RRULE");
    if let Some(rule) = &kept.rrule {
        vevent.add_property("RRULE", rule.trim_start_matches("RRULE:"));
    }
    vevent.remove_property("EXDATE");
    vevent.remove_multi_property("EXDATE");
    for skipped in &kept.skipped {
        vevent.exdate(written(*skipped, &form_of(vevent)));
    }
    vevent.sequence(vevent.get_sequence().map_or(1, |n| n + 1));
    vevent.timestamp(at);
}

/// A resource's events as kept rows, each beside the component it is.
fn as_kept(
    calendar: Uuid,
    text: &str,
) -> Result<(icalendar::Calendar, Vec<(Kept, usize)>), String> {
    let ical = icalendar::Calendar::from_str(text).map_err(|_| super::ics::NOT_A_CALENDAR)?;
    let mut unknown = Vec::new();
    let read: Vec<(usize, Event, Option<DateTime<Utc>>)> = ical
        .components
        .iter()
        .enumerate()
        .filter_map(|(at, c)| match c {
            CalendarComponent::Event(e) => Some((at, e)),
            _ => None,
        })
        .filter_map(|(at, e)| {
            let uid = e.get_uid()?.to_string();
            let event = super::ics::read_event(e, &uid, &mut unknown)?;
            let key = e
                .get_recurrence_id()
                .map(|id| super::ics::key_of(&id, &mut unknown));
            Some((at, event, key))
        })
        .collect();
    let master = read
        .iter()
        .find(|(_, _, key)| key.is_none())
        .map(|_| Uuid::new_v4())
        .ok_or("That iCloud event couldn't be read.")?;
    let rows = read
        .into_iter()
        .map(|(at, event, key)| {
            let rule = event.rule.as_ref();
            (
                Kept {
                    id: if key.is_none() {
                        master
                    } else {
                        Uuid::new_v4()
                    },
                    calendar,
                    series: key.map(|_| master),
                    occurrence: key,
                    title: event.title.clone(),
                    notes: event.notes.clone(),
                    location: event.location.clone(),
                    when: event.when,
                    busy: event.busy,
                    rrule: rule.and_then(|r| r.lines.first().cloned()),
                    skipped: rule.map(|r| r.skipped.clone()).unwrap_or_default(),
                    revision: 1,
                },
                at,
            )
        })
        .collect();
    Ok((ical, rows))
}

/// What becomes of a resource: written back, removed, and any new series
/// split from it.
struct Rewritten {
    resource: Option<String>,
    split: Option<String>,
}

fn rewritten(
    mut ical: icalendar::Calendar,
    rows: &[(Kept, usize)],
    writes: &[Write],
    at: DateTime<Utc>,
) -> Rewritten {
    let master_at = rows
        .iter()
        .find(|(k, _)| k.series.is_none())
        .map(|(_, at)| *at);
    let master = master_at.and_then(|i| match ical.components.get(i) {
        Some(CalendarComponent::Event(e)) => Some(e.clone()),
        _ => None,
    });
    let like = master
        .as_ref()
        .map(form_of)
        .unwrap_or(DatePerhapsTime::DateTime(CalendarDateTime::Utc(at)));
    let component = |id: Uuid| rows.iter().find(|(k, _)| k.id == id).map(|(_, i)| *i);
    let mut dropped: Vec<usize> = Vec::new();
    let mut added: Vec<icalendar::Event> = Vec::new();
    let mut split: Option<icalendar::Event> = None;
    let mut removed_all = false;
    for write in writes {
        match write {
            Write::Update(k) => {
                if let Some(CalendarComponent::Event(e)) =
                    component(k.id).and_then(|i| ical.components.get_mut(i))
                {
                    given(e, k, &like, at);
                }
            }
            Write::Insert(k) => {
                let Some(base) = master.clone() else { continue };
                let mut vevent = base;
                match k.occurrence {
                    Some(key) => {
                        vevent.remove_property("RRULE");
                        vevent.remove_property("RDATE");
                        vevent.remove_multi_property("RDATE");
                        vevent.recurrence_id(written(key, &like));
                        given(
                            &mut vevent,
                            &Kept {
                                rrule: None,
                                skipped: Vec::new(),
                                ..k.clone()
                            },
                            &like,
                            at,
                        );
                        added.push(vevent);
                    }
                    None => {
                        vevent.uid(&format!("{}@desk", Uuid::new_v4()));
                        vevent.remove_property("RDATE");
                        vevent.remove_multi_property("RDATE");
                        given(&mut vevent, k, &like, at);
                        split = Some(vevent);
                    }
                }
            }
            Write::Delete(id) => match component(*id) {
                Some(i) if Some(i) == master_at => removed_all = true,
                Some(i) => dropped.push(i),
                None => {}
            },
            Write::Skip { key, .. } => {
                if let Some(CalendarComponent::Event(e)) =
                    master_at.and_then(|i| ical.components.get_mut(i))
                {
                    e.exdate(written(*key, &like));
                    e.timestamp(at);
                }
                dropped.extend(
                    rows.iter()
                        .filter(|(k, _)| k.occurrence == Some(*key))
                        .map(|(_, i)| *i),
                );
            }
            Write::Check { .. } => {}
        }
    }
    ical.components = ical
        .components
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !dropped.contains(i))
        .map(|(_, c)| c)
        .chain(added.into_iter().map(CalendarComponent::Event))
        .collect();
    let split = split.map(|e| {
        let mut alone = icalendar::Calendar {
            properties: ical.properties.clone(),
            components: ical
                .components
                .iter()
                .filter(|c| !matches!(c, CalendarComponent::Event(_)))
                .cloned()
                .collect(),
        };
        alone.push(e);
        alone.to_string()
    });
    Rewritten {
        resource: (!removed_all).then(|| ical.to_string()),
        split,
    }
}

fn new_event(fields: &Fields, at: DateTime<Utc>) -> Result<(String, String), String> {
    let when = fields
        .when
        .ok_or("Give the event a title and say when it is.")?
        .checked()?;
    let title = fields
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("Give the event a title and say when it is.")?;
    let uid = format!("{}@desk", Uuid::new_v4());
    let kept = Kept {
        id: Uuid::nil(),
        calendar: Uuid::nil(),
        series: None,
        occurrence: None,
        title: title.chars().take(ops::MAX_TITLE).collect(),
        notes: fields.notes.clone().unwrap_or_default(),
        location: fields.location.clone().unwrap_or_default(),
        when,
        busy: fields.busy.unwrap_or(true),
        rrule: fields
            .rrule
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(|r| super::recur::checked_line(when, r))
            .transpose()?,
        skipped: Vec::new(),
        revision: 1,
    };
    let mut vevent = icalendar::Event::new();
    vevent.uid(&uid);
    let like = DatePerhapsTime::DateTime(match when {
        When::Timed {
            start,
            zone: Some(zone),
            ..
        } => CalendarDateTime::WithTimezone {
            date_time: start.naive_utc(),
            tzid: zone.0.name().to_string(),
        },
        _ => CalendarDateTime::Utc(at),
    });
    given(&mut vevent, &kept, &like, at);
    let mut ical = icalendar::Calendar::new();
    ical.push(vevent);
    Ok((uid, ical.to_string()))
}

fn joined(href: &str, name: &str) -> String {
    format!("{}/{name}", href.trim_end_matches('/'))
}

/// Makes `change` to the owner's iCloud calendar `calendar`; what was done.
pub async fn write(
    icloud: &Icloud,
    store: &dyn CalendarStore,
    calendar: &Calendar,
    change: Change,
) -> Result<String, String> {
    let Source::Caldav {
        account,
        calendar: href,
    } = &calendar.source
    else {
        return Err("That isn't an iCloud calendar.".into());
    };
    let login = login_for(icloud, &calendar.owner, account)?;
    let at = Utc::now();
    let dav = &icloud.dav;
    let done = match change {
        Change::Create(fields) => {
            let (uid, text) = new_event(&fields, at)?;
            dav.put(
                &login,
                &joined(href, &format!("{uid}.ics")),
                text,
                &Expect::Nothing,
            )
            .await
            .map(|_| "Put it on your iCloud calendar.")
        }
        Change::Update {
            event,
            fields,
            scope,
            occurrence,
        } => edited(dav, &login, store, calendar, &event, at, |rows| {
            let series: Vec<Kept> = rows.iter().map(|(k, _)| k.clone()).collect();
            ops::edits(&series, &fields, scope, occurrence)
        })
        .await
        .map(|()| "Changed it on your iCloud calendar."),
        Change::Delete {
            event,
            scope,
            occurrence,
        } => edited(dav, &login, store, calendar, &event, at, |rows| {
            let series: Vec<Kept> = rows.iter().map(|(k, _)| k.clone()).collect();
            ops::removals(&series, scope, occurrence)
        })
        .await
        .map(|()| "Removed it from your iCloud calendar."),
    };
    if let Err(e) = store.due_now(calendar.id, at).await {
        tracing::warn!(target: "calendars", calendar = %calendar.id, error = %format!("{e:#}"), "an iCloud calendar couldn't be made due");
    }
    match done {
        Ok(said) => Ok(said.into()),
        Err(failed) => Err(failed.said()),
    }
}

async fn edited(
    dav: &Dav,
    login: &Login,
    store: &dyn CalendarStore,
    calendar: &Calendar,
    event: &str,
    at: DateTime<Utc>,
    writes: impl FnOnce(&[(Kept, usize)]) -> Result<Vec<Write>, Refusal>,
) -> Result<(), Failed> {
    let item = store
        .items(calendar.id)
        .await
        .map_err(|e| Failed::Other(super::sources::unread(&e)))?
        .into_iter()
        .find(|i| super::ics::of_uid(event, &i.uid))
        .ok_or_else(|| {
            Failed::Other("That event isn't on this iCloud calendar any more.".into())
        })?;
    let Source::Caldav { calendar: href, .. } = &calendar.source else {
        return Err(Failed::Gone);
    };
    let resource = dav
        .read(login, href, std::slice::from_ref(&item.href))
        .await?
        .into_iter()
        .next()
        .ok_or(Failed::Gone)?;
    if resource.etag != item.etag {
        return Err(Failed::Changed);
    }
    let text = resource.text.ok_or(Failed::Gone)?;
    let (ical, rows) = as_kept(calendar.id, &text).map_err(Failed::Other)?;
    let writes = writes(&rows).map_err(|r| Failed::Other(r.said()))?;
    let done = rewritten(ical, &rows, &writes, at);
    match done.resource {
        Some(text) => dav
            .put(login, &item.href, text, &Expect::Version(item.etag.clone()))
            .await
            .map(|_| ())?,
        None => dav.delete(login, &item.href, &item.etag).await?,
    }
    if let Some(split) = done.split {
        let name = format!("{}.ics", Uuid::new_v4());
        dav.put(login, &joined(href, &name), split, &Expect::Nothing)
            .await?;
    }
    Ok(())
}
