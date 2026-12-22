//! A ticket's lifecycle (cancel, archive, trash), many tickets at once, and
//! its relations, subscribers, comments, links and cycles.

use eyre::{eyre, Result, WrapErr};
use futures::future::try_join_all;
use serde_json::{json, Map, Value};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

use super::spec::{
    batch_update, by_id, changes, done, filter, handler, ids_prop, list, object, optional_str,
    prop, props, require_str, update, with, Access, Call, Field, Kind, Op, Ref, ToolSpec,
    BATCH_ARGS, VIEW,
};

macro_rules! issue_brief {
    () => {
        "id identifier title archivedAt trashed url"
    };
}

macro_rules! comment {
    () => {
        "id body url resolvedAt resolvingUser { id name } editedAt updatedAt"
    };
}

pub(super) const DUE_DATE: Field = Field::new(
    "due_date",
    "dueDate",
    Kind::Date,
    "Due date (on an update, null or \"\" clears)",
);
pub(super) const ESTIMATE: Field = Field::new(
    "estimate",
    "estimate",
    Kind::Int,
    "Estimate in the team's points (on an update, null clears)",
);
pub(super) const CYCLE: Field = Field::new(
    "cycle_id",
    "cycleId",
    Kind::Id,
    "Cycle, from linear.cycles_list (on an update, null or \"\" clears)",
);
pub(super) const PARENT: Field = Field::new(
    "parent_id",
    "parentId",
    Kind::Id,
    "The parent ticket's UUID (the `id` linear.issue_get returns), making it a sub-issue (on an update, null or \"\" makes it top-level)",
);
pub(super) const MILESTONE: Field = Field::new(
    "project_milestone_id",
    "projectMilestoneId",
    Kind::Id,
    "Milestone of its project, from linear.project_get (on an update, null or \"\" clears)",
);
pub(super) const PROJECT: Field = Field::new(
    "project_id",
    "projectId",
    Kind::Id,
    "Project UUID to move it into (null or \"\" takes it out of its project)",
);

const BULK_FIELDS: &[Field] = &[
    Field::new(
        "state_id",
        "stateId",
        Kind::Id,
        "Workflow state (from linear.states_list)",
    ),
    Field::new("priority", "priority", Kind::Priority, "Priority"),
    Field::new(
        "assignee_id",
        "assigneeId",
        Kind::Id,
        "Assignee's user id (null or \"\" unassigns)",
    ),
    PROJECT,
    MILESTONE,
    CYCLE,
    ESTIMATE,
    DUE_DATE,
    PARENT,
];

const COMMENT_FIELDS: &[Field] = &[Field::new(
    "body",
    "body",
    Kind::Markdown,
    "The new text (markdown)",
)];

const BATCH_UPDATE: Op = Op::new(
    "issueBatchUpdate",
    BATCH_ARGS,
    "issues { id identifier title state { name } priority project { id name } projectMilestone { id name } cycle { id number } estimate dueDate parent { identifier } }",
);

const CANCEL_STATES: Op = Op::new(
    "issue",
    &[("id", "String!")],
    "id identifier team { markedAsDuplicateWorkflowState { id } states(filter: { type: { eq: \"canceled\" } }) { nodes { id name position } } }",
);

const SET_STATE: Op = Op::new(
    "issueUpdate",
    &[("id", "String!"), ("input", "IssueUpdateInput!")],
    "issue { id identifier title state { id name type } url }",
);

const COMMENT_CREATE: Op = Op::new(
    "commentCreate",
    &[("input", "CommentCreateInput!")],
    "comment { id url }",
);

const RELATIONS: Op = Op::new(
    "issue",
    &[("id", "String!")],
    "id identifier relations(first: 50) { nodes { id type relatedIssue { id identifier } } } inverseRelations(first: 50) { nodes { id type issue { id identifier } } }",
);

const RELATION_DELETE: Op = Op::new("issueRelationDelete", &[("id", "String!")], "entityId");

const SUBSCRIBERS: &str = "issue { id identifier subscribers { nodes { id name } } }";

const RELATION_TYPES: &[&str] = &["blocks", "blocked_by", "related", "duplicate", "similar"];

const DELETE_REASON: &str =
    "Deleting a Linear ticket moves it and its sub-issues to the trash, so a person approves it first.";

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete an issue",
    many: "delete {n} issues",
    fields: &[FieldSpec::new("Issue", FieldKind::Mono, &["/identifier"])],
    undo: Undo::Delete,
    ..VIEW
};

const BULK_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update several issues at once",
    many: "update several issues at once, {n} times",
    fields: &[
        FieldSpec::new("Issues", FieldKind::Mono, &["/identifiers"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
    ],
    ..VIEW
};

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec::new(
            "linear.issue_cancel",
            "Cancel a ticket: move it to its team's canceled state (or the canceled-type state_id given), then post the optional comment saying why.",
            Access::Writes,
            object(
                Map::from_iter([
                    ("identifier".to_string(), Ref::Issue.prop()),
                    ("state_id".to_string(), prop("string", "A canceled-type state of the ticket's team, when it has several (from linear.states_list)")),
                    ("comment".to_string(), prop("string", "A comment to post on it, e.g. why it was canceled (markdown)")),
                ]),
                &["identifier"],
            ),
            handler(cancel),
        ),
        by_id(
            "linear.issue_archive",
            "Archive a ticket and its sub-issues. They leave the usual lists but keep everything; undo with linear.issue_unarchive.",
            Access::Writes,
            Op::new("issueArchive", &[("id", "String!")], concat!("entity { ", issue_brief!(), " }")),
            Ref::Issue,
            "issue",
        ),
        by_id(
            "linear.issue_unarchive",
            "Restore an archived ticket, or a deleted one from the trash (within Linear's 30 days), with its sub-issues.",
            Access::Writes,
            Op::new("issueUnarchive", &[("id", "String!")], concat!("entity { ", issue_brief!(), " }")),
            Ref::Issue,
            "issue",
        ),
        by_id(
            "linear.issue_delete",
            "Delete a ticket: it and its sub-issues go to the trash, where linear.issue_unarchive restores them for 30 days. To cancel it instead, use linear.issue_cancel.",
            Access::Asks(DELETE_REASON),
            Op::new("issueDelete", &[("id", "String!")], concat!("entity { ", issue_brief!(), " }")),
            Ref::Issue,
            "issue",
        )
        .viewed(DELETE_VIEW),
        ToolSpec::new(
            "linear.issue_bulk_update",
            "Change up to 50 tickets at once, all or none: state, priority, assignee, project or milestone (add tickets to a project or take them out), cycle, estimate, due date or parent. For labels, use linear.issue_labels_bulk_update.",
            Access::Writes,
            object(
                with(
                    props(BULK_FIELDS),
                    &[("identifiers", ids_prop("The tickets, e.g. ['ENG-1', 'ENG-2'] (at most 50)"))],
                ),
                &["identifiers"],
            ),
            handler(|call: Call| async move {
                if !call.input["label_ids"].is_null() {
                    return Err(eyre!("Labels change with linear.issue_labels_bulk_update, not here"));
                }
                let input = changes(BULK_FIELDS, &call.input)?;
                batch_update(&call, BATCH_UPDATE, json!(input)).await
            }),
        )
        .viewed(BULK_UPDATE_VIEW),
        ToolSpec::new(
            "linear.issue_relation_delete",
            "Remove the relation between two tickets (made with linear.issue_link), whichever way round it was made; give type to remove only that kind.",
            Access::Writes,
            object(
                Map::from_iter([
                    ("identifier".to_string(), Ref::Issue.prop()),
                    ("related_identifier".to_string(), prop("string", "The other ticket, e.g. 'ENG-13'")),
                    ("type".to_string(), json!({ "type": "string", "enum": RELATION_TYPES, "description": "Only this kind, as seen from identifier" })),
                ]),
                &["identifier", "related_identifier"],
            ),
            handler(unlink),
        ),
        subscription(
            "linear.issue_subscribe",
            "Subscribe someone to a ticket's updates: user_id or user_email, or the connected user when neither is given.",
            "issueSubscribe",
        ),
        subscription(
            "linear.issue_unsubscribe",
            "Unsubscribe someone from a ticket's updates: user_id or user_email, or the connected user when neither is given.",
            "issueUnsubscribe",
        ),
        update(
            "linear.comment_update",
            "Edit a comment's text (comment ids come from linear.comment_list).",
            Op::new(
                "commentUpdate",
                &[("id", "String!"), ("input", "CommentUpdateInput!")],
                concat!("comment { ", comment!(), " }"),
            ),
            Ref::Id("comment"),
            COMMENT_FIELDS,
            "comment",
        ),
        by_id(
            "linear.comment_delete",
            "Delete a comment.",
            Access::Writes,
            Op::new("commentDelete", &[("id", "String!")], "entityId"),
            Ref::Id("comment"),
            "deleted",
        ),
        ToolSpec::new(
            "linear.comment_resolve",
            "Resolve a comment thread, optionally naming the comment that resolved it.",
            Access::Writes,
            object(
                Map::from_iter([
                    ("id".to_string(), Ref::Id("comment").prop()),
                    ("resolving_comment_id".to_string(), prop("string", "The reply that resolved it")),
                ]),
                &["id"],
            ),
            handler(|call: Call| async move {
                let variables = json!({
                    "id": require_str(&call.input, "id")?,
                    "resolvingCommentId": optional_str(&call.input, "resolving_comment_id"),
                });
                Ok(done(
                    "comment",
                    Op::new(
                        "commentResolve",
                        &[("id", "String!"), ("resolvingCommentId", "String")],
                        concat!("comment { ", comment!(), " }"),
                    )
                    .mutate(&call.client, variables)
                    .await?,
                ))
            }),
        ),
        by_id(
            "linear.comment_unresolve",
            "Reopen a resolved comment thread.",
            Access::Writes,
            Op::new("commentUnresolve", &[("id", "String!")], concat!("comment { ", comment!(), " }")),
            Ref::Id("comment"),
            "comment",
        ),
        ToolSpec::new(
            "linear.attachment_link",
            "Link a web page to a ticket (it shows under the ticket's links).",
            Access::Writes,
            object(
                Map::from_iter([
                    ("identifier".to_string(), Ref::Issue.prop()),
                    ("url".to_string(), prop("string", "The address to link")),
                    ("title".to_string(), prop("string", "What the link shows as")),
                ]),
                &["identifier", "url"],
            ),
            handler(|call: Call| async move {
                let url = require_str(&call.input, "url")?.to_string();
                let issue = Ref::Issue.resolve(&call.client, &call.input).await?;
                let variables = json!({
                    "issueId": issue,
                    "url": url,
                    "title": optional_str(&call.input, "title"),
                });
                Ok(done(
                    "attachment",
                    Op::new(
                        "attachmentLinkURL",
                        &[("issueId", "String!"), ("url", "String!"), ("title", "String")],
                        "attachment { id title url }",
                    )
                    .mutate(&call.client, variables)
                    .await?,
                ))
            }),
        ),
        by_id(
            "linear.attachment_delete",
            "Remove a link or attachment from a ticket (attachment ids come from linear.issue_get).",
            Access::Writes,
            Op::new("attachmentDelete", &[("id", "String!")], "entityId"),
            Ref::Id("attachment"),
            "deleted",
        ),
        list(
            "linear.cycles_list",
            "List a team's cycles (sprints) with their ids, numbers and dates, to put tickets in one with linear.issue_update or linear.issue_bulk_update.",
            Op::new(
                "cycles",
                &[
                    ("first", "Int!"),
                    ("after", "String"),
                    ("includeArchived", "Boolean"),
                    ("filter", "CycleFilter"),
                ],
                page_of!("id number name description startsAt endsAt isActive isNext isPrevious isFuture isPast progress team { id key }"),
            ),
            Map::from_iter([
                ("team_id".to_string(), prop("string", "The team (default: the workspace's default team)")),
                ("which".to_string(), json!({ "type": "string", "enum": ["active", "next", "previous", "future", "past", "all"], "description": "Which cycles (default all)" })),
            ]),
            (25, 100),
            cycles_filter,
            "cycles",
        ),
    ]
}

fn subscription(name: &'static str, description: &'static str, field: &'static str) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        Access::Writes,
        object(
            Map::from_iter([
                ("identifier".to_string(), Ref::Issue.prop()),
                (
                    "user_id".to_string(),
                    prop("string", "The person's Linear user id"),
                ),
                (
                    "user_email".to_string(),
                    prop("string", "The person's email in Linear"),
                ),
            ]),
            &["identifier"],
        ),
        handler(move |call: Call| async move {
            let id = Ref::Issue.resolve(&call.client, &call.input).await?;
            let variables = json!({
                "id": id,
                "userId": optional_str(&call.input, "user_id"),
                "userEmail": optional_str(&call.input, "user_email"),
            });
            Ok(done(
                "issue",
                Op::new(
                    field,
                    &[
                        ("id", "String!"),
                        ("userId", "String"),
                        ("userEmail", "String"),
                    ],
                    SUBSCRIBERS,
                )
                .mutate(&call.client, variables)
                .await?,
            ))
        }),
    )
}

/// The canceled-type state to move a ticket to: `chosen` when it is one of
/// `states`, else the first by position that isn't the team's duplicate
/// state (falling back to that one when it is all there is).
fn canceled_state(
    states: &[Value],
    duplicate: Option<&str>,
    chosen: Option<&str>,
) -> Result<String> {
    let id = |s: &Value| s["id"].as_str().map(str::to_string);
    match chosen {
        Some(chosen) => states
            .iter()
            .find(|s| s["id"].as_str() == Some(chosen))
            .and_then(id)
            .ok_or_else(|| eyre!("'{chosen}' isn't a canceled state of the ticket's team")),
        None => {
            let mut ranked: Vec<&Value> = states.iter().collect();
            ranked.sort_by(|a, b| {
                let key = |s: &Value| {
                    (
                        s["id"].as_str() == duplicate,
                        s["position"].as_f64().unwrap_or(f64::MAX),
                    )
                };
                key(a)
                    .partial_cmp(&key(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            ranked
                .first()
                .and_then(|s| id(s))
                .ok_or_else(|| eyre!("The ticket's team has no canceled state"))
        }
    }
}

async fn cancel(call: Call) -> Result<Value> {
    let named = require_str(&call.input, "identifier")?.to_string();
    let issue = CANCEL_STATES
        .query(&call.client, json!({ "id": named }))
        .await?;
    let team = &issue["team"];
    let state = canceled_state(
        team["states"]["nodes"]
            .as_array()
            .map_or(&[][..], Vec::as_slice),
        team["markedAsDuplicateWorkflowState"]["id"].as_str(),
        optional_str(&call.input, "state_id"),
    )?;
    let id = issue["id"].as_str().unwrap_or(&named).to_string();
    let canceled = SET_STATE
        .mutate(
            &call.client,
            json!({ "id": id, "input": { "stateId": state } }),
        )
        .await?;
    let comment = match optional_str(&call.input, "comment") {
        None => Value::Null,
        Some(body) => COMMENT_CREATE
            .mutate(
                &call.client,
                json!({ "input": { "issueId": id, "body": super::unescape_newlines(body) } }),
            )
            .await
            .wrap_err_with(|| format!("{named} was canceled, but the comment wasn't posted"))?,
    };
    Ok(json!({ "success": true, "issue": canceled, "comment": comment }))
}

/// Whether a relation of `kind`, seen from the ticket asked about
/// (`inverse` when the other ticket made it), is of `wanted`.
fn relation_matches(kind: &str, inverse: bool, wanted: Option<&str>) -> bool {
    match (wanted, inverse) {
        (None, _) => true,
        (Some("blocked_by"), true) => kind == "blocks",
        (Some("blocked_by"), false) | (Some("blocks"), true) => false,
        (Some(wanted), _) => kind == wanted,
    }
}

async fn unlink(call: Call) -> Result<Value> {
    let named = require_str(&call.input, "identifier")?;
    let other = require_str(&call.input, "related_identifier")?;
    let wanted = optional_str(&call.input, "type");
    if let Some(bad) = wanted.filter(|w| !RELATION_TYPES.contains(w)) {
        return Err(eyre!(
            "'type' must be one of: {} (not {bad})",
            RELATION_TYPES.join(", ")
        ));
    }
    let issue = RELATIONS
        .query(&call.client, json!({ "id": named }))
        .await?;
    let is_other = |node: &Value| {
        node["identifier"]
            .as_str()
            .is_some_and(|i| i.eq_ignore_ascii_case(other))
            || node["id"].as_str() == Some(other)
    };
    let found: Vec<String> = [
        ("relations", "relatedIssue", false),
        ("inverseRelations", "issue", true),
    ]
    .into_iter()
    .flat_map(|(list, side, inverse)| {
        issue[list]["nodes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(move |r| {
                is_other(&r[side])
                    && relation_matches(r["type"].as_str().unwrap_or(""), inverse, wanted)
            })
            .filter_map(|r| r["id"].as_str().map(str::to_string))
    })
    .collect();
    if found.is_empty() {
        return Err(eyre!("{named} and {other} have no such relation"));
    }
    let deleted = try_join_all(
        found
            .iter()
            .map(|id| RELATION_DELETE.mutate(&call.client, json!({ "id": id }))),
    )
    .await?;
    Ok(json!({ "success": true, "deleted": deleted }))
}

fn cycles_filter(call: &Call) -> Result<Value> {
    let team = call.team()?;
    let which = match optional_str(&call.input, "which") {
        None | Some("all") => None,
        Some(w @ ("active" | "next" | "previous" | "future" | "past")) => Some(w),
        Some(other) => {
            return Err(eyre!(
                "'which' must be active, next, previous, future, past or all (not {other})"
            ))
        }
    };
    Ok(filter([
        Some(("team", json!({ "id": { "eq": team } }))),
        which.map(|w| match w {
            "active" => ("isActive", json!({ "eq": true })),
            "next" => ("isNext", json!({ "eq": true })),
            "previous" => ("isPrevious", json!({ "eq": true })),
            "future" => ("isFuture", json!({ "eq": true })),
            _ => ("isPast", json!({ "eq": true })),
        }),
    ]))
}
