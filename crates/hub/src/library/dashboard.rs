//! A dashboard: a person's own arrangement of widgets and apps, kept on
//! their own hub. Its areas tile a grid of twelfths exactly as Desk's grids
//! do (an area out of the layout is parked, keeping what it holds), and each
//! placement names the hub its item is on. Saves are compared and swapped
//! on the dashboard's revision.

use std::collections::BTreeSet;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Steps across and down: twelfths.
pub const STEPS: u8 = 12;
pub const MAX_AREAS: usize = 24;
pub const MAX_AREA_ID: usize = 40;
pub const MAX_THEME: usize = 64;
/// The hub a placement names when its item is on the dashboard's own hub.
pub const HERE: &str = workforce_desk::rooms::LOCAL_HUB;
/// The theme of a dashboard that follows Desk's own.
pub const DESK_THEME: &str = "desk";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
}

impl Rect {
    pub const fn new(x: u8, y: u8, w: u8, h: u8) -> Self {
        Self { x, y, w, h }
    }

    const fn size(self) -> u16 {
        self.w as u16 * self.h as u16
    }

    const fn fits(self) -> bool {
        self.w >= 1
            && self.h >= 1
            && self.x < STEPS
            && self.y < STEPS
            && self.w <= STEPS - self.x
            && self.h <= STEPS - self.y
    }

    const fn covers(self, x: u8, y: u8) -> bool {
        x >= self.x && x - self.x < self.w && y >= self.y && y - self.y < self.h
    }
}

/// One area of a dashboard: its place, or none while parked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Area {
    pub id: String,
    pub rect: Option<Rect>,
}

/// Which version of its item a placement shows: the published one (the
/// latest while it's a draft), or one version always.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Follow {
    #[default]
    Published,
    Version(i32),
}

impl fmt::Display for Follow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Published => f.write_str("published"),
            Self::Version(v) => write!(f, "{v}"),
        }
    }
}

impl Follow {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "published" => Some(Self::Published),
            n => n.parse().ok().filter(|v| *v >= 1).map(Self::Version),
        }
    }
}

impl Serialize for Follow {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Follow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Given {
            Text(String),
            Number(i32),
        }
        let follow = match Given::deserialize(d)? {
            Given::Text(s) => Self::parse(&s),
            Given::Number(n) => Self::parse(&n.to_string()),
        };
        follow.ok_or_else(|| {
            serde::de::Error::custom("`follow` is \"published\" or a version from 1 up")
        })
    }
}

/// An item shown in an area: `item` on hub `hub`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub area: String,
    pub hub: String,
    pub item: Uuid,
    #[serde(default)]
    pub follow: Follow,
}

impl Placement {
    pub fn here(&self) -> bool {
        self.hub == HERE
    }
}

/// What a save keeps: a dashboard's name, areas, placements and theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub name: String,
    pub areas: Vec<Area>,
    #[serde(default)]
    pub placements: Vec<Placement>,
    #[serde(default = "desk_theme")]
    pub theme: String,
}

fn desk_theme() -> String {
    DESK_THEME.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dashboard {
    pub id: Uuid,
    pub owner: String,
    pub name: String,
    pub areas: Vec<Area>,
    pub placements: Vec<Placement>,
    pub theme: String,
    pub revision: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Dashboard {
    pub fn plan(&self) -> Plan {
        Plan {
            name: self.name.clone(),
            areas: self.areas.clone(),
            placements: self.placements.clone(),
            theme: self.theme.clone(),
        }
    }
}

/// A dashboard of its owner's to keep as `plan`, at the revision it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewal {
    pub id: Uuid,
    pub revision: i32,
    pub plan: Plan,
}

/// What an owner's dashboards, given an older edition of the built-in ones,
/// become.
pub type Renew = fn(&[Dashboard], i32) -> Option<Renewal>;

/// Why a dashboard's save wasn't kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clash {
    NameTaken(String),
    Missing,
    /// Someone saved it since the revision the save was made from: it is
    /// as it stands now.
    Stale(Box<Dashboard>),
}

pub const STALE: &str = "Someone changed this dashboard meanwhile; here it is now.";
pub const MISSING: &str = "There's no such dashboard of yours.";

impl Clash {
    pub fn said(&self) -> String {
        match self {
            Self::NameTaken(name) => {
                format!("You already have a dashboard called \"{name}\"; choose another name.")
            }
            Self::Missing => MISSING.into(),
            Self::Stale(_) => STALE.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub rects: &'static [Rect],
}

const fn r(x: u8, y: u8, w: u8, h: u8) -> Rect {
    Rect::new(x, y, w, h)
}

/// Desk's grid presets a dashboard takes, and the two of its own.
pub const PRESETS: [Preset; 7] = [
    Preset {
        id: "one",
        name: "One area",
        rects: &[r(0, 0, 12, 12)],
    },
    Preset {
        id: "halves",
        name: "Halves",
        rects: &[r(0, 0, 6, 12), r(6, 0, 6, 12)],
    },
    Preset {
        id: "thirds",
        name: "Thirds",
        rects: &[r(0, 0, 4, 12), r(4, 0, 4, 12), r(8, 0, 4, 12)],
    },
    Preset {
        id: "quarters",
        name: "2 × 2",
        rects: &[r(0, 0, 6, 6), r(6, 0, 6, 6), r(0, 6, 6, 6), r(6, 6, 6, 6)],
    },
    Preset {
        id: "focus",
        name: "One large, two beside it",
        rects: &[r(0, 0, 8, 12), r(8, 0, 4, 6), r(8, 6, 4, 6)],
    },
    Preset {
        id: "sidebar",
        name: "Sidebar + main",
        rects: &[r(0, 0, 3, 12), r(3, 0, 9, 12)],
    },
    Preset {
        id: "strip",
        name: "Big view + strip",
        rects: &[r(0, 0, 12, 8), r(0, 8, 4, 4), r(4, 8, 4, 4), r(8, 8, 4, 4)],
    },
];

/// How a dashboard made without a layout is laid out.
pub const NEW_PRESET: &str = "quarters";

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

pub fn preset_ids() -> String {
    PRESETS.iter().map(|p| p.id).collect::<Vec<_>>().join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// A new area's id.
pub fn new_area() -> String {
    format!("a-{}", &Uuid::new_v4().simple().to_string()[..12])
}

fn laid_out(areas: &[Area]) -> Vec<(&Area, Rect)> {
    let mut shown: Vec<(&Area, Rect)> = areas
        .iter()
        .filter_map(|a| a.rect.map(|rect| (a, rect)))
        .collect();
    shown.sort_by_key(|(_, rect)| (rect.y, rect.x));
    shown
}

/// Whether the laid-out `areas` cover the grid exactly once.
pub fn tiles(areas: &[Area]) -> bool {
    let rects: Vec<Rect> = areas.iter().filter_map(|a| a.rect).collect();
    rects.iter().all(|rect| rect.fits())
        && (0..STEPS)
            .all(|y| (0..STEPS).all(|x| rects.iter().filter(|rect| rect.covers(x, y)).count() == 1))
}

fn holds(placements: &[Placement], area: &str) -> bool {
    placements.iter().any(|p| p.area == area)
}

fn a_hub(hub: &str) -> bool {
    hub == HERE || workforce_desk::check_hub_id(hub).is_ok()
}

fn a_theme(theme: &str) -> bool {
    (1..=MAX_THEME).contains(&theme.len())
        && theme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

impl Plan {
    /// The plan as it is kept: its name trimmed, and parked areas that hold
    /// nothing gone; or why it can't be.
    pub fn checked(self) -> Result<Self, String> {
        let name = self.name.trim().to_string();
        super::ops::named(&name, "")?;
        let areas: Vec<Area> = self
            .areas
            .into_iter()
            .filter(|a| a.rect.is_some() || holds(&self.placements, &a.id))
            .collect();
        if areas.len() > MAX_AREAS {
            return Err(format!("A dashboard has at most {MAX_AREAS} areas."));
        }
        if areas.iter().any(|a| {
            !(1..=MAX_AREA_ID).contains(&a.id.len())
                || !a
                    .id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        }) {
            return Err(format!(
                "An area's id is letters, digits, - and _ only, up to {MAX_AREA_ID} of them."
            ));
        }
        if areas.iter().map(|a| &a.id).collect::<BTreeSet<_>>().len() != areas.len() {
            return Err("Two areas have the same id.".into());
        }
        if !tiles(&areas) {
            return Err(format!(
                "A dashboard's areas cover its grid of {STEPS} by {STEPS} exactly, with no gaps and \
                 no overlaps."
            ));
        }
        if let Some(p) = self
            .placements
            .iter()
            .find(|p| !areas.iter().any(|a| a.id == p.area))
        {
            return Err(format!("There's no area \"{}\" to place it in.", p.area));
        }
        if self
            .placements
            .iter()
            .map(|p| &p.area)
            .collect::<BTreeSet<_>>()
            .len()
            != self.placements.len()
        {
            return Err("An area shows one item; two were placed in the same one.".into());
        }
        if let Some(p) = self.placements.iter().find(|p| !a_hub(&p.hub)) {
            return Err(format!("\"{}\" can't name a hub.", p.hub));
        }
        if !a_theme(&self.theme) {
            return Err(format!(
                "A theme is \"{DESK_THEME}\" (Desk's own) or a theme's id: lowercase letters, \
                 digits, - and _, up to {MAX_THEME} of them."
            ));
        }
        Ok(Self {
            name,
            areas,
            ..self
        })
    }

    /// Laid out as `preset`: what the areas hold keeps reading order (parked
    /// ones after), each taking the next place; places left over are empty
    /// areas, and what's left over parks.
    pub fn laid_out_as(self, preset: &Preset) -> Self {
        let held: Vec<&Area> = laid_out(&self.areas)
            .into_iter()
            .map(|(a, _)| a)
            .filter(|a| holds(&self.placements, &a.id))
            .chain(
                self.areas
                    .iter()
                    .filter(|a| a.rect.is_none() && holds(&self.placements, &a.id)),
            )
            .collect();
        let empty: Vec<&Area> = laid_out(&self.areas)
            .into_iter()
            .map(|(a, _)| a)
            .filter(|a| !holds(&self.placements, &a.id))
            .collect();
        let mut ids = held.iter().chain(&empty).map(|a| a.id.clone());
        let placed: Vec<Area> = preset
            .rects
            .iter()
            .map(|rect| Area {
                id: ids.next().unwrap_or_else(new_area),
                rect: Some(*rect),
            })
            .collect();
        let parked: Vec<Area> = held
            .iter()
            .filter(|a| !placed.iter().any(|p| p.id == a.id))
            .map(|a| Area {
                id: a.id.clone(),
                rect: None,
            })
            .collect();
        Self {
            areas: placed.into_iter().chain(parked).collect(),
            ..self
        }
    }

    /// Area `id` split, its `side` (half, rounded down) a new area; none
    /// when it's one step across that way, or isn't laid out.
    pub fn split(&self, id: &str, side: Side) -> Option<(Self, String)> {
        let t = self.areas.iter().find(|a| a.id == id)?.rect?;
        let across = matches!(side, Side::Left | Side::Right);
        let size = if across { t.w } else { t.h };
        if size < 2 {
            return None;
        }
        let part = size / 2;
        let (mine, theirs) = match side {
            Side::Left => (r(t.x + part, t.y, t.w - part, t.h), r(t.x, t.y, part, t.h)),
            Side::Right => (
                r(t.x, t.y, t.w - part, t.h),
                r(t.x + t.w - part, t.y, part, t.h),
            ),
            Side::Top => (r(t.x, t.y + part, t.w, t.h - part), r(t.x, t.y, t.w, part)),
            Side::Bottom => (
                r(t.x, t.y, t.w, t.h - part),
                r(t.x, t.y + t.h - part, t.w, part),
            ),
        };
        let new = new_area();
        let areas = self
            .areas
            .iter()
            .map(|a| match a.id == id {
                true => Area {
                    id: a.id.clone(),
                    rect: Some(mine),
                },
                false => a.clone(),
            })
            .chain(std::iter::once(Area {
                id: new.clone(),
                rect: Some(theirs),
            }))
            .collect();
        Some((
            Self {
                areas,
                ..self.clone()
            },
            new,
        ))
    }

    /// Where an item goes when no area is named: the first empty area, else
    /// a new one split from the largest along its longer side. None when
    /// every area is a single step.
    pub fn free_area(&self) -> Option<(Self, String)> {
        let shown = laid_out(&self.areas);
        if let Some((empty, _)) = shown.iter().find(|(a, _)| !holds(&self.placements, &a.id)) {
            return Some((self.clone(), empty.id.clone()));
        }
        let (largest, rect) = shown
            .iter()
            .max_by_key(|(_, rect)| (rect.size(), std::cmp::Reverse((rect.y, rect.x))))?;
        let wide = u16::from(rect.w) * 6 >= u16::from(rect.h) * 5;
        let (first, second) = match wide {
            true => (Side::Right, Side::Bottom),
            false => (Side::Bottom, Side::Right),
        };
        self.split(&largest.id, first)
            .or_else(|| self.split(&largest.id, second))
    }

    /// `placement` in its area, taking the place of what was there.
    pub fn placing(self, placement: Placement) -> Self {
        let area = placement.area.clone();
        let placements = self
            .placements
            .into_iter()
            .filter(|p| p.area != area)
            .chain(std::iter::once(placement))
            .collect();
        Self { placements, ..self }
    }

    /// Without what area `area` shows; the area stays, empty.
    pub fn emptied(self, area: &str) -> Self {
        let placements = self
            .placements
            .into_iter()
            .filter(|p| p.area != area)
            .collect();
        Self { placements, ..self }
    }
}

/// A new dashboard called `name`, laid out as `preset`, holding nothing.
pub fn blank(name: &str, preset: &Preset) -> Plan {
    Plan {
        name: name.to_string(),
        areas: preset
            .rects
            .iter()
            .map(|rect| Area {
                id: new_area(),
                rect: Some(*rect),
            })
            .collect(),
        placements: Vec::new(),
        theme: desk_theme(),
    }
}
