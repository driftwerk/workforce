//! Delivering rows a tool fetched server-side without them entering the
//! model's context: as a spreadsheet for the conversation, or staged as a
//! `tabular_artifact` for `data.query` and `export_xlsx`.

use std::sync::Arc;

use serde_json::{json, Value};
use workforce_agent::artifacts::{
    global_store, stage_table, staged_to_output, ArtifactBody, ArtifactDescriptor, ArtifactStore,
    ContentType, DEFAULT_INLINE_THRESHOLD,
};
use workforce_agent::export::{
    build_xlsx, xlsx_filename, Cell, ColFormat, Column, Sheet, Table, XLSX_MIME,
};
use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::tools::image_gen::GENERATED_IMAGES_KEY;

/// The tools that deliver through an export: each needs an agent in scope
/// and the hub's artifact store, so a host without them leaves them out.
pub const TOOLS: &[&str] = &[
    #[cfg(feature = "datadog")]
    crate::adapters::datadog::tools::LOGS_EXPORT.tool,
    #[cfg(feature = "grafana")]
    crate::adapters::grafana::loki::EXPORT.tool,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Xlsx,
    Artifact,
}

impl Format {
    pub const SCHEMA_DESCRIPTION: &'static str =
        "xlsx (default) delivers a spreadsheet; artifact stages a tabular_artifact for data.query.";

    pub fn from_input(input: &Value) -> Result<Self, String> {
        match input["format"].as_str().unwrap_or("xlsx") {
            "xlsx" => Ok(Self::Xlsx),
            "artifact" => Ok(Self::Artifact),
            _ => Err("`format` must be \"xlsx\" or \"artifact\"".to_string()),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Xlsx => "xlsx",
            Self::Artifact => "artifact",
        }
    }
}

/// Where an export lands: the agent in scope and its artifact store, checked
/// before anything is fetched.
pub struct Destination {
    agent_id: String,
    store: Arc<dyn ArtifactStore>,
}

impl Destination {
    pub fn current() -> Result<Self, String> {
        let agent_id = CURRENT_AGENT_ID
            .try_with(|v| v.clone())
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("no agent context in scope; cannot stage the export")?;
        let store =
            global_store().ok_or("artifact store is not configured; cannot stage the export")?;
        Ok(Self { agent_id, store })
    }
}

/// What is being exported: the producing tool, the row columns, the
/// spreadsheet's sheet and file stem, and what one row is called.
pub struct Export<'a> {
    pub tool: &'a str,
    pub columns: &'a [&'a str],
    pub sheet: &'a str,
    pub file_stem: &'a str,
    pub noun: &'a str,
}

impl Export<'_> {
    /// The rows as a sheet with one text-or-number column per field.
    pub fn table(&self, rows: &[Value]) -> Table {
        Table {
            columns: self
                .columns
                .iter()
                .map(|c| Column::new(*c, *c, ColFormat::General))
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    self.columns
                        .iter()
                        .map(|c| Cell::from_json(row.get(*c).unwrap_or(&Value::Null)))
                        .collect()
                })
                .collect(),
        }
    }

    /// Deliver `rows` to `to` in `format`; `cap_note` is appended to the
    /// note when the rows were truncated.
    pub fn deliver(
        &self,
        to: &Destination,
        format: Format,
        rows: Vec<Value>,
        cap_note: &str,
    ) -> Result<Value, String> {
        match format {
            Format::Artifact => self.stage(to, rows, cap_note),
            Format::Xlsx => self.spreadsheet(to, rows, cap_note),
        }
    }

    fn stage(&self, to: &Destination, rows: Vec<Value>, cap_note: &str) -> Result<Value, String> {
        let columns = self.columns.iter().map(|s| s.to_string()).collect();
        let staged = stage_table(
            to.store.as_ref(),
            &to.agent_id,
            self.tool,
            Some(columns),
            rows,
            DEFAULT_INLINE_THRESHOLD,
        )
        .map_err(|e| format!("failed to stage {}: {e}", self.noun))?;
        let mut output = staged_to_output(staged, self.tool);
        if let Some(obj) = output.as_object_mut() {
            obj.insert(
                "note".to_string(),
                json!(format!(
                    "{} staged out of context. Slice/aggregate with data.query or export \
                     with export_xlsx(artifact_id=...). Do not re-fetch or page through \
                     them.{cap_note}",
                    capitalised(self.noun)
                )),
            );
        }
        Ok(output)
    }

    fn spreadsheet(
        &self,
        to: &Destination,
        rows: Vec<Value>,
        cap_note: &str,
    ) -> Result<Value, String> {
        let row_count = rows.len();
        let bytes = build_xlsx(&[Sheet::new(self.sheet, self.table(&rows))])
            .map_err(|e| format!("failed to build the spreadsheet: {e}"))?;
        let size = bytes.len();
        let filename = xlsx_filename(None, self.file_stem);
        let descriptor = ArtifactDescriptor {
            row_count: Some(row_count),
            ..ArtifactDescriptor::from_context(
                self.tool,
                ContentType::OctetStream,
                to.agent_id.clone(),
            )
        };
        let handle = to
            .store
            .write(&to.agent_id, descriptor, ArtifactBody::Bytes(bytes))
            .map_err(|e| format!("failed to stage the spreadsheet for delivery: {e}"))?;
        Ok(json!({
            GENERATED_IMAGES_KEY: [ {
                "artifact_id": handle.id.as_str(),
                "media_type": XLSX_MIME,
                "filename": filename,
                "bytes": size,
            } ],
            "rows": row_count,
            "filename": filename,
            "note": format!(
                "Spreadsheet generated ({row_count} {}) and being delivered to this \
                 conversation as a downloadable .xlsx automatically — it happens outside \
                 your context, so you will NOT see the file. This is expected, NOT a \
                 failure: do not re-fetch the {} or try to read or verify the file. Just \
                 tell the user it is ready.{cap_note}",
                self.noun, self.noun
            ),
        }))
    }
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use workforce_agent::artifacts::{ArtifactId, FsArtifactStore};

    use super::*;

    const LINES: Export<'static> = Export {
        tool: "example.export",
        columns: &["time", "line"],
        sheet: "Lines",
        file_stem: "example-lines",
        noun: "lines",
    };

    fn destination() -> (Destination, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let store: Arc<dyn ArtifactStore> = FsArtifactStore::new(dir.path().to_path_buf()).unwrap();
        (
            Destination {
                agent_id: "agent-a".into(),
                store,
            },
            dir,
        )
    }

    fn rows(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| json!({ "time": i, "line": format!("line {i}"), "extra": true }))
            .collect()
    }

    #[test]
    fn a_format_defaults_to_xlsx_and_refuses_others() {
        assert_eq!(Format::from_input(&json!({})).unwrap(), Format::Xlsx);
        assert_eq!(
            Format::from_input(&json!({ "format": "artifact" })).unwrap(),
            Format::Artifact
        );
        assert!(Format::from_input(&json!({ "format": "csv" })).is_err());
    }

    #[test]
    fn the_table_keeps_only_its_columns_in_order() {
        let table = LINES.table(&rows(2));
        let keys: Vec<&str> = table.columns.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["time", "line"]);
        assert_eq!(table.rows[1][1], Cell::Text("line 1".into()));
    }

    #[test]
    fn staged_rows_are_an_artifact_with_a_note() {
        let (to, _dir) = destination();
        let output = LINES
            .deliver(&to, Format::Artifact, rows(500), " Truncated.")
            .unwrap();
        assert_eq!(output["kind"], "tabular_artifact");
        assert_eq!(output["rows"], 500);
        assert!(output["note"]
            .as_str()
            .unwrap()
            .starts_with("Lines staged out of context."));
        assert!(output["note"].as_str().unwrap().ends_with(" Truncated."));
        let id = ArtifactId::parse(output["artifact_id"].as_str().unwrap()).unwrap();
        let ArtifactBody::Json(Value::Array(stored)) = to.store.read("agent-a", &id).unwrap()
        else {
            panic!("expected rows");
        };
        assert_eq!(stored[0]["line"], "line 0");
    }

    #[test]
    fn a_spreadsheet_is_handed_to_the_conversation() {
        let (to, _dir) = destination();
        let output = LINES.deliver(&to, Format::Xlsx, rows(3), "").unwrap();
        assert_eq!(output["rows"], 3);
        let file = &output[GENERATED_IMAGES_KEY][0];
        assert_eq!(file["media_type"], XLSX_MIME);
        assert!(file["filename"].as_str().unwrap().contains("example-lines"));
        assert!(output["note"].as_str().unwrap().contains("(3 lines)"));
    }
}
