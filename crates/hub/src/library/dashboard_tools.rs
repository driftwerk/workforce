//! `dashboard.*`: an agent lays out the person's dashboards on this hub,
//! names them, picks their theme, and places the Library's widgets and apps
//! in their areas. Every call is the turn's person's, about their own
//! dashboards.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::dashboard::{self, Follow, Placement, Plan, Side, HERE};
use super::ops::{self, Refusal};
use super::{Dashboard, LibraryStore};

const OPS: [(&str, Op); 4] = [
    ("dashboard.list", Op::List),
    ("dashboard.save", Op::Save),
    ("dashboard.place", Op::Place),
    ("dashboard.remove", Op::Remove),
];

const NO_PERSON: &str =
    "Dashboards are a person's: lay them out in a conversation with the person they're for.";
const UNAVAILABLE: &str = "This hub keeps no dashboards right now.";
/// What a dashboard made for a first placement is called.
const FIRST_NAME: &str = "My dashboard";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    List,
    Save,
    Place,
    Remove,
}

pub struct DashboardTool {
    name: &'static str,
    op: Op,
    store: Option<Arc<dyn LibraryStore>>,
}

impl DashboardTool {
    pub fn all(store: Option<Arc<dyn LibraryStore>>) -> Vec<Self> {
        OPS.into_iter()
            .map(|(name, op)| Self {
                name,
                op,
                store: store.clone(),
            })
            .collect()
    }

    fn store(&self) -> Result<Arc<dyn LibraryStore>, String> {
        self.store
            .clone()
            .or_else(super::installed)
            .ok_or_else(|| UNAVAILABLE.to_string())
    }
}

/// Registers `dashboard.*` for `service`, on every hub.
pub fn register(service: &crate::serve::AgentService) {
    for tool in DashboardTool::all(None) {
        if !service.tools.has(tool.name) {
            service.tools.register(Arc::new(tool));
        }
    }
}

const LIST: &str = "The person's dashboards: each one's id, name, theme and areas, and what \
each area shows (the item's id, and its name when it's on this hub). A dashboard arranges widgets \
and apps from the Library on a grid in Desk.";

const SAVE: &str = "Make the person a dashboard, or change one of theirs (`id`): its `name`, its \
`layout` (one of: one, halves, thirds, quarters, focus (one large, two beside it), sidebar \
(sidebar + main), strip (big view + strip)), or its `theme` (\"desk\" to follow Desk's own theme, \
or a theme's id). Changing the layout keeps what each area shows, in reading order; what doesn't \
fit is kept aside, and comes back when there's room again.";

const PLACE: &str = "Show a widget or app of the person's Library (`item`: its id, from \
library.list) on one of their dashboards (`dashboard`: its id; leave it out when they have one, \
or none yet, and one is made). It goes in the first empty area, or a new one beside the largest; \
or in `area` (taking the place of what it shows), or in a new area split from `area` on its \
`side` (left, right, top or bottom). It shows the item's published version, or `version` always.";

const REMOVE: &str = "Take an item off one of the person's dashboards: `item` (wherever it is \
on it) or `area`. The area stays, empty.";

#[derive(Debug, Deserialize)]
struct SaveInput {
    id: Option<Uuid>,
    name: Option<String>,
    layout: Option<String>,
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlaceInput {
    item: Uuid,
    dashboard: Option<Uuid>,
    area: Option<String>,
    side: Option<Side>,
    version: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct RemoveInput {
    dashboard: Option<Uuid>,
    item: Option<Uuid>,
    area: Option<String>,
}

fn input<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("Those arguments don't fit: {e}."))
}

fn preset(id: &str) -> Result<&'static dashboard::Preset, Refusal> {
    dashboard::preset(id).ok_or_else(|| {
        Refusal::Invalid(format!(
            "There's no layout \"{id}\"; it's one of {}.",
            dashboard::preset_ids()
        ))
    })
}

/// The names of what `dashboards` show of this hub that `person` may see.
async fn names(
    store: &dyn LibraryStore,
    person: &str,
    dashboards: &[Dashboard],
) -> Result<HashMap<Uuid, String>, Refusal> {
    let here: Vec<Uuid> = dashboards
        .iter()
        .flat_map(|d| d.placements.iter().filter(|p| p.here()).map(|p| p.item))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(store
        .live(&here)
        .await
        .map_err(|e| Refusal::Broken(super::feed::library_unread(&e)))?
        .into_iter()
        .filter(|(e, _)| e.readable_by(person))
        .map(|(e, _)| (e.id, e.name))
        .collect())
}

/// A dashboard as an agent is told it: what each area shows, named.
fn told(d: &Dashboard, names: &HashMap<Uuid, String>) -> Value {
    let shows: Vec<Value> = d
        .placements
        .iter()
        .map(|p| {
            let name = p.here().then(|| names.get(&p.item)).flatten();
            json!({ "area": p.area, "item": p.item, "hub": p.hub, "follow": p.follow, "name": name })
        })
        .collect();
    let areas: Vec<Value> = d
        .areas
        .iter()
        .map(|a| json!({ "id": a.id, "rect": a.rect, "parked": a.rect.is_none() }))
        .collect();
    json!({
        "id": d.id,
        "name": d.name,
        "theme": d.theme,
        "revision": d.revision,
        "areas": areas,
        "shows": shows,
    })
}

/// `d` as an agent is told it, its names read.
async fn told_one(store: &dyn LibraryStore, person: &str, d: &Dashboard) -> Result<Value, Refusal> {
    Ok(told(
        d,
        &names(store, person, std::slice::from_ref(d)).await?,
    ))
}

/// The dashboard `id` names, else the person's only one; else, when they
/// have none and `make`, a new one.
async fn the_dashboard(
    store: &dyn LibraryStore,
    person: &str,
    id: Option<Uuid>,
    make: bool,
) -> Result<Dashboard, Refusal> {
    if let Some(id) = id {
        return ops::dashboard(store, person, id).await;
    }
    let mut theirs = ops::dashboards(store, person).await?;
    match theirs.len() {
        0 if make => {
            ops::new_dashboard(store, person, FIRST_NAME, preset(dashboard::NEW_PRESET)?).await
        }
        0 => Err(Refusal::Missing(
            "The person has no dashboards yet; dashboard.save makes one.".into(),
        )),
        1 => Ok(theirs.remove(0)),
        _ => Err(Refusal::Invalid(format!(
            "The person has several dashboards; say which with `dashboard`: {}.",
            theirs
                .iter()
                .map(|d| format!("\"{}\" ({})", d.name, d.id))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

impl DashboardTool {
    async fn act(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        given: &Value,
    ) -> Result<Value, String> {
        match self.op {
            Op::List => {
                let found = ops::dashboards(store, person).await?;
                let names = names(store, person, &found).await?;
                Ok(
                    json!({ "dashboards": found.iter().map(|d| told(d, &names)).collect::<Vec<_>>() }),
                )
            }
            Op::Save => self.save(person, store, input(given)?).await,
            Op::Place => self.place(person, store, input(given)?).await,
            Op::Remove => self.remove(person, store, input(given)?).await,
        }
    }

    async fn save(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        ask: SaveInput,
    ) -> Result<Value, String> {
        let layout = ask.layout.as_deref().map(preset).transpose()?;
        let saved = match ask.id {
            None => {
                let name = ask
                    .name
                    .ok_or("Give the new dashboard a `name` the person will recognise.")?;
                let plan = Plan {
                    theme: ask.theme.unwrap_or_else(|| dashboard::DESK_THEME.into()),
                    ..dashboard::blank(&name, layout.unwrap_or(preset(dashboard::NEW_PRESET)?))
                };
                ops::create_dashboard(store, person, plan).await?
            }
            Some(id) => {
                ops::change_dashboard(store, person, id, |plan| {
                    let plan = Plan {
                        name: ask.name.clone().unwrap_or_else(|| plan.name.clone()),
                        theme: ask.theme.clone().unwrap_or_else(|| plan.theme.clone()),
                        ..plan
                    };
                    Ok(match layout {
                        Some(layout) => plan.laid_out_as(layout),
                        None => plan,
                    })
                })
                .await?
            }
        };
        let parked = saved.areas.iter().filter(|a| a.rect.is_none()).count();
        let aside = match parked {
            0 => String::new(),
            n => format!(
                " {n} of what it showed didn't fit, and is kept aside for when there's room."
            ),
        };
        Ok(json!({
            "dashboard": told_one(store, person, &saved).await?,
            "said": format!("Saved the dashboard \"{}\".{aside}", saved.name),
        }))
    }

    async fn place(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        ask: PlaceInput,
    ) -> Result<Value, String> {
        let follow = ask.version.map_or(Follow::Published, Follow::Version);
        let shown = |area: String| Placement {
            area,
            hub: HERE.to_string(),
            item: ask.item,
            follow,
        };
        ops::placeable(store, person, &shown(String::new())).await?;
        let on = the_dashboard(store, person, ask.dashboard, ask.area.is_none()).await?;
        let name = store
            .entry(ask.item)
            .await
            .map_err(|e| super::feed::library_unread(&e))?
            .map_or_else(|| "It".to_string(), |e| format!("\"{}\"", e.name));
        if ask.area.is_none()
            && on
                .placements
                .iter()
                .any(|p| p.here() && p.item == ask.item && p.follow == follow)
        {
            return Ok(json!({
                "dashboard": told_one(store, person, &on).await?,
                "said": format!("{name} is on the dashboard \"{}\" already.", on.name),
            }));
        }
        let saved = ops::change_dashboard(store, person, on.id, |plan| {
            let (plan, area) = match (&ask.area, ask.side) {
                (None, _) => plan.free_area().ok_or_else(|| {
                    Refusal::Invalid(
                        "Every area of that dashboard is as small as it can be.".into(),
                    )
                })?,
                (Some(area), None) if plan.areas.iter().any(|a| &a.id == area) => {
                    (plan, area.clone())
                }
                (Some(area), None) => {
                    return Err(Refusal::Invalid(format!(
                        "That dashboard has no area \"{area}\"; dashboard.list shows its areas."
                    )))
                }
                (Some(area), Some(side)) => plan.split(area, side).ok_or_else(|| {
                    Refusal::Invalid(format!(
                        "Area \"{area}\" can't be split that way: it's laid out one step across, \
                         or kept aside."
                    ))
                })?,
            };
            if !plan.areas.iter().any(|a| a.rect.is_some() && a.id == area) {
                return Err(Refusal::Invalid(format!(
                    "Area \"{area}\" is kept aside; place it in one laid out."
                )));
            }
            let plan = Plan {
                placements: plan
                    .placements
                    .iter()
                    .filter(|p| !(p.here() && p.item == ask.item))
                    .cloned()
                    .collect(),
                ..plan
            };
            Ok(plan.placing(shown(area)))
        })
        .await?;
        Ok(json!({
            "dashboard": told_one(store, person, &saved).await?,
            "said": format!("{name} is on the dashboard \"{}\".", saved.name),
        }))
    }

    async fn remove(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        ask: RemoveInput,
    ) -> Result<Value, String> {
        let on = the_dashboard(store, person, ask.dashboard, false).await?;
        let area = match (&ask.area, ask.item) {
            (Some(area), _) => area.clone(),
            (None, Some(item)) => on
                .placements
                .iter()
                .find(|p| p.here() && p.item == item)
                .map(|p| p.area.clone())
                .ok_or_else(|| format!("That item isn't on the dashboard \"{}\".", on.name))?,
            (None, None) => return Err("Say which `item` or `area` to take off.".into()),
        };
        if !on.placements.iter().any(|p| p.area == area) {
            return Err(format!(
                "Nothing is shown in area \"{area}\" of \"{}\".",
                on.name
            ));
        }
        let saved =
            ops::change_dashboard(store, person, on.id, |plan| Ok(plan.emptied(&area))).await?;
        Ok(json!({
            "dashboard": told_one(store, person, &saved).await?,
            "said": format!("Taken off the dashboard \"{}\"; its area is empty.", saved.name),
        }))
    }
}

#[async_trait]
impl Tool for DashboardTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        match self.op {
            Op::List => LIST,
            Op::Save => SAVE,
            Op::Place => PLACE,
            Op::Remove => REMOVE,
        }
    }

    fn input_schema(&self) -> Value {
        let dashboard = json!({ "type": "string", "description": "The dashboard's id" });
        let area = json!({ "type": "string", "description": "An area's id, from dashboard.list" });
        match self.op {
            Op::List => json!({ "type": "object", "properties": {} }),
            Op::Save => json!({ "type": "object", "properties": {
                "id": { "type": "string", "description": "A dashboard of the person's to change; leave it out to make one" },
                "name": { "type": "string", "description": "What the person calls it" },
                "layout": { "type": "string", "enum": dashboard::PRESETS.iter().map(|p| p.id).collect::<Vec<_>>() },
                "theme": { "type": "string", "description": "\"desk\" for Desk's own theme, or a theme's id" }
            } }),
            Op::Place => json!({ "type": "object", "properties": {
                "item": { "type": "string", "description": "The widget's or app's id" },
                "dashboard": dashboard,
                "area": area,
                "side": { "type": "string", "enum": ["left", "right", "top", "bottom"], "description": "Split `area`, giving this side to the item" },
                "version": { "type": "integer", "minimum": 1, "description": "Always show this version, not the published one" }
            }, "required": ["item"] }),
            Op::Remove => json!({ "type": "object", "properties": {
                "dashboard": dashboard,
                "item": { "type": "string", "description": "The widget's or app's id" },
                "area": area
            } }),
        }
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        matches!(self.op, Op::List).then_some(Reach::Reads)
    }

    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    async fn execute(&self, given: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(person) = crate::desk_jobs::current_person() else {
            return Ok(ToolResult::failure(NO_PERSON.to_string(), ms()));
        };
        let done = match self.store() {
            Ok(store) => self.act(&person, store.as_ref(), &given).await,
            Err(e) => Err(e),
        };
        Ok(match done {
            Ok(output) => ToolResult::success(output, ms()),
            Err(said) => ToolResult::failure(said, ms()),
        })
    }
}
