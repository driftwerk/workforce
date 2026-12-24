//! What the tools and Desk's routes both do with a person's calendars:
//! list, add, change and remove them, keep views, read them together, find
//! free time, and change the events of Desk calendars. Whatever changes
//! tells the person's Desks.

use std::sync::Arc;

use chrono::{DateTime, Days, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::combined::{self, Combined};
use super::free::{self, Slot, Wanted};
use super::recur::{self, Occurrence};
use super::sources::{self, Tools};
use super::when::{hub_zone, When, Window};
use super::{
    changed, refresh, Calendar, CalendarStore, Change, Kept, NewCalendar, Refused, SavedView,
    Source, Write, COLOURS, MAX_NAME,
};

pub const MAX_TITLE: usize = 200;
pub const MAX_NOTES: usize = 5000;
pub const MAX_LOCATION: usize = 300;

/// Where calendars are kept and read: this hub's, or a test's.
#[derive(Clone)]
pub struct Parts {
    pub store: Arc<dyn CalendarStore>,
    pub tools: Arc<dyn Tools>,
    /// Desk.app on the Mac this hub runs on.
    pub mac: Arc<super::mac::Link>,
    pub icloud: Arc<super::icloud::Icloud>,
}

static PARTS: std::sync::OnceLock<Parts> = std::sync::OnceLock::new();

impl Parts {
    pub fn of_hub() -> Option<Self> {
        PARTS.get().cloned()
    }

    /// This hub's parts, with `store` and `agents`, made once.
    pub(super) fn keep(
        store: Arc<dyn CalendarStore>,
        agents: Arc<crate::agent_registry::AgentRegistry>,
    ) -> Self {
        PARTS
            .get_or_init(|| Self {
                store,
                tools: Arc::new(sources::HubTools(Arc::clone(&agents))),
                mac: super::mac::link(),
                icloud: Arc::new(super::icloud::Icloud {
                    dav: super::caldav::Dav::icloud(),
                    keys: Arc::new(super::icloud::VaultKeys(agents)),
                }),
            })
            .clone()
    }
}

/// Why something can't be done, in words, and what kind of refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Missing(String),
    Invalid(String),
    Changed(String),
    Broken(String),
}

impl Refusal {
    pub fn said(self) -> String {
        match self {
            Self::Missing(s) | Self::Invalid(s) | Self::Changed(s) | Self::Broken(s) => s,
        }
    }
}

impl From<Refused> for Refusal {
    fn from(refused: Refused) -> Self {
        let said = refused.said();
        match refused {
            Refused::Missing => Self::Missing(said),
            Refused::Changed => Self::Changed(said),
            Refused::Already(_) | Refused::NameTaken(_) => Self::Invalid(said),
        }
    }
}

pub(super) fn broken(e: &eyre::Report) -> Refusal {
    Refusal::Broken(sources::unread(e))
}

pub(super) type Done<T> = Result<T, Refusal>;

fn named(name: &str) -> Done<String> {
    let name = name.trim();
    match name.chars().count() {
        0 => Err(Refusal::Invalid("Give it a name.".into())),
        n if n > MAX_NAME => Err(Refusal::Invalid(format!(
            "Keep the name to {MAX_NAME} characters."
        ))),
        _ => Ok(name.to_string()),
    }
}

fn coloured(colour: i16) -> Done<i16> {
    COLOURS
        .contains(&colour)
        .then_some(colour)
        .ok_or_else(|| Refusal::Invalid("Pick a colour from 1 to 8.".into()))
}

/// How tools name a calendar: its kind and id, so a call can be judged by
/// its arguments alone.
pub fn reference(calendar: &Calendar) -> String {
    format!("{}:{}", calendar.source.kind(), calendar.id)
}

/// A calendar as Desk and agents see it.
pub fn shown(calendar: &Calendar, problem: Option<&str>) -> Value {
    let mut v = json!({
        "id": calendar.id,
        "name": calendar.name,
        "colour": calendar.colour,
        "shown": calendar.shown,
        "writable": calendar.writable,
        "position": calendar.position,
        "source": calendar.source,
        "where": calendar.source.place(),
        "group": calendar.source.group(),
        "ref": reference(calendar),
    });
    if let Some(problem) = problem {
        v["problem"] = json!(problem);
    }
    v
}

/// The person's calendars, their views, and the sources this hub offers:
/// the Mac's on the hub Desk runs on a Mac, and iCloud's everywhere.
pub async fn listing(store: &dyn CalendarStore, owner: &str) -> Done<Value> {
    let calendars = store.calendars(owner).await.map_err(|e| broken(&e))?;
    let of = |wanted: fn(&Source) -> bool| -> Vec<Uuid> {
        calendars
            .iter()
            .filter(|c| wanted(&c.source))
            .map(|c| c.id)
            .collect()
    };
    let snapshots = store
        .snapshots(&of(Source::fetched))
        .await
        .map_err(|e| broken(&e))?;
    let synced = store
        .synced(&of(|s| matches!(s, Source::Mac { .. })))
        .await
        .map_err(|e| broken(&e))?;
    let now = Utc::now();
    let problem = |c: &Calendar| match c.source {
        Source::Mac { .. } => super::mac::stale(
            synced.iter().find(|s| s.calendar == c.id),
            now,
            super::when::hub_zone(),
        ),
        _ => snapshots
            .iter()
            .find(|s| s.calendar == c.id)
            .and_then(|s| s.error.clone()),
    };
    let views = store.views(owner).await.map_err(|e| broken(&e))?;
    Ok(json!({
        "calendars": calendars.iter().map(|c| shown(c, problem(c).as_deref())).collect::<Vec<_>>(),
        "views": views,
        "sources": { "mac": super::mac::offered_here(), "caldav": true },
    }))
}

/// A calendar to add.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Adding {
    Desk {
        name: String,
        #[serde(default = "first_colour")]
        colour: i16,
    },
    Google {
        account: String,
        calendar: String,
        name: Option<String>,
        colour: Option<i16>,
    },
    Ics {
        url: String,
        name: String,
        #[serde(default = "default_every")]
        every_secs: i32,
    },
    /// A calendar of the Mac this hub runs on, by its identifier or name.
    Mac {
        calendar: String,
        name: Option<String>,
        colour: Option<i16>,
    },
    /// An iCloud calendar of one of the person's connected Apple IDs (of
    /// `account`, when said), by its address or name.
    #[serde(alias = "icloud")]
    Caldav {
        calendar: String,
        #[serde(default)]
        account: Option<String>,
        name: Option<String>,
        colour: Option<i16>,
    },
}

const fn first_colour() -> i16 {
    1
}

const fn default_every() -> i32 {
    refresh::DEFAULT_EVERY_SECS
}

/// One Google account the person connected, and its calendars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    pub calendars: Vec<GoogleCalendar>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GoogleCalendar {
    pub id: String,
    pub name: String,
    pub colour: i16,
    pub writable: bool,
    pub primary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<Uuid>,
}

/// The colour slot nearest `#rrggbb` (any alpha after it aside): by hue,
/// six slots round the wheel and the two greys.
pub fn nearest_colour(hex: &str) -> i16 {
    let digits = hex.trim().trim_start_matches('#');
    let rgb = u32::from_str_radix(digits.get(..6).unwrap_or(digits), 16).unwrap_or(0);
    let [r, g, b] =
        [(rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff].map(|c| f64::from(c) / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    if max - min < 0.12 {
        return 8;
    }
    let hue = match max {
        m if (m - r).abs() < f64::EPSILON => 60.0 * (((g - b) / (max - min)).rem_euclid(6.0)),
        m if (m - g).abs() < f64::EPSILON => 60.0 * ((b - r) / (max - min) + 2.0),
        _ => 60.0 * ((r - g) / (max - min) + 4.0),
    };
    const SLOTS: [(f64, i16); 7] = [
        (0.0, 2),
        (40.0, 4),
        (120.0, 3),
        (180.0, 6),
        (220.0, 1),
        (275.0, 7),
        (330.0, 5),
    ];
    SLOTS
        .iter()
        .min_by(|a, b| {
            let d = |h: f64| (hue - h).abs().min(360.0 - (hue - h).abs());
            d(a.0).total_cmp(&d(b.0))
        })
        .map_or(1, |(_, slot)| *slot)
}

fn google_calendars(answer: &Value, added: &[Calendar], account: &str) -> Vec<GoogleCalendar> {
    answer
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_string();
            let role = item
                .get("accessRole")
                .and_then(Value::as_str)
                .unwrap_or("reader");
            Some(GoogleCalendar {
                name: item
                    .get("summaryOverride")
                    .or_else(|| item.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_string(),
                colour: item
                    .get("backgroundColor")
                    .and_then(Value::as_str)
                    .map_or(1, nearest_colour),
                writable: matches!(role, "owner" | "writer"),
                primary: item.get("primary") == Some(&Value::Bool(true)),
                added: added
                    .iter()
                    .find(|c| {
                        c.source
                            == Source::Google {
                                account: account.to_string(),
                                calendar: id.clone(),
                            }
                    })
                    .map(|c| c.id),
                id,
            })
        })
        .collect()
}

/// What to say when the person's Google account `account` isn't connected.
pub fn not_connected(account: &str) -> String {
    format!(
        "Your {account} Google account isn't connected. I can start its sign-in with \
         `connection.setup`; you'll pick the account in your browser."
    )
}

/// The names of the Google accounts the person connected for `agent`.
async fn google_workspaces(parts: &Parts, owner: &str, agent: &str) -> Done<Vec<String>> {
    let listed = parts
        .tools
        .read(agent, owner, "google.workspaces", json!({}))
        .await
        .map_err(|e| Refusal::Invalid(format!("Your Google accounts couldn't be listed: {e}")))?;
    Ok(listed
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect())
}

/// The Google accounts the person connected for `agent`, each with its
/// calendars.
pub async fn google_accounts(parts: &Parts, owner: &str, agent: &str) -> Done<Vec<Account>> {
    let added = parts.store.calendars(owner).await.map_err(|e| broken(&e))?;
    let accounts = google_workspaces(parts, owner, agent).await?;
    let added = &added;
    Ok(
        futures::future::join_all(accounts.into_iter().map(|account| async move {
            match parts
                .tools
                .read(
                    agent,
                    owner,
                    "google.calendar.calendars",
                    json!({ "workspace": account }),
                )
                .await
            {
                Ok(answer) => Account {
                    calendars: google_calendars(&answer, added, &account),
                    account,
                    problem: None,
                },
                Err(e) => Account {
                    account,
                    problem: Some(format!("Google said: {e}")),
                    calendars: Vec::new(),
                },
            }
        }))
        .await,
    )
}

/// Adds a calendar for `owner`, read with `agent`.
pub async fn add(parts: &Parts, owner: &str, agent: &str, adding: Adding) -> Done<Calendar> {
    let new = match adding {
        Adding::Desk { name, colour } => NewCalendar {
            owner: owner.into(),
            source: Source::Desk,
            name: named(&name)?,
            colour: coloured(colour)?,
            writable: true,
            agent: agent.into(),
        },
        Adding::Ics {
            url,
            name,
            every_secs,
        } => {
            let link = super::ics::link(&url).map_err(Refusal::Invalid)?;
            if !refresh::EVERY.contains(&every_secs) {
                return Err(Refusal::Invalid(
                    "Check a link every 15 minutes, every hour or every day.".into(),
                ));
            }
            NewCalendar {
                owner: owner.into(),
                source: Source::Ics {
                    url: link.to_string(),
                    every_secs,
                },
                name: named(&name)?,
                colour: 4,
                writable: false,
                agent: agent.into(),
            }
        }
        Adding::Google {
            account,
            calendar,
            name,
            colour,
        } => {
            if !google_workspaces(parts, owner, agent)
                .await?
                .contains(&account)
            {
                return Err(Refusal::Missing(not_connected(&account)));
            }
            let answer = parts
                .tools
                .read(
                    agent,
                    owner,
                    "google.calendar.calendars",
                    json!({ "workspace": account }),
                )
                .await
                .map_err(|e| Refusal::Invalid(format!("Google said: {e}")))?;
            let found = google_calendars(&answer, &[], &account)
                .into_iter()
                .find(|c| c.id == calendar || c.name.eq_ignore_ascii_case(&calendar))
                .ok_or_else(|| {
                    Refusal::Missing(format!(
                        "Your {account} Google account has no calendar called \"{calendar}\"."
                    ))
                })?;
            NewCalendar {
                owner: owner.into(),
                source: Source::Google {
                    account,
                    calendar: found.id,
                },
                name: named(name.as_deref().unwrap_or(&found.name))?,
                colour: coloured(colour.unwrap_or(found.colour))?,
                writable: found.writable,
                agent: agent.into(),
            }
        }
        Adding::Mac {
            calendar,
            name,
            colour,
        } => {
            let found = super::mac::calendar_of(parts, &calendar).await?;
            NewCalendar {
                owner: owner.into(),
                name: named(name.as_deref().unwrap_or(&found.name))?,
                colour: coloured(
                    colour.unwrap_or_else(|| found.colour.as_deref().map_or(1, nearest_colour)),
                )?,
                writable: found.writable,
                agent: agent.into(),
                source: Source::Mac {
                    source: found.source,
                    calendar: found.id,
                },
            }
        }
        Adding::Caldav {
            calendar,
            account,
            name,
            colour,
        } => {
            let (login, found) =
                super::icloud::calendar_of(&parts.icloud, owner, account.as_deref(), &calendar)
                    .await?;
            NewCalendar {
                owner: owner.into(),
                name: named(name.as_deref().unwrap_or(&found.name))?,
                colour: coloured(
                    colour.unwrap_or_else(|| found.colour.as_deref().map_or(1, nearest_colour)),
                )?,
                writable: found.writable,
                agent: agent.into(),
                source: Source::Caldav {
                    account: login.apple_id,
                    calendar: found.href,
                },
            }
        }
    };
    if matches!(new.source, Source::Google { .. }) {
        let moved = parts
            .store
            .calendars(owner)
            .await
            .map_err(|e| broken(&e))?
            .into_iter()
            .find(|c| c.source == new.source && c.agent != new.agent);
        if let Some(was) = moved {
            let change = Change {
                agent: Some(new.agent),
                ..Change::default()
            };
            return self::change(parts.store.as_ref(), owner, was.id, change).await;
        }
    }
    let added = parts
        .store
        .add(&new, Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    if matches!(added.source, Source::Mac { .. }) {
        let (parts, added) = (parts.clone(), added.clone());
        tokio::spawn(async move { super::mac::send(&parts, &[added]).await });
    }
    changed(owner).await;
    Ok(added)
}

pub async fn change(
    store: &dyn CalendarStore,
    owner: &str,
    id: Uuid,
    change: Change,
) -> Done<Calendar> {
    let change = Change {
        name: change.name.as_deref().map(named).transpose()?,
        colour: change.colour.map(coloured).transpose()?,
        ..change
    };
    let calendar = store
        .change(owner, id, &change, Utc::now())
        .await
        .map_err(|e| broken(&e))?
        .ok_or_else(|| Refusal::from(Refused::Missing))?;
    changed(owner).await;
    Ok(calendar)
}

pub async fn remove(store: &dyn CalendarStore, owner: &str, id: Uuid) -> Done<()> {
    match store.remove(owner, id).await.map_err(|e| broken(&e))? {
        true => {
            changed(owner).await;
            Ok(())
        }
        false => Err(Refused::Missing.into()),
    }
}

pub async fn save_view(
    store: &dyn CalendarStore,
    owner: &str,
    id: Option<Uuid>,
    name: &str,
    calendars: &[Uuid],
) -> Done<SavedView> {
    let view = store
        .save_view(owner, id, &named(name)?, calendars, Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    Ok(view)
}

/// Renames the owner's view `id`, or changes its calendars, keeping what
/// isn't given.
pub async fn change_view(
    store: &dyn CalendarStore,
    owner: &str,
    id: Uuid,
    name: Option<&str>,
    calendars: Option<&[Uuid]>,
) -> Done<SavedView> {
    let was = store
        .views(owner)
        .await
        .map_err(|e| broken(&e))?
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| Refusal::Missing("There's no such view of yours.".into()))?;
    save_view(
        store,
        owner,
        Some(id),
        name.unwrap_or(&was.name),
        calendars.unwrap_or(&was.calendars),
    )
    .await
}

pub async fn remove_view(store: &dyn CalendarStore, owner: &str, id: Uuid) -> Done<()> {
    match store.remove_view(owner, id).await.map_err(|e| broken(&e))? {
        true => {
            changed(owner).await;
            Ok(())
        }
        false => Err(Refused::Missing.into()),
    }
}

/// The calendars a read covers: those `ids` names, else those of the view
/// `view`, else every one; of them, only those shown unless named.
pub async fn chosen(
    store: &dyn CalendarStore,
    owner: &str,
    view: Option<Uuid>,
    ids: Option<&[Uuid]>,
) -> Done<Vec<Calendar>> {
    let all = store.calendars(owner).await.map_err(|e| broken(&e))?;
    match (ids, view) {
        (Some(ids), _) => Ok(all.into_iter().filter(|c| ids.contains(&c.id)).collect()),
        (None, Some(view)) => {
            let view = store
                .views(owner)
                .await
                .map_err(|e| broken(&e))?
                .into_iter()
                .find(|v| v.id == view)
                .ok_or_else(|| Refusal::Missing("There's no such view of yours.".into()))?;
            Ok(all
                .into_iter()
                .filter(|c| c.shown && view.calendars.contains(&c.id))
                .collect())
        }
        (None, None) => Ok(all.into_iter().filter(|c| c.shown).collect()),
    }
}

pub async fn events(parts: &Parts, window: &Window, calendars: &[Calendar]) -> Combined {
    combined::read(
        parts.store.as_ref(),
        parts.tools.as_ref(),
        calendars,
        window,
    )
    .await
}

/// The most teammates free time is found with at once.
pub const MAX_TEAMMATES: usize = 20;

/// Teammates whose busy times free time keeps clear of, read through
/// Google's free/busy on `account` (the default when none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Teammates {
    pub people: Vec<String>,
    pub account: Option<String>,
}

/// What an email address never holds here: it is written into a card's
/// quoted, comma-separated attribute.
const NOT_IN_ADDRESS: &[char] = &['"', ',', ';', '<', '>', '(', ')', '[', ']', '{', '}', '\\'];

/// `people` as email addresses, each once in the order given, lower-cased.
pub fn addresses(people: &[String]) -> Done<Vec<String>> {
    people
        .iter()
        .map(|p| p.trim().to_lowercase())
        .try_fold(Vec::<String>::new(), |mut kept, p| {
            let (name, domain) = p.split_once('@').unwrap_or_default();
            let address = !name.is_empty()
                && domain.contains('.')
                && !domain.contains('@')
                && !p
                    .chars()
                    .any(|c| c.is_whitespace() || NOT_IN_ADDRESS.contains(&c));
            if !address {
                return Err(Refusal::Invalid(format!("\"{p}\" isn't an email address.")));
            }
            if !kept.contains(&p) {
                kept.push(p);
            }
            Ok(kept)
        })
}

impl Teammates {
    /// Each address once, in the order given: at most [`MAX_TEAMMATES`].
    pub fn checked(self) -> Done<Self> {
        let people = addresses(&self.people)?;
        if people.len() > MAX_TEAMMATES {
            return Err(Refusal::Invalid(format!(
                "Find free time with at most {MAX_TEAMMATES} people at once."
            )));
        }
        Ok(Self { people, ..self })
    }
}

/// One teammate's busy times, or why Google couldn't say them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Teammate {
    pub email: String,
    pub busy: Vec<Slot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Free time found: the slots, what the calendars showed, and each
/// teammate's busy times in the order asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Free {
    pub slots: Vec<Slot>,
    pub read: Combined,
    pub teammates: Vec<Teammate>,
}

/// The days an agenda covers, today first.
pub const AGENDA_DAYS: u64 = 4;

/// What a person's agenda shows: their shown calendars, and what those hold
/// from the start of today in the hub's zone for [`AGENDA_DAYS`] days.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agenda {
    pub calendars: Vec<Calendar>,
    pub read: Combined,
}

/// `person`'s agenda as of `now`, or why it can't be read: every calendar
/// failing is said in their words; otherwise what did read shows.
pub async fn agenda(parts: &Parts, person: &str, now: DateTime<Utc>) -> Result<Agenda, String> {
    let zone = hub_zone();
    let today = zone.date_of(now);
    let window = Window::new(
        zone.midnight(today),
        zone.midnight(today + Days::new(AGENDA_DAYS)),
        zone,
    )?;
    let calendars = chosen(parts.store.as_ref(), person, None, None)
        .await
        .map_err(Refusal::said)?;
    let read = events(parts, &window, &calendars).await;
    let all_failed = !calendars.is_empty()
        && calendars
            .iter()
            .all(|c| read.problems.iter().any(|p| p.calendar == c.id));
    match all_failed && read.occurrences.is_empty() {
        true => Err(read
            .problems
            .iter()
            .map(|p| p.said.as_str())
            .collect::<Vec<_>>()
            .join(" ")),
        false => Ok(Agenda { calendars, read }),
    }
}

/// Free slots in `window` across `calendars` and `teammates`, whose busy
/// times are read with `agent`.
pub async fn free(
    parts: &Parts,
    owner: &str,
    agent: &str,
    window: &Window,
    wanted: Wanted,
    calendars: &[Calendar],
    teammates: Teammates,
) -> Done<Free> {
    let wanted = wanted.checked().map_err(Refusal::Invalid)?;
    let teammates = teammates.checked()?;
    let read = events(parts, window, calendars).await;
    let teammates = match teammates.people.is_empty() {
        true => Vec::new(),
        false => {
            let mut args = json!({
                "time_min": window.from.to_rfc3339(),
                "time_max": window.to.to_rfc3339(),
                "calendar_ids": teammates.people,
            });
            if let Some(account) = &teammates.account {
                args["workspace"] = json!(account);
            }
            let answer = parts
                .tools
                .read(agent, owner, "google.calendar.freebusy", args)
                .await
                .map_err(|e| {
                    Refusal::Invalid(format!("Google couldn't say when they're busy: {e}"))
                })?;
            teammates_busy(&answer, &teammates.people)
        }
    };
    let busy = combined::busy(&read, window)
        .into_iter()
        .chain(
            teammates
                .iter()
                .flat_map(|t| t.busy.iter().map(|s| (s.start, s.end))),
        )
        .collect();
    let slots = free::find(busy, window, wanted);
    Ok(Free {
        slots,
        read,
        teammates,
    })
}

/// Each of `people`'s busy times in Google's free/busy `answer`, or why
/// Google couldn't say them.
fn teammates_busy(answer: &Value, people: &[String]) -> Vec<Teammate> {
    let at = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
    };
    let calendars = answer.get("calendars").and_then(Value::as_object);
    let of = |email: &str| {
        calendars.and_then(|cals| {
            cals.iter()
                .find(|(id, _)| id.eq_ignore_ascii_case(email))
                .map(|(_, c)| c)
        })
    };
    people
        .iter()
        .map(|email| {
            let found = of(email);
            let seen = found.is_some_and(|c| {
                c.get("errors")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            });
            Teammate {
                email: email.clone(),
                busy: found
                    .filter(|_| seen)
                    .and_then(|c| c.get("busy"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|b| {
                        Some(Slot {
                            start: at(b, "start")?,
                            end: at(b, "end")?,
                        })
                    })
                    .collect(),
                problem: (!seen).then(|| {
                    format!("Google can't see when {email} is busy, so they aren't counted.")
                }),
            }
        })
        .collect()
}

/// What an event is given, each left out to keep it as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Fields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<When>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    /// A repeat rule; an empty one stops it repeating.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rrule: Option<String>,
}

/// Which occurrences of a series a change is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    This,
    Following,
    #[default]
    All,
}

fn bounded(text: &str, max: usize, what: &str) -> Done<String> {
    let text = text.trim();
    (text.chars().count() <= max)
        .then(|| text.to_string())
        .ok_or_else(|| Refusal::Invalid(format!("Keep the {what} to {max} characters.")))
}

/// `when`, in the zone `was` is in (else the hub's) when it names none, so
/// a repeat keeps its local time.
fn zoned(when: When, was: When) -> When {
    match when {
        When::Timed {
            start,
            end,
            zone: None,
        } => When::Timed {
            start,
            end,
            zone: Some(match was {
                When::Timed {
                    zone: Some(zone), ..
                } => zone,
                _ => hub_zone(),
            }),
        },
        _ => when,
    }
}

/// `kept` with `fields` given it; a rule is checked against its time.
fn given(kept: Kept, fields: &Fields) -> Done<Kept> {
    let when = fields
        .when
        .map_or(kept.when, |w| zoned(w, kept.when))
        .checked()
        .map_err(Refusal::Invalid)?;
    let title = match &fields.title {
        Some(t) => bounded(t, MAX_TITLE, "title").and_then(|t| {
            (!t.is_empty())
                .then_some(t)
                .ok_or_else(|| Refusal::Invalid("Give the event a title.".into()))
        })?,
        None => kept.title.clone(),
    };
    let rrule = match &fields.rrule {
        Some(r) if r.trim().is_empty() => None,
        Some(r) => Some(recur::checked_line(when, r).map_err(Refusal::Invalid)?),
        None => kept.rrule.clone(),
    };
    Ok(Kept {
        title,
        when,
        notes: fields
            .notes
            .as_deref()
            .map(|n| bounded(n, MAX_NOTES, "notes"))
            .transpose()?
            .unwrap_or(kept.notes),
        location: fields
            .location
            .as_deref()
            .map(|l| bounded(l, MAX_LOCATION, "place"))
            .transpose()?
            .unwrap_or(kept.location),
        busy: fields.busy.unwrap_or(kept.busy),
        rrule,
        ..kept
    })
}

/// The occurrence `key` (or the first) of a kept series, as a view shows it.
fn occurrence_of(
    calendar: Uuid,
    series: Vec<Kept>,
    key: Option<DateTime<Utc>>,
) -> Done<Occurrence> {
    let event = sources::desk_events(series)
        .into_iter()
        .next()
        .ok_or_else(|| Refusal::from(Refused::Missing))?;
    let repeats = event.rule.is_some();
    let key = key.or(repeats.then(|| event.when.key()));
    let shown = match key {
        Some(k) => event
            .changed
            .iter()
            .find(|c| c.key == k)
            .and_then(|c| c.event.as_deref().cloned())
            .unwrap_or_else(|| recur::Event {
                when: event.when.moved_to(k),
                ..event.clone()
            }),
        None => event,
    };
    Ok(Occurrence::of(
        calendar,
        &shown,
        key.filter(|_| repeats),
        None,
        true,
    ))
}

/// A new event of `calendar` with `fields`, checked.
pub(super) fn new_event(calendar: Uuid, fields: &Fields) -> Done<Kept> {
    let when = fields
        .when
        .ok_or_else(|| Refusal::Invalid("Say when the event is.".into()))?;
    let blank = Kept {
        id: Uuid::new_v4(),
        calendar,
        series: None,
        occurrence: None,
        title: String::new(),
        notes: String::new(),
        location: String::new(),
        when,
        busy: true,
        rrule: None,
        skipped: Vec::new(),
        revision: 1,
    };
    let fields = Fields {
        title: Some(fields.title.clone().unwrap_or_default()),
        ..fields.clone()
    };
    given(blank, &fields)
}

pub async fn create_event(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    fields: &Fields,
) -> Done<Occurrence> {
    let new = new_event(calendar, fields)?;
    let kept = store
        .apply(owner, calendar, &[Write::Insert(new)], Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    occurrence_of(calendar, kept, None)
}

/// `key` when it names an occurrence of the series `series` (its first is
/// the series itself) that is still there.
fn occurrence_in(series: &[Kept], master: &Kept, key: DateTime<Utc>) -> Done<DateTime<Utc>> {
    let rule = recur::Rule {
        lines: master.rrule.iter().cloned().collect(),
        ..recur::Rule::default()
    };
    let there = !master.skipped.contains(&key)
        && (series.iter().any(|k| k.occurrence == Some(key))
            || recur::occurs(master.when, &rule, key));
    there.then_some(key).ok_or_else(|| {
        Refusal::Missing(
            "That isn't one of the event's occurrences; calendar.events gives them.".into(),
        )
    })
}

/// The writes that make `fields` true of `scope` of the series `series`
/// (its first is the series itself), at occurrence `key`.
pub(super) fn edits(
    series: &[Kept],
    fields: &Fields,
    scope: Scope,
    key: Option<DateTime<Utc>>,
) -> Done<Vec<Write>> {
    let master = series
        .iter()
        .find(|k| k.series.is_none())
        .cloned()
        .ok_or_else(|| Refusal::from(Refused::Missing))?;
    let first = master.when.key();
    let key = match (master.rrule.is_some(), key) {
        (true, Some(k)) => Some(occurrence_in(series, &master, k)?),
        _ => None,
    };
    let scope = match key {
        None => Scope::All,
        Some(k) if k == first && scope == Scope::Following => Scope::All,
        Some(_) => scope,
    };
    let key = key.unwrap_or(first);
    let occurrence_when = series
        .iter()
        .find(|k| k.occurrence == Some(key))
        .map_or_else(|| master.when.moved_to(key), |k| k.when);
    Ok(match scope {
        Scope::All => {
            let when = fields
                .when
                .map(|w| w.moved_to(first + (w.key() - occurrence_when.key())));
            let updated = given(
                master.clone(),
                &Fields {
                    when,
                    ..fields.clone()
                },
            )?;
            let retimed = updated.when != master.when || updated.rrule != master.rrule;
            series
                .iter()
                .filter(|k| retimed && k.series.is_some())
                .map(|k| Write::Delete(k.id))
                .chain(std::iter::once(Write::Update(Kept {
                    skipped: if retimed {
                        Vec::new()
                    } else {
                        updated.skipped.clone()
                    },
                    ..updated
                })))
                .collect()
        }
        Scope::This => {
            let own = Fields {
                rrule: None,
                ..fields.clone()
            };
            let change = match series.iter().find(|k| k.occurrence == Some(key)) {
                Some(was) => Write::Update(given(was.clone(), &own)?),
                None => Write::Insert(given(
                    Kept {
                        id: Uuid::new_v4(),
                        series: Some(master.id),
                        occurrence: Some(key),
                        when: occurrence_when,
                        rrule: None,
                        skipped: Vec::new(),
                        ..master.clone()
                    },
                    &own,
                )?),
            };
            vec![Write::Update(master), change]
        }
        Scope::Following => {
            let rule = master.rrule.clone().unwrap_or_default();
            let (ended, rest) = recur::split(master.when, &rule, key).map_err(Refusal::Invalid)?;
            let later: Vec<Write> = series
                .iter()
                .filter(|k| k.occurrence.is_some_and(|o| o >= key))
                .map(|k| Write::Delete(k.id))
                .collect();
            let next = rest
                .map(|rest| {
                    given(
                        Kept {
                            id: Uuid::new_v4(),
                            when: master.when.moved_to(key),
                            rrule: Some(rest),
                            skipped: master
                                .skipped
                                .iter()
                                .copied()
                                .filter(|s| *s > key)
                                .collect(),
                            ..master.clone()
                        },
                        fields,
                    )
                })
                .transpose()?;
            later
                .into_iter()
                .chain(std::iter::once(Write::Update(Kept {
                    rrule: Some(ended),
                    ..master
                })))
                .chain(next.map(Write::Insert))
                .collect()
        }
    })
}

/// The writes that remove `scope` of the series `series` (its first is the
/// series itself) at occurrence `key`.
pub(super) fn removals(
    series: &[Kept],
    scope: Scope,
    key: Option<DateTime<Utc>>,
) -> Done<Vec<Write>> {
    let master = series
        .iter()
        .find(|k| k.series.is_none())
        .cloned()
        .ok_or_else(|| Refusal::from(Refused::Missing))?;
    let key = match (master.rrule.is_some(), key) {
        (true, Some(k)) => Some(occurrence_in(series, &master, k)?),
        _ => None,
    };
    Ok(match (master.rrule.as_deref(), key, scope) {
        (Some(_), Some(k), Scope::This) => vec![Write::Skip {
            series: master.id,
            key: k,
        }],
        (Some(rule), Some(k), Scope::Following) if k > master.when.key() => {
            let (ended, _) = recur::split(master.when, rule, k).map_err(Refusal::Invalid)?;
            series
                .iter()
                .filter(|s| s.occurrence.is_some_and(|o| o >= k))
                .map(|s| Write::Delete(s.id))
                .chain(std::iter::once(Write::Update(Kept {
                    rrule: Some(ended),
                    ..master
                })))
                .collect()
        }
        _ => vec![Write::Delete(master.id)],
    })
}

/// The series `id` of the owner's Desk calendar `calendar`, checked to be
/// at `revision`.
async fn series_at(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    revision: Option<i32>,
) -> Done<Vec<Kept>> {
    let mine = store
        .calendars(owner)
        .await
        .map_err(|e| broken(&e))?
        .into_iter()
        .any(|c| c.id == calendar && c.source == Source::Desk);
    let series = match mine {
        true => store.series(calendar, id).await.map_err(|e| broken(&e))?,
        false => Vec::new(),
    };
    match series.iter().find(|k| k.id == id && k.series.is_none()) {
        None => Err(Refused::Missing.into()),
        Some(m) if revision.is_some_and(|r| r != m.revision) => Err(Refused::Changed.into()),
        Some(_) => Ok(series),
    }
}

/// A change to an event: what it's given, for which of its occurrences,
/// made only while it is still at `revision` when one is given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Edit {
    #[serde(flatten)]
    pub fields: Fields,
    #[serde(default)]
    pub scope: Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i32>,
}

/// The series `id` of the owner's Desk calendar `calendar` as it is, and
/// the writes that make `edit` of it.
pub(super) async fn editing(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    edit: &Edit,
) -> Done<(Vec<Kept>, Vec<Write>)> {
    let series = series_at(store, owner, calendar, id, edit.revision).await?;
    let writes = edits(&series, &edit.fields, edit.scope, edit.occurrence)?;
    Ok((series, writes))
}

pub async fn edit_event(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    edit: &Edit,
) -> Done<Occurrence> {
    let (scope, key) = (edit.scope, edit.occurrence);
    let (_, writes) = editing(store, owner, calendar, id, edit).await?;
    let kept = store
        .apply(owner, calendar, &writes, Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    let shown_id = kept
        .iter()
        .find(|k| k.series.is_none() && k.id != id)
        .map_or(id, |k| k.id);
    let series = store
        .series(calendar, shown_id)
        .await
        .map_err(|e| broken(&e))?;
    occurrence_of(
        calendar,
        series,
        match scope {
            Scope::This => key,
            Scope::Following | Scope::All => None,
        },
    )
}

/// Brings back the occurrence `key` of the series `id` that was removed on
/// its own: what Undo of that removal does.
pub async fn restore_occurrence(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    key: DateTime<Utc>,
) -> Done<Occurrence> {
    let series = series_at(store, owner, calendar, id, None).await?;
    let master = series
        .iter()
        .find(|k| k.series.is_none())
        .cloned()
        .ok_or_else(|| Refusal::from(Refused::Missing))?;
    if !master.skipped.contains(&key) {
        return Err(Refusal::Missing(
            "That occurrence wasn't removed, so there's nothing to bring back.".into(),
        ));
    }
    let restored = Kept {
        skipped: master
            .skipped
            .iter()
            .copied()
            .filter(|s| *s != key)
            .collect(),
        ..master
    };
    store
        .apply(owner, calendar, &[Write::Update(restored)], Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    let series = store.series(calendar, id).await.map_err(|e| broken(&e))?;
    occurrence_of(calendar, series, Some(key))
}

/// Which occurrences of an event a removal is for, made only while it is
/// still at `revision` when one is given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Removal {
    #[serde(default)]
    pub scope: Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i32>,
}

/// The series `id` of the owner's Desk calendar `calendar` as it is, and
/// the writes that make `removal` of it.
pub(super) async fn removing(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    removal: Removal,
) -> Done<(Vec<Kept>, Vec<Write>)> {
    let series = series_at(store, owner, calendar, id, removal.revision).await?;
    let writes = removals(&series, removal.scope, removal.occurrence)?;
    Ok((series, writes))
}

pub async fn delete_event(
    store: &dyn CalendarStore,
    owner: &str,
    calendar: Uuid,
    id: Uuid,
    removal: Removal,
) -> Done<()> {
    let (_, writes) = removing(store, owner, calendar, id, removal).await?;
    store
        .apply(owner, calendar, &writes, Utc::now())
        .await
        .map_err(|e| broken(&e))??;
    changed(owner).await;
    Ok(())
}
