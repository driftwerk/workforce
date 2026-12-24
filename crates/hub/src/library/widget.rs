//! A widget: a title and parts, each one feed's frame drawn by one view that
//! names that frame's columns and never holds data. `validate` accepts,
//! normalises and refuses exactly as `validateWidget` in `@workforce/rich`
//! does, which `fixtures/widgets` holds it to.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::builtin::Stream;
use super::feed::{self, library_unread};
use super::frame::{MAX_COLUMNS, MAX_LABEL};
use super::{Entry, Kind, LibraryStore, Snapshot};

pub const MAX_PARTS: usize = 12;
pub const MAX_KEY: usize = 64;
pub const MAX_HTML: usize = 65536;
const MAX_SERIES: usize = 8;
pub const MAX_FILTERS: usize = 6;
pub const VIEW_KINDS: [&str; 12] = [
    "stat", "chart", "table", "bars", "chips", "text", "stages", "flow", "agenda", "timeline",
    "log", "custom",
];
const CHART_KINDS: [&str; 5] = ["pie", "bar", "line", "area", "scatter"];
const COLUMN_FORMATS: [&str; 6] = ["number", "currency", "integer", "percent", "id", "text"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WidgetSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Part {
    pub feed: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub view: View,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableColumn {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum View {
    Stat {
        value: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        delta: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
    },
    Chart {
        chart: String,
        x: String,
        y: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        series_labels: Option<Vec<String>>,
        stacked: bool,
        horizontal: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
    },
    Table {
        columns: Vec<TableColumn>,
    },
    Bars {
        label: String,
        value: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<String>,
    },
    Chips {
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
    },
    Text {
        text: String,
    },
    Stages {
        name: String,
        state: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        order: Option<String>,
    },
    Flow {
        from: String,
        to: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
    },
    Agenda {
        start: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        end: Option<String>,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        all_day: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        colour: Option<String>,
    },
    Timeline {
        lane: String,
        from: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        link: Option<String>,
    },
    Log {
        at: String,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        who: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        link: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        filter: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        filters: Option<Vec<String>>,
    },
    Custom {
        html: String,
    },
}

fn named<'a>(required: &[&'a String], optional: &[&'a Option<String>]) -> Vec<&'a str> {
    required
        .iter()
        .map(|k| k.as_str())
        .chain(optional.iter().filter_map(|k| k.as_deref()))
        .collect()
}

impl View {
    /// The keys of the columns it reads from its feed's frame.
    pub fn columns(&self) -> Vec<&str> {
        match self {
            Self::Stat {
                value, delta, tone, ..
            } => named(&[value], &[delta, tone]),
            Self::Chart { x, y, .. } => std::iter::once(x).chain(y).map(String::as_str).collect(),
            Self::Table { columns } => columns.iter().map(|c| c.key.as_str()).collect(),
            Self::Bars { label, value, max } => named(&[label, value], &[max]),
            Self::Chips { label, tone } => named(&[label], &[tone]),
            Self::Text { text } => named(&[text], &[]),
            Self::Stages { name, state, order } => named(&[name, state], &[order]),
            Self::Flow {
                from,
                to,
                label,
                tone,
            } => named(&[from, to], &[label, tone]),
            Self::Agenda {
                start,
                end,
                title,
                all_day,
                label,
                colour,
            } => named(&[start, title], &[end, all_day, label, colour]),
            Self::Timeline {
                lane,
                from,
                to,
                label,
                state,
                tone,
                link,
            } => named(&[lane, from], &[to, label, state, tone, link]),
            Self::Log {
                at,
                text,
                who,
                detail,
                tone,
                link,
                filter,
                ..
            } => named(&[at, text], &[who, detail, tone, link, filter]),
            Self::Custom { .. } => Vec::new(),
        }
    }
}

impl WidgetSpec {
    /// The feeds it reads, each once, in the order its parts name them.
    pub fn feeds(&self) -> Vec<Uuid> {
        self.parts.iter().fold(Vec::new(), |mut feeds, part| {
            if !feeds.contains(&part.feed) {
                feeds.push(part.feed);
            }
            feeds
        })
    }
}

/// `s` trimmed as JavaScript's `String.prototype.trim` trims it: Rust's
/// `trim` also takes U+0085 and leaves U+FEFF.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// A trimmed label cut to `MAX_LABEL` characters, or none when there's no text.
pub(super) fn label(v: Option<&Value>) -> Option<String> {
    let trimmed = js_trim(v?.as_str()?);
    match trimmed.chars().count() {
        0 => None,
        n if n > MAX_LABEL => Some(
            trimmed
                .chars()
                .take(MAX_LABEL - 1)
                .chain(std::iter::once('…'))
                .collect(),
        ),
        _ => Some(trimmed.to_string()),
    }
}

/// A column key as feeds make them: letters, digits and _ only.
pub(super) fn key(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|k| {
            (1..=MAX_KEY).contains(&k.len())
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_string)
}

fn feed_id(v: Option<&Value>) -> Option<Uuid> {
    let s = v?.as_str()?;
    let hyphenated = s.len() == 36
        && s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        });
    hyphenated.then(|| Uuid::parse_str(s).ok()).flatten()
}

struct Fields<'a> {
    at: &'a str,
    kind: &'a str,
    view: &'a Map<String, Value>,
}

impl Fields<'_> {
    fn column(&self, field: &str) -> Result<String, String> {
        let article = match self.kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
            true => "an",
            false => "a",
        };
        self.view.get(field).and_then(key).ok_or_else(|| {
            format!(
                "{}: {article} {} view needs \"{field}\", the key of a column",
                self.at, self.kind
            )
        })
    }

    fn maybe_column(&self, field: &str) -> Result<Option<String>, String> {
        match self.view.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => key(v)
                .map(Some)
                .ok_or_else(|| format!("{}: \"{field}\" must be the key of a column", self.at)),
        }
    }

    fn label(&self, field: &str) -> Option<String> {
        label(self.view.get(field))
    }
}

fn view(at: &str, given: Option<&Value>) -> Result<View, String> {
    let view = given.and_then(Value::as_object);
    let kind = view
        .and_then(|v| v.get("kind"))
        .and_then(Value::as_str)
        .filter(|k| VIEW_KINDS.contains(k));
    let (Some(view), Some(kind)) = (view, kind) else {
        return Err(format!(
            "{at}: its view's kind must be one of {}",
            VIEW_KINDS.join(", ")
        ));
    };
    let f = Fields { at, kind, view };
    Ok(match kind {
        "stat" => View::Stat {
            value: f.column("value")?,
            delta: f.maybe_column("delta")?,
            tone: f.maybe_column("tone")?,
            unit: f.label("unit"),
        },
        "chart" => chart(&f)?,
        "table" => View::Table {
            columns: table_columns(at, view.get("columns"))?,
        },
        "bars" => View::Bars {
            label: f.column("label")?,
            value: f.column("value")?,
            max: f.maybe_column("max")?,
        },
        "chips" => View::Chips {
            label: f.column("label")?,
            tone: f.maybe_column("tone")?,
        },
        "text" => View::Text {
            text: f.column("text")?,
        },
        "stages" => View::Stages {
            name: f.column("name")?,
            state: f.column("state")?,
            order: f.maybe_column("order")?,
        },
        "flow" => View::Flow {
            from: f.column("from")?,
            to: f.column("to")?,
            label: f.maybe_column("label")?,
            tone: f.maybe_column("tone")?,
        },
        "agenda" => View::Agenda {
            start: f.column("start")?,
            end: f.maybe_column("end")?,
            title: f.column("title")?,
            all_day: f.maybe_column("all_day")?,
            label: f.maybe_column("label")?,
            colour: f.maybe_column("colour")?,
        },
        "timeline" => View::Timeline {
            lane: f.column("lane")?,
            from: f.column("from")?,
            to: f.maybe_column("to")?,
            label: f.maybe_column("label")?,
            state: f.maybe_column("state")?,
            tone: f.maybe_column("tone")?,
            link: f.maybe_column("link")?,
        },
        "log" => log(&f)?,
        _ => custom(at, view.get("html"))?,
    })
}

fn log(f: &Fields<'_>) -> Result<View, String> {
    let filter = f.maybe_column("filter")?;
    Ok(View::Log {
        at: f.column("at")?,
        text: f.column("text")?,
        who: f.maybe_column("who")?,
        detail: f.maybe_column("detail")?,
        tone: f.maybe_column("tone")?,
        link: f.maybe_column("link")?,
        filters: filters(f.at, filter.is_some(), f.view.get("filters"))?,
        filter,
    })
}

/// The labels a log's filter offers, which go with the column it reads.
fn filters(at: &str, filter: bool, given: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    match (given.filter(|g| !g.is_null()), filter) {
        (None, false) => Ok(None),
        (None, true) => Err(format!(
            "{at}: \"filter\" goes with \"filters\", the labels it offers"
        )),
        (Some(_), false) => Err(format!(
            "{at}: \"filters\" goes with \"filter\", the column each row's filter is in"
        )),
        (Some(given), true) => {
            let labels: Vec<String> = given
                .as_array()
                .filter(|labels| (1..=MAX_FILTERS).contains(&labels.len()))
                .and_then(|labels| labels.iter().map(|l| label(Some(l))).collect())
                .ok_or_else(|| format!("{at}: \"filters\" must list 1 to {MAX_FILTERS} labels"))?;
            match labels.iter().collect::<BTreeSet<_>>().len() == labels.len() {
                true => Ok(Some(labels)),
                false => Err(format!("{at}: \"filters\" names each label once")),
            }
        }
    }
}

fn custom(at: &str, html: Option<&Value>) -> Result<View, String> {
    let html = html
        .and_then(Value::as_str)
        .filter(|h| !js_trim(h).is_empty())
        .ok_or_else(|| format!("{at}: a custom view needs its \"html\""))?;
    match html.chars().count() > MAX_HTML {
        true => Err(format!(
            "{at}: a custom view's html is at most {MAX_HTML} characters"
        )),
        false => Ok(View::Custom {
            html: html.to_string(),
        }),
    }
}

fn chart(f: &Fields<'_>) -> Result<View, String> {
    let at = f.at;
    let x = f.column("x")?;
    let chart = f
        .view
        .get("chart")
        .and_then(Value::as_str)
        .filter(|c| CHART_KINDS.contains(c))
        .ok_or_else(|| format!("{at}: \"chart\" must be one of {}", CHART_KINDS.join(", ")))?;
    let y: Vec<String> = f
        .view
        .get("y")
        .and_then(Value::as_array)
        .filter(|y| !y.is_empty())
        .and_then(|y| y.iter().map(key).collect::<Option<_>>())
        .ok_or_else(|| {
            format!("{at}: a chart view needs \"y\", the keys of the columns it plots")
        })?;
    if y.len() > MAX_SERIES {
        return Err(format!("{at}: a chart plots at most {MAX_SERIES} columns"));
    }
    if chart == "pie" && y.len() != 1 {
        return Err(format!("{at}: a pie chart plots one column"));
    }
    let series_labels = match f.view.get("series_labels") {
        None | Some(Value::Null) => None,
        Some(given) => Some(
            given
                .as_array()
                .filter(|labels| labels.len() == y.len())
                .and_then(|labels| labels.iter().map(|l| label(Some(l))).collect())
                .ok_or_else(|| {
                    format!("{at}: \"series_labels\" must give one label for each column in \"y\"")
                })?,
        ),
    };
    let flag = |name: &str| f.view.get(name) == Some(&Value::Bool(true));
    Ok(View::Chart {
        stacked: flag("stacked") && chart != "pie" && chart != "scatter",
        horizontal: flag("horizontal") && chart == "bar",
        chart: chart.to_string(),
        x,
        y,
        series_labels,
        unit: f.label("unit"),
    })
}

fn table_columns(at: &str, given: Option<&Value>) -> Result<Vec<TableColumn>, String> {
    let columns = given
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| format!("{at}: a table view needs \"columns\", the columns it shows"))?;
    if columns.len() > MAX_COLUMNS {
        return Err(format!("{at}: a table shows at most {MAX_COLUMNS} columns"));
    }
    columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let (k, fields) = match c.as_object() {
                Some(o) => (o.get("key"), Some(o)),
                None => (Some(c), None),
            };
            let key = k
                .and_then(key)
                .ok_or_else(|| format!("{at}: table column {} needs the key of a column", i + 1))?;
            let field = |name: &str| fields.and_then(|o| o.get(name));
            Ok(TableColumn {
                key,
                label: label(field("label")),
                format: field("format")
                    .and_then(Value::as_str)
                    .filter(|f| COLUMN_FORMATS.contains(f))
                    .map(str::to_string),
                unit: label(field("unit")),
            })
        })
        .collect()
}

fn part(index: usize, given: &Value) -> Result<Part, String> {
    let at = format!("part {}", index + 1);
    let part = given
        .as_object()
        .ok_or_else(|| format!("{at} must be an object"))?;
    let feed = feed_id(part.get("feed"))
        .ok_or_else(|| format!("{at} needs \"feed\", the id of the feed it shows"))?;
    Ok(Part {
        feed,
        title: label(part.get("title")),
        view: view(&at, part.get("view"))?,
    })
}

/// `value` as a widget, normalised, or why it can't be one.
pub fn validate(value: &Value) -> Result<WidgetSpec, String> {
    let widget = value
        .as_object()
        .ok_or_else(|| "a widget is a JSON object".to_string())?;
    let parts = widget
        .get("parts")
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "a widget needs \"parts\", at least one".to_string())?;
    if parts.len() > MAX_PARTS {
        return Err(format!("a widget has at most {MAX_PARTS} parts"));
    }
    Ok(WidgetSpec {
        title: label(widget.get("title")),
        parts: parts
            .iter()
            .enumerate()
            .map(|(i, p)| part(i, p))
            .collect::<Result<_, _>>()?,
    })
}

/// The keys of the columns `feed` gives as kept now: its latest data's, when
/// that was made from the version it runs, else what its select takes, else
/// unknown until it first fetches.
pub(super) fn schema(
    feed: &Entry,
    spec: &Value,
    snapshot: Option<&Snapshot>,
) -> Option<Vec<String>> {
    if let Some(stream) = Stream::of(feed.id) {
        return Some(stream.columns().into_iter().map(|c| c.key).collect());
    }
    snapshot
        .filter(|s| s.version == feed.live())
        .and_then(|s| s.frame.as_ref())
        .map(|frame| frame.columns.iter().map(|c| c.key.clone()).collect())
        .or_else(|| {
            feed::parse(spec)
                .ok()?
                .select
                .map(|select| select.columns.into_iter().map(|c| c.key).collect())
        })
}

/// Checks `widget`, saved by `owner`, against what its feeds are now: each
/// one is the owner's or the hub's own, gives every column its parts name,
/// and is shared when the widget is. What it says back is for the feeds
/// whose columns aren't known yet, and are checked as the widget is drawn
/// instead.
pub async fn checked(
    store: &dyn LibraryStore,
    owner: &str,
    widget: &WidgetSpec,
    shared: bool,
) -> Result<Vec<String>, String> {
    let ids = widget.feeds();
    let found = store.live(&ids).await.map_err(|e| library_unread(&e))?;
    let kept = store
        .snapshots(&ids)
        .await
        .map_err(|e| library_unread(&e))?;
    widget
        .parts
        .iter()
        .enumerate()
        .try_fold(Vec::new(), |mut unknown, (i, part)| {
            let at = format!("Part {}", i + 1);
            let (feed, spec) = found
                .iter()
                .find(|(e, _)| {
                    e.id == part.feed
                        && (e.owner == owner || Stream::of(e.id).is_some())
                        && e.kind == Kind::Feed
                })
                .ok_or_else(|| {
                    format!(
                        "{at} shows a feed that is neither yours nor one this hub comes with ({}).",
                        part.feed
                    )
                })?;
            if shared && !feed.shared {
                return Err(format!(
                    "A shared widget shows its feeds to everyone on this hub, and \"{}\" isn't \
                     shared. Share the feed first, or keep the widget yours.",
                    feed.name
                ));
            }
            match schema(feed, spec, kept.iter().find(|s| s.feed == feed.id)) {
                Some(columns) => {
                    if let Some(missing) = part
                        .view
                        .columns()
                        .into_iter()
                        .find(|k| !columns.iter().any(|c| c == k))
                    {
                        return Err(format!(
                            "{at} needs the column '{missing}', which \"{}\" doesn't give. It \
                             gives {}.",
                            feed.name,
                            columns.join(", ")
                        ));
                    }
                }
                None => {
                    let said = format!(
                        "\"{}\" hasn't fetched any data yet, so the columns its parts name are \
                         checked when it has.",
                        feed.name
                    );
                    if !unknown.contains(&said) {
                        unknown.push(said);
                    }
                }
            }
            Ok(unknown)
        })
}
