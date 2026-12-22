//! Documents: read whole as markdown, found by id, slug or URL, listed and
//! searched, written in a project, initiative, team, ticket or another
//! document, moved, trashed and restored.

use eyre::{eyre, Result};
use serde_json::{json, Map, Value};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

use super::spec::{
    by_id, by_id_of, changes, done, filter, get, handler, input_of, issue_ids, object,
    optional_str, page, page_props, page_vars, prop, props, require_str, with, Access, Call,
    Entity, Field, Kind, Mode, Op, Ref, ToolSpec, VIEW,
};

macro_rules! document {
    () => {
        "id slugId title icon color url createdAt updatedAt archivedAt trashed creator { id name } updatedBy { id name } project { id name } initiative { id name } team { id key name } issue { id identifier } parentDocument { id title }"
    };
}

const BODY_FIELDS: &[Field] = &[
    Field::new("title", "title", Kind::Text, "The document's title"),
    Field::new(
        "content",
        "content",
        Kind::Markdown,
        "Its whole text, in markdown (replaces the text on an update)",
    ),
    Field::new("icon", "icon", Kind::Text, "Icon name or emoji"),
    Field::new("color", "color", Kind::Text, "Hex colour of its icon"),
];

/// Where a document lives: one of these.
const PLACE_FIELDS: &[Field] = &[
    Field::new("project_id", "projectId", Kind::Id, "In this project"),
    Field::new(
        "initiative_id",
        "initiativeId",
        Kind::Id,
        "In this initiative",
    ),
    Field::new("team_id", "teamId", Kind::Id, "In this team"),
    Field::new(
        "issue_id",
        "issueId",
        Kind::Id,
        "On this ticket (e.g. 'ENG-12')",
    ),
    Field::new(
        "parent_document_id",
        "parentDocumentId",
        Kind::Id,
        "As a page under this document",
    ),
];

const PLACES: &str = "project_id, initiative_id, team_id, issue_id or parent_document_id";

const DOCUMENTS: Op = Op::new(
    "documents",
    &[
        ("first", "Int!"),
        ("after", "String"),
        ("includeArchived", "Boolean"),
        ("filter", "DocumentFilter"),
        ("orderBy", "PaginationOrderBy"),
    ],
    page_of!(document!()),
);

const SEARCH: Op = Op::new(
    "searchDocuments",
    &[
        ("term", "String!"),
        ("first", "Int!"),
        ("after", "String"),
        ("includeArchived", "Boolean"),
        ("teamId", "String"),
        ("filter", "DocumentFilter"),
    ],
    concat!(page_of!(document!()), " totalCount"),
);

const CREATE: Op = Op::new(
    "documentCreate",
    &[("input", "DocumentCreateInput!")],
    concat!("document { ", document!(), " }"),
);

const UPDATE: Op = Op::new(
    "documentUpdate",
    &[("id", "String!"), ("input", "DocumentUpdateInput!")],
    concat!("document { ", document!(), " }"),
);

const DELETE_REASON: &str =
    "Deleting a Linear document moves it and its pages to the trash, so a person approves it first.";

const CREATE_VIEW: ViewSpec = ViewSpec {
    one: "create a document",
    many: "create {n} documents",
    fields: &[
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Content", FieldKind::Text, &["/content"]),
    ],
    ..VIEW
};

const UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update a document",
    many: "update {n} documents",
    fields: &[
        FieldSpec::new("Document", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Content", FieldKind::Text, &["/content"]),
    ],
    ..VIEW
};

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a document",
    many: "delete {n} documents",
    fields: &[FieldSpec::new("Document", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..VIEW
};

pub(super) fn specs() -> Vec<ToolSpec> {
    let document = Ref::Url(Entity::Document);
    vec![
        get(
            "linear.document_get",
            "Get a document by id, slug or URL, with its whole text as markdown and where it lives.",
            Op::new("document", &[("id", "String!")], concat!("content ", document!())),
            document,
            "document",
        ),
        ToolSpec::new(
            "linear.document_list",
            "List documents, most recently changed first. Filter by project, initiative, team, creator, title or changed since.",
            Access::Reads,
            object(
                with(
                    page_props(50, 100),
                    &[
                        ("project_id", prop("string", "Only this project's documents")),
                        ("initiative_id", prop("string", "Only this initiative's documents")),
                        ("team_id", prop("string", "Only this team's documents")),
                        ("creator_id", prop("string", "Only documents this user created")),
                        ("title", prop("string", "Only documents whose title contains this")),
                        ("updated_since", prop("string", "Only documents changed since this ISO 8601 time, e.g. 2026-01-31T09:00:00Z")),
                    ],
                ),
                &[],
            ),
            handler(|call: Call| async move {
                let input = &call.input;
                let mut variables = page_vars(input, 50, 100);
                variables.extend([
                    (
                        "filter".to_string(),
                        filter([
                            by_id_of(input, "project_id", "project"),
                            by_id_of(input, "initiative_id", "initiative"),
                            by_id_of(input, "team_id", "team"),
                            by_id_of(input, "creator_id", "creator"),
                            optional_str(input, "title").map(|t| ("title", json!({ "containsIgnoreCase": t }))),
                            optional_str(input, "updated_since").map(|t| ("updatedAt", json!({ "gte": t }))),
                        ]),
                    ),
                    ("orderBy".to_string(), json!("updatedAt")),
                ]);
                Ok(page(&DOCUMENTS.query(&call.client, Value::Object(variables)).await?, "documents"))
            }),
        ),
        ToolSpec::new(
            "linear.document_search",
            "Search documents by their title and text. Narrow by team, project or initiative.",
            Access::Reads,
            object(
                with(
                    page_props(25, 100),
                    &[
                        ("query", prop("string", "What to search for")),
                        ("team_id", prop("string", "Only this team's documents")),
                        ("project_id", prop("string", "Only this project's documents")),
                        ("initiative_id", prop("string", "Only this initiative's documents")),
                    ],
                ),
                &["query"],
            ),
            handler(|call: Call| async move {
                let input = &call.input;
                let term = require_str(input, "query")?.to_string();
                let mut variables = page_vars(input, 25, 100);
                variables.extend([
                    ("term".to_string(), json!(term)),
                    ("teamId".to_string(), json!(optional_str(input, "team_id"))),
                    (
                        "filter".to_string(),
                        filter([
                            by_id_of(input, "project_id", "project"),
                            by_id_of(input, "initiative_id", "initiative"),
                        ]),
                    ),
                ]);
                let found = SEARCH.query(&call.client, Value::Object(variables)).await?;
                let mut answer = page(&found, "documents");
                answer["query"] = json!(term);
                answer["total"] = found["totalCount"].clone();
                Ok(answer)
            }),
        ),
        ToolSpec::new(
            "linear.document_create",
            "Write a new document in exactly one place: a project, an initiative, a team, a ticket, or as a page under another document.",
            Access::Writes,
            object(
                [BODY_FIELDS, PLACE_FIELDS].into_iter().map(props).fold(Map::new(), |mut all, p| {
                    all.extend(p);
                    all
                }),
                &["title"],
            ),
            handler(|call: Call| async move {
                require_str(&call.input, "title")?;
                let mut input = input_of(BODY_FIELDS, &call.input, Mode::Create)?;
                input.extend(place(&call, Mode::Create).await?.ok_or_else(|| eyre!("Say where it goes: one of {PLACES}"))?);
                Ok(done("document", CREATE.mutate(&call.client, json!({ "input": input })).await?))
            }),
        )
        .viewed(CREATE_VIEW),
        ToolSpec::new(
            "linear.document_update",
            "Change a document's title, text (markdown, replacing the whole text), icon or colour, or move it to another project, initiative, team, ticket or parent document.",
            Access::Writes,
            object(
                [BODY_FIELDS, PLACE_FIELDS]
                    .into_iter()
                    .map(props)
                    .fold(Map::from_iter([("id".to_string(), document.prop())]), |mut all, p| {
                        all.extend(p);
                        all
                    }),
                &["id"],
            ),
            handler(move |call: Call| async move {
                let moved = place(&call, Mode::Update).await?;
                let mut input = match moved.is_some() {
                    true => input_of(BODY_FIELDS, &call.input, Mode::Update)?,
                    false => changes(BODY_FIELDS, &call.input)
                        .map_err(|e| eyre!("{e}, or a new place: {PLACES}"))?,
                };
                input.extend(moved.unwrap_or_default());
                let id = document.resolve(&call.client, &call.input).await?;
                Ok(done("document", UPDATE.mutate(&call.client, json!({ "id": id, "input": input })).await?))
            }),
        )
        .viewed(UPDATE_VIEW),
        by_id(
            "linear.document_delete",
            "Delete a document: Linear archives it and its pages to the trash, where linear.document_unarchive restores them.",
            Access::Asks(DELETE_REASON),
            Op::new("documentDelete", &[("id", "String!")], concat!("entity { ", document!(), " }")),
            document,
            "document",
        )
        .viewed(DELETE_VIEW),
        by_id(
            "linear.document_unarchive",
            "Restore a deleted (archived) document and its pages from the trash.",
            Access::Writes,
            Op::new("documentUnarchive", &[("id", "String!")], concat!("entity { ", document!(), " }")),
            document,
            "document",
        ),
    ]
}

/// Where the call puts a document, if it names a place: at most one, and a
/// ticket by its UUID.
async fn place(call: &Call, mode: Mode) -> Result<Option<Map<String, Value>>> {
    let named = input_of(PLACE_FIELDS, &call.input, mode)?;
    let named: Map<String, Value> = named.into_iter().filter(|(_, v)| !v.is_null()).collect();
    match named.len() {
        0 => Ok(None),
        1 => {
            let (key, value) = named.into_iter().next().unwrap_or_default();
            let value = match (key.as_str(), value.as_str()) {
                ("issueId", Some(issue)) => json!(issue_ids(&call.client, &[issue.to_string()])
                    .await?
                    .remove(0)),
                _ => value,
            };
            Ok(Some(Map::from_iter([(key, value)])))
        }
        _ => Err(eyre!(
            "A document lives in one place: give only one of {PLACES}"
        )),
    }
}
