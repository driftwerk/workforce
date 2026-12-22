//! Labels and label groups, and the labels on tickets.

use eyre::{eyre, Result};
use serde_json::{json, Map, Value};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

use super::spec::{
    batch_update, by_id, create, done, filter, handler, ids_prop, list, list_or_empty, object,
    optional_str, prop, string_list, update, Access, Call, Field, Kind, Op, Ref, ToolSpec,
    BATCH_ARGS, VIEW,
};

macro_rules! label {
    () => {
        "id name color description isGroup groupType archivedAt parent { id name } team { id key name }"
    };
}

macro_rules! issue_labels {
    () => {
        "id identifier title labels { nodes { id name } }"
    };
}

const NAME: Field = Field::new("name", "name", Kind::Text, "The label's name");
const COLOR: Field = Field::new("color", "color", Kind::Text, "Hex colour, e.g. #EB5757");
const DESCRIPTION: Field = Field::new("description", "description", Kind::Text, "What it's for");
const PARENT: Field = Field::new(
    "parent_id",
    "parentId",
    Kind::Id,
    "The label group it belongs in (null on an update takes it out)",
);
const IS_GROUP: Field = Field::new(
    "is_group",
    "isGroup",
    Kind::Bool,
    "Make it a group of labels, which tickets can't carry themselves",
);
const GROUP_TYPE: Field = Field::new(
    "group_type",
    "groupType",
    Kind::Choice(&["singleSelect", "multiSelect"]),
    "For a group: whether a ticket may carry one of its labels or several",
);
const TEAM: Field = Field::new(
    "team_id",
    "teamId",
    Kind::Id,
    "The team it belongs to; left out, it is a workspace label every team can use",
);

const CREATE_FIELDS: &[Field] = &[NAME, COLOR, DESCRIPTION, TEAM, PARENT, IS_GROUP, GROUP_TYPE];
const UPDATE_FIELDS: &[Field] = &[NAME, COLOR, DESCRIPTION, PARENT, IS_GROUP, GROUP_TYPE];

const LABELS: Op = Op::new(
    "issueLabels",
    &[
        ("first", "Int!"),
        ("after", "String"),
        ("includeArchived", "Boolean"),
        ("filter", "IssueLabelFilter"),
    ],
    page_of!(label!()),
);

const ISSUE_UPDATE: Op = Op::new(
    "issueUpdate",
    &[("id", "String!"), ("input", "IssueUpdateInput!")],
    concat!("issue { ", issue_labels!(), " }"),
);

const ISSUE_BATCH_UPDATE: Op = Op::new(
    "issueBatchUpdate",
    BATCH_ARGS,
    concat!("issues { ", issue_labels!(), " }"),
);

const DELETE_REASON: &str =
    "Deleting a Linear label removes it from every ticket for good, so a person approves it first.";
const BULK_REASON: &str =
    "Changing labels on many Linear tickets at once is hard to undo, so a person approves it first.";

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a label",
    many: "delete {n} labels",
    fields: &[FieldSpec::new("Label", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..VIEW
};

const BULK_VIEW: ViewSpec = ViewSpec {
    one: "change the labels of several issues",
    many: "change the labels of several issues, {n} times",
    fields: &[
        FieldSpec::new("Issues", FieldKind::Mono, &["/identifiers"]),
        FieldSpec::new("Add", FieldKind::Mono, &["/add"]),
        FieldSpec::new("Remove", FieldKind::Mono, &["/remove"]),
        FieldSpec::new("Set", FieldKind::Mono, &["/set"]),
    ],
    ..VIEW
};

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        list(
            "linear.labels_list",
            "List ticket labels and label groups, with their ids, colours, groups and teams. Filter by team (its own labels and the workspace's), workspace labels only, a group's labels, groups only or name.",
            LABELS,
            Map::from_iter([
                ("team_id".to_string(), prop("string", "Labels this team can use: its own and the workspace's")),
                ("workspace_only".to_string(), prop("boolean", "Only workspace labels, which every team can use")),
                ("parent_id".to_string(), prop("string", "Only the labels in this group")),
                ("groups_only".to_string(), prop("boolean", "Only label groups")),
                ("name".to_string(), prop("string", "Only labels whose name contains this")),
            ]),
            (100, 250),
            labels_filter,
            "labels",
        ),
        create(
            "linear.label_create",
            "Create a ticket label or a label group, in a team or (no team_id) for the whole workspace. Put a label in a group with parent_id.",
            Op::new(
                "issueLabelCreate",
                &[("input", "IssueLabelCreateInput!")],
                concat!("issueLabel { ", label!(), " }"),
            ),
            CREATE_FIELDS,
            &["name"],
            "label",
        ),
        update(
            "linear.label_update",
            "Change a label's name, colour, description or group.",
            Op::new(
                "issueLabelUpdate",
                &[("id", "String!"), ("input", "IssueLabelUpdateInput!")],
                concat!("issueLabel { ", label!(), " }"),
            ),
            Ref::Id("label"),
            UPDATE_FIELDS,
            "label",
        ),
        by_id(
            "linear.label_retire",
            "Retire (archive) a label: it can't be added to tickets any more, but stays on the ones that have it. Retiring a group retires its labels. Undo with linear.label_restore.",
            Access::Writes,
            Op::new(
                "issueLabelRetire",
                &[("id", "String!")],
                concat!("issueLabel { ", label!(), " }"),
            ),
            Ref::Id("label"),
            "label",
        ),
        by_id(
            "linear.label_restore",
            "Restore a retired label so it can be added to tickets again.",
            Access::Writes,
            Op::new(
                "issueLabelRestore",
                &[("id", "String!")],
                concat!("issueLabel { ", label!(), " }"),
            ),
            Ref::Id("label"),
            "label",
        ),
        by_id(
            "linear.label_delete",
            "Delete a label for good: it comes off every ticket and can't be restored. To keep it on tickets but stop its use, use linear.label_retire.",
            Access::Asks(DELETE_REASON),
            Op::new("issueLabelDelete", &[("id", "String!")], "entityId"),
            Ref::Id("label"),
            "deleted",
        )
        .viewed(DELETE_VIEW),
        ToolSpec::new(
            "linear.issue_labels_update",
            "Change one ticket's labels: add some, remove some, or set exactly these (replacing the rest). Label ids come from linear.labels_list. For many tickets, use linear.issue_labels_bulk_update.",
            Access::Writes,
            object(
                change_props([("identifier", Ref::Issue.prop())]),
                &["identifier"],
            ),
            handler(|call: Call| async move {
                let input = label_change(&call.input)?;
                let id = Ref::Issue.resolve(&call.client, &call.input).await?;
                Ok(done(
                    "issue",
                    ISSUE_UPDATE
                        .mutate(&call.client, json!({ "id": id, "input": input }))
                        .await?,
                ))
            }),
        ),
        ToolSpec::new(
            "linear.issue_labels_bulk_update",
            "Change the labels of up to 50 tickets at once, all or none: add some, remove some, or set exactly these on every one.",
            Access::Asks(BULK_REASON),
            object(
                change_props([(
                    "identifiers",
                    ids_prop("The tickets, e.g. ['ENG-1', 'ENG-2'] (at most 50)"),
                )]),
                &["identifiers"],
            ),
            handler(|call: Call| async move {
                let input = label_change(&call.input)?;
                batch_update(&call, ISSUE_BATCH_UPDATE, input).await
            }),
        )
        .viewed(BULK_VIEW),
    ]
}

fn change_props<const N: usize>(target: [(&str, Value); N]) -> Map<String, Value> {
    target
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .chain([
            ("add".to_string(), ids_prop("Label ids to add")),
            ("remove".to_string(), ids_prop("Label ids to take off")),
            (
                "set".to_string(),
                ids_prop("Exactly these label ids, replacing the rest ([] removes every label); not with add or remove"),
            ),
        ])
        .collect()
}

/// The `IssueUpdateInput` a label change makes.
fn label_change(input: &Value) -> Result<Value> {
    let add = list_or_empty(input, "add")?;
    let remove = list_or_empty(input, "remove")?;
    if let Some(both) = add.iter().find(|id| remove.contains(id)) {
        return Err(eyre!("Label '{both}' can't be both added and removed"));
    }
    match (&input["set"], add.is_empty() && remove.is_empty()) {
        (Value::Null, true) => Err(eyre!("Give the labels to add, remove or set")),
        (Value::Null, false) => Ok(Value::Object(
            [("addedLabelIds", add), ("removedLabelIds", remove)]
                .into_iter()
                .filter(|(_, ids)| !ids.is_empty())
                .map(|(k, ids)| (k.to_string(), json!(ids)))
                .collect(),
        )),
        (set, true) => Ok(json!({ "labelIds": string_list(set, "set")? })),
        (_, false) => Err(eyre!(
            "'set' replaces every label, so it can't be given with 'add' or 'remove'"
        )),
    }
}

fn labels_filter(call: &Call) -> Result<Value> {
    let input = &call.input;
    let team = optional_str(input, "team_id");
    let workspace_only = input["workspace_only"].as_bool().unwrap_or(false);
    if team.is_some() && workspace_only {
        return Err(eyre!("Give team_id or workspace_only, not both"));
    }
    Ok(filter([
        team.map(|id| {
            (
                "or",
                json!([{ "team": { "id": { "eq": id } } }, { "team": { "null": true } }]),
            )
        }),
        workspace_only.then(|| ("team", json!({ "null": true }))),
        optional_str(input, "parent_id").map(|id| ("parent", json!({ "id": { "eq": id } }))),
        input["groups_only"]
            .as_bool()
            .unwrap_or(false)
            .then(|| ("isGroup", json!({ "eq": true }))),
        optional_str(input, "name").map(|n| ("name", json!({ "containsIgnoreCase": n }))),
    ]))
}
