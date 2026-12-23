//! A feed's data as widgets read it: typed columns and rows of plain cells,
//! taken from whatever a tool answered by JSON pointers.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_COLUMNS: usize = 40;
pub const MAX_ROWS: usize = 2000;
pub const MAX_BYTES: usize = 512 * 1024;
pub const MAX_LABEL: usize = 80;
const MAX_KEY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Text,
    Number,
    Date,
    Bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: ColumnType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nulled: usize,
}

const fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectColumn {
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(rename = "type")]
    pub kind: ColumnType,
    #[serde(default)]
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Select {
    #[serde(default)]
    pub rows: String,
    pub columns: Vec<SelectColumn>,
}

impl Select {
    pub fn validate(&self) -> Result<(), String> {
        pointer(&self.rows, "rows")?;
        columns_ok(
            self.columns
                .iter()
                .map(|c| (c.key.as_str(), c.label.as_deref())),
        )?;
        self.columns
            .iter()
            .try_for_each(|c| pointer(&c.at, &format!("the column '{}'", c.key)))
    }

    fn columns(&self) -> Vec<Column> {
        self.columns
            .iter()
            .map(|c| Column {
                key: c.key.clone(),
                label: c.label.clone().unwrap_or_else(|| c.key.clone()),
                kind: c.kind,
            })
            .collect()
    }
}

fn pointer(at: &str, what: &str) -> Result<(), String> {
    match at.is_empty() || at.starts_with('/') {
        true => Ok(()),
        false => Err(format!(
            "The place to read {what} from must be a JSON pointer like \"/data/items\", not \"{at}\"."
        )),
    }
}

fn columns_ok<'a>(columns: impl Iterator<Item = (&'a str, Option<&'a str>)>) -> Result<(), String> {
    let columns: Vec<_> = columns.collect();
    if columns.is_empty() {
        return Err("A feed needs at least one column.".into());
    }
    if columns.len() > MAX_COLUMNS {
        return Err(format!(
            "A feed has at most {MAX_COLUMNS} columns; this one has {}.",
            columns.len()
        ));
    }
    columns.iter().enumerate().try_for_each(|(i, (key, label))| {
        let well_formed = !key.is_empty()
            && key.len() <= MAX_KEY
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !well_formed {
            return Err(format!(
                "A column's key is letters, digits and _ only, up to {MAX_KEY} of them; \"{key}\" isn't."
            ));
        }
        if label.is_some_and(|l| l.chars().count() > MAX_LABEL) {
            return Err(format!(
                "The column '{key}' has a label over {MAX_LABEL} characters."
            ));
        }
        match columns[..i].iter().any(|(k, _)| k == key) {
            true => Err(format!("Two columns are called '{key}'.")),
            false => Ok(()),
        }
    })
}

/// The frame `answer` gives through `select`, or `answer` itself when it is
/// a frame already.
pub fn take(answer: &Value, select: Option<&Select>) -> Result<Frame, String> {
    match select {
        Some(select) => Ok(selected(answer, select)),
        None => given(answer),
    }
}

fn selected(answer: &Value, select: &Select) -> Frame {
    let columns = select.columns();
    let rows = answer
        .pointer(&select.rows)
        .map(|found| match found {
            Value::Array(rows) => rows.clone(),
            other => vec![other.clone()],
        })
        .unwrap_or_default();
    let raw = rows.iter().map(|row| {
        select
            .columns
            .iter()
            .map(|c| row.pointer(&c.at).cloned().unwrap_or(Value::Null))
            .collect()
    });
    built(columns, raw)
}

fn given(answer: &Value) -> Result<Frame, String> {
    #[derive(Deserialize)]
    struct Given {
        columns: Vec<Column>,
        rows: Vec<Vec<Value>>,
    }
    let given: Given = serde_json::from_value(answer.clone()).map_err(|_| {
        "The tool's answer isn't a frame ({\"columns\": [...], \"rows\": [[...]]}), so the feed \
         needs a `select` saying where its rows and columns are."
            .to_string()
    })?;
    columns_ok(
        given
            .columns
            .iter()
            .map(|c| (c.key.as_str(), Some(c.label.as_str()))),
    )?;
    let width = given.columns.len();
    Ok(built(
        given.columns,
        given.rows.into_iter().map(|mut row| {
            row.resize(width, Value::Null);
            row
        }),
    ))
}

/// A frame of `columns` from `raw` rows, each cell coerced to its column's type
/// and the rows cut at the limits.
pub fn built(columns: Vec<Column>, raw: impl Iterator<Item = Vec<Value>>) -> Frame {
    let mut nulled = 0;
    let mut bytes = serde_json::to_vec(&columns).map_or(0, |b| b.len());
    let mut rows = Vec::new();
    let mut cut = false;
    for row in raw {
        if rows.len() == MAX_ROWS {
            cut = true;
            break;
        }
        let row: Vec<Value> = row
            .into_iter()
            .zip(&columns)
            .map(|(cell, column)| {
                let typed = cell_as(&cell, column.kind);
                nulled += usize::from(typed.is_null() && !cell.is_null());
                typed
            })
            .collect();
        bytes += serde_json::to_vec(&row).map_or(0, |b| b.len()) + 1;
        if bytes > MAX_BYTES {
            cut = true;
            break;
        }
        rows.push(row);
    }
    Frame {
        columns,
        rows,
        cut,
        nulled,
    }
}

/// `cell` as a `kind` cell: null when it can't be one.
pub fn cell_as(cell: &Value, kind: ColumnType) -> Value {
    match (kind, cell) {
        (_, Value::Null) => Value::Null,
        (ColumnType::Text, Value::String(_)) => cell.clone(),
        (ColumnType::Text, Value::Number(n)) => Value::String(n.to_string()),
        (ColumnType::Text, Value::Bool(b)) => Value::String(b.to_string()),
        (ColumnType::Number, Value::Number(_)) => cell.clone(),
        (ColumnType::Number, Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or(Value::Null, Value::Number),
        (ColumnType::Bool, Value::Bool(_)) => cell.clone(),
        (ColumnType::Bool, Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" => Value::Bool(true),
            "false" | "no" => Value::Bool(false),
            _ => Value::Null,
        },
        (ColumnType::Date, Value::String(s)) => date(s).map_or(Value::Null, stamp),
        (ColumnType::Date, Value::Number(n)) => {
            n.as_f64().and_then(epoch).map_or(Value::Null, stamp)
        }
        _ => Value::Null,
    }
}

fn date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| Utc.from_utc_datetime(&d))
        })
}

/// Seconds since 1970, or milliseconds when it's too large to be seconds.
fn epoch(n: f64) -> Option<DateTime<Utc>> {
    let millis = match n.abs() >= 1e11 {
        true => n,
        false => n * 1000.0,
    };
    let millis = millis as i64;
    Utc.timestamp_millis_opt(millis).single()
}

fn stamp(at: DateTime<Utc>) -> Value {
    Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

/// What tells one frame from another: equal frames, equal fingerprints.
pub fn fingerprint(frame: &Frame) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(frame).unwrap_or_default(),
    ))
}

impl Frame {
    /// The first `n` rows, as a preview shows them.
    pub fn head(&self, n: usize) -> Self {
        Self {
            rows: self.rows.iter().take(n).cloned().collect(),
            ..self.clone()
        }
    }
}
