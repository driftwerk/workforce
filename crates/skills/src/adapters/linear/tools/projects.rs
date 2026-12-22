//! Projects, their statuses, milestones, updates (status posts) and
//! dependencies.

use eyre::Result;
use serde_json::{json, Map, Value};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

use super::spec::{
    by_id, by_id_of, create, done, filter, get, handler, input_of, list, object, optional_str,
    page, page_props, page_vars, prop, props, require_str, update, Access, Call, Entity, Field,
    Kind, Mode, Op, Ref, ToolSpec, VIEW,
};

macro_rules! project_brief {
    () => {
        "id name slugId url icon color priority status { id name type } lead { id name } startDate targetDate progress archivedAt"
    };
}

macro_rules! milestone {
    () => {
        "id name description targetDate status progress sortOrder project { id name }"
    };
}

macro_rules! project_update {
    () => {
        "id body health url createdAt editedAt archivedAt user { id name } project { id name }"
    };
}

macro_rules! relation {
    () => {
        "id type anchorType relatedAnchorType project { id name } projectMilestone { id name } relatedProject { id name } relatedProjectMilestone { id name }"
    };
}

const PROJECT_FIELDS: &[Field] = &[
    Field::new("name", "name", Kind::Text, "The project's name"),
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
        "The project's write-up (markdown)",
    ),
    Field::new(
        "team_ids",
        "teamIds",
        Kind::Ids,
        "Its teams (on create, default: the workspace's default team)",
    ),
    Field::new(
        "lead_id",
        "leadId",
        Kind::Id,
        "The lead's user id (null or \"\" clears)",
    ),
    Field::new(
        "member_ids",
        "memberIds",
        Kind::Ids,
        "Its members' user ids (replaces the list)",
    ),
    Field::new(
        "start_date",
        "startDate",
        Kind::Date,
        "Start date (null or \"\" clears)",
    ),
    Field::new(
        "target_date",
        "targetDate",
        Kind::Date,
        "Target date (null or \"\" clears)",
    ),
    Field::new(
        "status_id",
        "statusId",
        Kind::Id,
        "Its status (from linear.project_statuses_list)",
    ),
    Field::new("priority", "priority", Kind::Priority, "Priority"),
    Field::new("icon", "icon", Kind::Text, "Icon name or emoji"),
    Field::new("color", "color", Kind::Text, "Hex colour, e.g. #5E6AD2"),
    Field::new(
        "label_ids",
        "labelIds",
        Kind::Ids,
        "Project label ids (replaces the list)",
    ),
];

const MILESTONE_CREATE_FIELDS: &[Field] = &[
    Field::new("project_id", "projectId", Kind::Id, "The project's id"),
    Field::new("name", "name", Kind::Text, "The milestone's name"),
    Field::new(
        "description",
        "description",
        Kind::Markdown,
        "What it marks (markdown)",
    ),
    Field::new("target_date", "targetDate", Kind::Date, "Its target date"),
    Field::new(
        "sort_order",
        "sortOrder",
        Kind::Number,
        "Its place among the project's milestones",
    ),
];

const MILESTONE_UPDATE_FIELDS: &[Field] = &[
    Field::new("name", "name", Kind::Text, "The milestone's name"),
    Field::new(
        "description",
        "description",
        Kind::Markdown,
        "What it marks (markdown)",
    ),
    Field::new(
        "target_date",
        "targetDate",
        Kind::Date,
        "Its target date (null or \"\" clears)",
    ),
    Field::new(
        "sort_order",
        "sortOrder",
        Kind::Number,
        "Its place among the project's milestones",
    ),
    Field::new(
        "project_id",
        "projectId",
        Kind::Id,
        "Move it to this project",
    ),
];

const HEALTH: Kind = Kind::Choice(&["onTrack", "atRisk", "offTrack"]);

const UPDATE_CREATE_FIELDS: &[Field] = &[
    Field::new("project_id", "projectId", Kind::Id, "The project's id"),
    Field::new("body", "body", Kind::Markdown, "The update (markdown)"),
    Field::new("health", "health", HEALTH, "How the project is doing"),
];

const UPDATE_EDIT_FIELDS: &[Field] = &[
    Field::new("body", "body", Kind::Markdown, "The update (markdown)"),
    Field::new("health", "health", HEALTH, "How the project is doing"),
];

const ANCHOR: Kind = Kind::Choice(&["start", "end", "milestone"]);

const RELATION_FIELDS: &[Field] = &[
    Field::new(
        "project_id",
        "projectId",
        Kind::Id,
        "The source project's id",
    ),
    Field::new(
        "anchor_type",
        "anchorType",
        ANCHOR,
        "Where on the source it attaches: its start date, its target date (end) or a milestone",
    ),
    Field::new(
        "project_milestone_id",
        "projectMilestoneId",
        Kind::Id,
        "The source's milestone, with anchor_type milestone",
    ),
    Field::new(
        "related_project_id",
        "relatedProjectId",
        Kind::Id,
        "The target project's id",
    ),
    Field::new(
        "related_anchor_type",
        "relatedAnchorType",
        ANCHOR,
        "Where on the target it attaches",
    ),
    Field::new(
        "related_project_milestone_id",
        "relatedProjectMilestoneId",
        Kind::Id,
        "The target's milestone, with related_anchor_type milestone",
    ),
];

const RELATION_REQUIRED: &[&str] = &[
    "project_id",
    "anchor_type",
    "related_project_id",
    "related_anchor_type",
];

const PROJECT_CREATE: Op = Op::new(
    "projectCreate",
    &[("input", "ProjectCreateInput!")],
    concat!("project { ", project_brief!(), " }"),
);

const PROJECT_STATUSES: Op = Op::new(
    "projectStatuses",
    &[
        ("first", "Int!"),
        ("after", "String"),
        ("includeArchived", "Boolean"),
    ],
    page_of!("id name type color description position indefinite archivedAt"),
);

const RELATION_CREATE: Op = Op::new(
    "projectRelationCreate",
    &[("input", "ProjectRelationCreateInput!")],
    concat!("projectRelation { ", relation!(), " }"),
);

const DELETE_REASON: &str =
    "Deleting a Linear project moves it to the trash, so a person approves it first.";

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a project",
    many: "delete {n} projects",
    fields: &[FieldSpec::new("Project", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..VIEW
};

pub(super) fn specs() -> Vec<ToolSpec> {
    let project = Ref::Url(Entity::Project);
    vec![
        list(
            "linear.project_list",
            "List projects with their ids, status, lead, dates and progress. Filter by team, status type, initiative or name.",
            Op::new(
                "projects",
                &[
                    ("first", "Int!"),
                    ("after", "String"),
                    ("includeArchived", "Boolean"),
                    ("filter", "ProjectFilter"),
                ],
                page_of!("id name description slugId icon color priority status { id name type } lead { id name } startDate targetDate url progress createdAt updatedAt archivedAt"),
            ),
            Map::from_iter([
                ("team_id".to_string(), prop("string", "Only this team's projects")),
                ("status_type".to_string(), json!({ "type": "string", "enum": ["backlog", "planned", "started", "paused", "completed", "canceled"], "description": "Only projects whose status is of this type" })),
                ("initiative_id".to_string(), prop("string", "Only this initiative's projects")),
                ("name".to_string(), prop("string", "Only projects whose name contains this")),
            ]),
            (50, 100),
            projects_filter,
            "projects",
        ),
        get(
            "linear.project_get",
            "Get a project by id, slug or URL: its write-up, status, lead, members, teams, labels, milestones, dependencies both ways, initiatives and latest update.",
            Op::new(
                "project",
                &[("id", "String!")],
                concat!(
                    "id name description content slugId url icon color priority priorityLabel health status { id name type } ",
                    "lead { id name email } members { nodes { id name } } teams { nodes { id key name } } labels { nodes { id name } } ",
                    "startDate targetDate progress createdAt updatedAt completedAt canceledAt archivedAt trashed ",
                    "projectMilestones { nodes { id name description targetDate status progress sortOrder } } ",
                    "relations { nodes { ", relation!(), " } } inverseRelations { nodes { ", relation!(), " } } ",
                    "initiatives { nodes { id name } } lastUpdate { id health body createdAt }"
                ),
            ),
            project,
            "project",
        ),
        ToolSpec::new(
            "linear.project_create",
            "Create a project in one or more teams (the default team when team_ids is left out). Add tickets to it with linear.issue_bulk_update project_id.",
            Access::Writes,
            object(props(PROJECT_FIELDS), &["name"]),
            handler(|call: Call| async move {
                require_str(&call.input, "name")?;
                let mut input = input_of(PROJECT_FIELDS, &call.input, Mode::Create)?;
                if !input.contains_key("teamIds") {
                    input.insert("teamIds".to_string(), json!([call.team()?]));
                }
                Ok(done("project", PROJECT_CREATE.mutate(&call.client, json!({ "input": input })).await?))
            }),
        ),
        update(
            "linear.project_update",
            "Change a project: name, summary, write-up, teams, lead, members, dates, status, priority, icon, colour or labels. To post a status update with its health, use linear.project_update_create.",
            Op::new(
                "projectUpdate",
                &[("id", "String!"), ("input", "ProjectUpdateInput!")],
                concat!("project { ", project_brief!(), " }"),
            ),
            project,
            PROJECT_FIELDS,
            "project",
        ),
        by_id(
            "linear.project_archive",
            "Archive a project; undo with linear.project_unarchive.",
            Access::Writes,
            Op::new("projectArchive", &[("id", "String!")], concat!("entity { ", project_brief!(), " }")),
            project,
            "project",
        ),
        by_id(
            "linear.project_unarchive",
            "Restore an archived project, or a deleted one from the trash.",
            Access::Writes,
            Op::new("projectUnarchive", &[("id", "String!")], concat!("entity { ", project_brief!(), " }")),
            project,
            "project",
        ),
        by_id(
            "linear.project_delete",
            "Delete a project: it goes to the trash, where linear.project_unarchive restores it.",
            Access::Asks(DELETE_REASON),
            Op::new("projectDelete", &[("id", "String!")], concat!("entity { ", project_brief!(), " }")),
            project,
            "project",
        )
        .viewed(DELETE_VIEW),
        ToolSpec::new(
            "linear.project_statuses_list",
            "List the workspace's project statuses (Backlog, Planned, In Progress, ...) with their ids and types, for a project's status_id.",
            Access::Reads,
            object(page_props(50, 100), &[]),
            handler(|call: Call| async move {
                let variables = Value::Object(page_vars(&call.input, 50, 100));
                Ok(page(&PROJECT_STATUSES.query(&call.client, variables).await?, "statuses"))
            }),
        ),
        create(
            "linear.project_milestone_create",
            "Add a milestone to a project. Put tickets in it with linear.issue_bulk_update project_milestone_id.",
            Op::new(
                "projectMilestoneCreate",
                &[("input", "ProjectMilestoneCreateInput!")],
                concat!("projectMilestone { ", milestone!(), " }"),
            ),
            MILESTONE_CREATE_FIELDS,
            &["project_id", "name"],
            "milestone",
        ),
        update(
            "linear.project_milestone_update",
            "Change a milestone's name, description, target date or order, or move it to another project (milestone ids come from linear.project_get).",
            Op::new(
                "projectMilestoneUpdate",
                &[("id", "String!"), ("input", "ProjectMilestoneUpdateInput!")],
                concat!("projectMilestone { ", milestone!(), " }"),
            ),
            Ref::Id("milestone"),
            MILESTONE_UPDATE_FIELDS,
            "milestone",
        ),
        by_id(
            "linear.project_milestone_delete",
            "Delete a project milestone; its tickets stay in the project.",
            Access::Writes,
            Op::new("projectMilestoneDelete", &[("id", "String!")], "entityId"),
            Ref::Id("milestone"),
            "deleted",
        ),
        list(
            "linear.project_updates_list",
            "List project updates (status posts), newest first, with their health and text; filter by project.",
            Op::new(
                "projectUpdates",
                &[
                    ("first", "Int!"),
                    ("after", "String"),
                    ("includeArchived", "Boolean"),
                    ("filter", "ProjectUpdateFilter"),
                ],
                page_of!(project_update!()),
            ),
            Map::from_iter([("project_id".to_string(), prop("string", "Only this project's updates"))]),
            (25, 100),
            |call: &Call| Ok(filter([by_id_of(&call.input, "project_id", "project")])),
            "updates",
        ),
        create(
            "linear.project_update_create",
            "Post a project update (status post): what happened, and its health (onTrack, atRisk, offTrack).",
            Op::new(
                "projectUpdateCreate",
                &[("input", "ProjectUpdateCreateInput!")],
                concat!("projectUpdate { ", project_update!(), " }"),
            ),
            UPDATE_CREATE_FIELDS,
            &["project_id", "body"],
            "update",
        ),
        update(
            "linear.project_update_edit",
            "Edit a project update's text or health (ids come from linear.project_updates_list).",
            Op::new(
                "projectUpdateUpdate",
                &[("id", "String!"), ("input", "ProjectUpdateUpdateInput!")],
                concat!("projectUpdate { ", project_update!(), " }"),
            ),
            Ref::Id("project update"),
            UPDATE_EDIT_FIELDS,
            "update",
        ),
        by_id(
            "linear.project_update_archive",
            "Archive (remove) a project update; undo with linear.project_update_unarchive.",
            Access::Writes,
            Op::new("projectUpdateArchive", &[("id", "String!")], "entity { id health url archivedAt }"),
            Ref::Id("project update"),
            "update",
        ),
        by_id(
            "linear.project_update_unarchive",
            "Restore an archived project update.",
            Access::Writes,
            Op::new("projectUpdateUnarchive", &[("id", "String!")], "entity { id health url archivedAt }"),
            Ref::Id("project update"),
            "update",
        ),
        ToolSpec::new(
            "linear.project_relation_create",
            "Make one project depend on another: a dependency from the source project at anchor_type (start, end or a milestone) to the target project at related_anchor_type.",
            Access::Writes,
            object(props(RELATION_FIELDS), RELATION_REQUIRED),
            handler(|call: Call| async move {
                RELATION_REQUIRED
                    .iter()
                    .try_for_each(|k| require_str(&call.input, k).map(drop))?;
                let mut input = input_of(RELATION_FIELDS, &call.input, Mode::Create)?;
                input.insert("type".to_string(), json!("dependency"));
                Ok(done("relation", RELATION_CREATE.mutate(&call.client, json!({ "input": input })).await?))
            }),
        ),
        by_id(
            "linear.project_relation_delete",
            "Remove a dependency between projects (relation ids come from linear.project_get).",
            Access::Writes,
            Op::new("projectRelationDelete", &[("id", "String!")], "entityId"),
            Ref::Id("project relation"),
            "deleted",
        ),
    ]
}

fn projects_filter(call: &Call) -> Result<Value> {
    let input = &call.input;
    Ok(filter([
        optional_str(input, "team_id")
            .map(|id| ("accessibleTeams", json!({ "some": { "id": { "eq": id } } }))),
        optional_str(input, "status_type").map(|t| ("status", json!({ "type": { "eq": t } }))),
        optional_str(input, "initiative_id")
            .map(|id| ("initiatives", json!({ "some": { "id": { "eq": id } } }))),
        optional_str(input, "name").map(|n| ("name", json!({ "containsIgnoreCase": n }))),
    ]))
}
