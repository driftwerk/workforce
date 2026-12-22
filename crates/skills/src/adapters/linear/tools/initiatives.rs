//! Initiatives and the projects in them.

use eyre::{eyre, Result};
use futures::future::try_join_all;
use serde_json::{json, Map, Value};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

use super::spec::{
    by_id, by_id_of, create, filter, get, handler, ids_prop, list, list_or_empty, object,
    optional_str, prop, update, Access, Call, Entity, Field, Kind, Op, Ref, ToolSpec, VIEW,
};

macro_rules! initiative_brief {
    () => {
        "id name slugId url status icon color targetDate archivedAt owner { id name }"
    };
}

const STATUSES: &[&str] = &["Planned", "Active", "Completed", "Proposed", "Canceled"];

const INITIATIVE_FIELDS: &[Field] = &[
    Field::new("name", "name", Kind::Text, "The initiative's name"),
    Field::new(
        "description",
        "description",
        Kind::Text,
        "A one-line summary",
    ),
    Field::new(
        "content",
        "content",
        Kind::Markdown,
        "Its write-up (markdown)",
    ),
    Field::new(
        "owner_id",
        "ownerId",
        Kind::Id,
        "The owner's user id (null or \"\" clears)",
    ),
    Field::new("status", "status", Kind::Choice(STATUSES), "Its status"),
    Field::new(
        "target_date",
        "targetDate",
        Kind::Date,
        "Target date (null or \"\" clears)",
    ),
    Field::new("priority", "priority", Kind::Priority, "Priority"),
    Field::new("icon", "icon", Kind::Text, "Icon name or emoji"),
    Field::new("color", "color", Kind::Text, "Hex colour"),
];

const LINK_CREATE: Op = Op::new(
    "initiativeToProjectCreate",
    &[("input", "InitiativeToProjectCreateInput!")],
    "initiativeToProject { id project { id name } }",
);

const LINK_DELETE: Op = Op::new(
    "initiativeToProjectDelete",
    &[("id", "String!")],
    "entityId",
);

const PROJECT_LINKS: Op = Op::new(
    "project",
    &[("id", "String!")],
    "id name initiativeToProjects { nodes { id initiative { id } } }",
);

const DELETE_REASON: &str =
    "Deleting a Linear initiative moves it to the trash, so a person approves it first.";

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete an initiative",
    many: "delete {n} initiatives",
    fields: &[FieldSpec::new("Initiative", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..VIEW
};

pub(super) fn specs() -> Vec<ToolSpec> {
    let initiative = Ref::Url(Entity::Initiative);
    vec![
        list(
            "linear.initiatives_list",
            "List initiatives with their ids, status, owner and target date. Filter by status, owner or name.",
            Op::new(
                "initiatives",
                &[
                    ("first", "Int!"),
                    ("after", "String"),
                    ("includeArchived", "Boolean"),
                    ("filter", "InitiativeFilter"),
                ],
                page_of!(initiative_brief!()),
            ),
            Map::from_iter([
                ("status".to_string(), json!({ "type": "string", "enum": STATUSES, "description": "Only initiatives with this status" })),
                ("owner_id".to_string(), prop("string", "Only this person's initiatives")),
                ("name".to_string(), prop("string", "Only initiatives whose name contains this")),
            ]),
            (50, 100),
            initiatives_filter,
            "initiatives",
        ),
        get(
            "linear.initiative_get",
            "Get an initiative by id, slug or URL: its write-up, status, owner, projects, documents and latest update.",
            Op::new(
                "initiative",
                &[("id", "String!")],
                concat!(
                    "id name description content slugId url status icon color priority health targetDate startedAt completedAt archivedAt trashed ",
                    "owner { id name } projects { nodes { id name status { name type } } } documents { nodes { id title url } } ",
                    "lastUpdate { id health body createdAt }"
                ),
            ),
            initiative,
            "initiative",
        ),
        create(
            "linear.initiative_create",
            "Create an initiative. Put projects in it with linear.initiative_projects_update.",
            Op::new(
                "initiativeCreate",
                &[("input", "InitiativeCreateInput!")],
                concat!("initiative { ", initiative_brief!(), " }"),
            ),
            INITIATIVE_FIELDS,
            &["name"],
            "initiative",
        ),
        update(
            "linear.initiative_update",
            "Change an initiative's name, summary, write-up, owner, status, target date, priority, icon or colour.",
            Op::new(
                "initiativeUpdate",
                &[("id", "String!"), ("input", "InitiativeUpdateInput!")],
                concat!("initiative { ", initiative_brief!(), " }"),
            ),
            initiative,
            INITIATIVE_FIELDS,
            "initiative",
        ),
        by_id(
            "linear.initiative_archive",
            "Archive an initiative; undo with linear.initiative_unarchive.",
            Access::Writes,
            Op::new("initiativeArchive", &[("id", "String!")], concat!("entity { ", initiative_brief!(), " }")),
            initiative,
            "initiative",
        ),
        by_id(
            "linear.initiative_unarchive",
            "Restore an archived initiative, or a deleted one from the trash.",
            Access::Writes,
            Op::new("initiativeUnarchive", &[("id", "String!")], concat!("entity { ", initiative_brief!(), " }")),
            initiative,
            "initiative",
        ),
        by_id(
            "linear.initiative_delete",
            "Delete an initiative: it goes to the trash, where linear.initiative_unarchive restores it. Its projects stay.",
            Access::Asks(DELETE_REASON),
            Op::new("initiativeDelete", &[("id", "String!")], "entityId"),
            initiative,
            "deleted",
        )
        .viewed(DELETE_VIEW),
        ToolSpec::new(
            "linear.initiative_projects_update",
            "Add projects to an initiative or take them out (project ids come from linear.project_list).",
            Access::Writes,
            object(
                Map::from_iter([
                    ("id".to_string(), initiative.prop()),
                    ("add".to_string(), ids_prop("Project ids to add")),
                    ("remove".to_string(), ids_prop("Project ids to take out")),
                ]),
                &["id"],
            ),
            handler(move |call: Call| async move {
                let add = list_or_empty(&call.input, "add")?;
                let remove = list_or_empty(&call.input, "remove")?;
                if add.is_empty() && remove.is_empty() {
                    return Err(eyre!("Give the projects to add or remove"));
                }
                if let Some(both) = add.iter().find(|p| remove.contains(p)) {
                    return Err(eyre!("Project '{both}' can't be both added and removed"));
                }
                let id = initiative.resolve(&call.client, &call.input).await?;
                let links = try_join_all(remove.iter().map(|project| link_of(&call, &id, project))).await?;
                let added = try_join_all(add.iter().map(|project| {
                    LINK_CREATE.mutate(
                        &call.client,
                        json!({ "input": { "initiativeId": id, "projectId": project } }),
                    )
                }))
                .await?;
                let client = &call.client;
                let removed = try_join_all(links.into_iter().map(|(link, project)| async move {
                    LINK_DELETE.mutate(client, json!({ "id": link })).await.map(|_| project)
                }))
                .await?;
                Ok(json!({ "success": true, "added": added, "removed": removed }))
            }),
        ),
    ]
}

/// The link that puts `project` in initiative `id`, and the project as
/// Linear names it.
async fn link_of(call: &Call, id: &str, project: &str) -> Result<(String, Value)> {
    let found = PROJECT_LINKS
        .query(&call.client, json!({ "id": project }))
        .await?;
    let link = found["initiativeToProjects"]["nodes"]
        .as_array()
        .and_then(|links| {
            links
                .iter()
                .find(|l| l["initiative"]["id"].as_str() == Some(id))
        })
        .and_then(|l| l["id"].as_str())
        .map(str::to_string)
        .ok_or_else(|| eyre!("Project '{project}' isn't in that initiative"))?;
    Ok((link, json!({ "id": found["id"], "name": found["name"] })))
}

fn initiatives_filter(call: &Call) -> Result<Value> {
    let input = &call.input;
    Ok(filter([
        optional_str(input, "status").map(|s| ("status", json!({ "eq": s }))),
        by_id_of(input, "owner_id", "owner"),
        optional_str(input, "name").map(|n| ("name", json!({ "containsIgnoreCase": n }))),
    ]))
}
