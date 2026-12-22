use super::spec::{slug_of, Access, Entity, Field, Kind, Mode, Op};
use super::*;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ISSUE_UUID: &str = "0b4c5d6e-7f80-4a1b-9c2d-3e4f5a6b7c8d";
const OTHER_UUID: &str = "1c5d6e7f-8091-4b2c-8d3e-4f5a6b7c8d9e";
const PROJECT_UUID: &str = "2d6e7f80-91a2-4c3d-9e4f-5a6b7c8d9e0f";

fn ctx(server: &MockServer) -> Ctx {
    let client = LinearClient::new("key", &server.uri())
        .unwrap()
        .with_default_team(Some("team-1".to_string()));
    Ctx {
        clients: Arc::new(LiveInstances::from(HashMap::from([(
            "main".to_string(),
            Arc::new(client),
        )]))),
        default_workspace: "main".to_string(),
        default_team_id: None,
        prefix_map: Arc::default(),
    }
}

async fn call(server: &MockServer, name: &str, input: Value) -> ToolResult {
    all(&ctx(server))
        .into_iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("{name} isn't registered"))
        .execute(input)
        .await
        .unwrap()
}

fn ok(res: &ToolResult) -> &Value {
    assert!(res.success, "{:?}", res.error);
    &res.output
}

fn refused(res: ToolResult) -> String {
    assert!(!res.success, "{:?}", res.output);
    res.error.unwrap_or_default()
}

/// Answer every operation whose root field is `field` with `payload`.
async fn answer(server: &MockServer, field: &str, payload: Value) {
    Mock::given(method("POST"))
        .and(body_string_contains(format!("{field}(")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { field: payload } })),
        )
        .mount(server)
        .await;
}

/// Answer ticket lookups: each `t<i>` alias with an id.
async fn tickets(server: &MockServer, ids: &[&str]) {
    let data: serde_json::Map<String, Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (format!("t{i}"), json!({ "id": id })))
        .collect();
    Mock::given(method("POST"))
        .and(body_string_contains("t0: issue("))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
        .mount(server)
        .await;
}

/// The query and variables of every request whose root field is `field`.
async fn sent(server: &MockServer, field: &str) -> Vec<(String, Value)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .filter(|b| {
            b["query"].as_str().is_some_and(|q| {
                [" ", "{", "\n"]
                    .iter()
                    .any(|before| q.contains(&format!("{before}{field}(")))
            })
        })
        .map(|b| {
            (
                b["query"].as_str().unwrap().to_string(),
                b["variables"].clone(),
            )
        })
        .collect()
}

async fn vars(server: &MockServer, field: &str) -> Value {
    let all = sent(server, field).await;
    assert_eq!(all.len(), 1, "{field} sent {} times", all.len());
    all[0].1.clone()
}

async fn nothing_sent(server: &MockServer) {
    assert!(server.received_requests().await.unwrap().is_empty());
}

fn fence(text: &str) -> bool {
    text.contains("EXTERNAL_UNTRUSTED_CONTENT")
}

#[tokio::test]
async fn every_one_thing_tool_sends_its_id_and_answers_the_payload() {
    for (tool, input, field, payload, key) in [
        (
            "linear.label_retire",
            json!({ "id": "l1" }),
            "issueLabelRetire",
            json!({ "success": true, "issueLabel": { "id": "l1" } }),
            "label",
        ),
        (
            "linear.label_restore",
            json!({ "id": "l1" }),
            "issueLabelRestore",
            json!({ "success": true, "issueLabel": { "id": "l1" } }),
            "label",
        ),
        (
            "linear.label_delete",
            json!({ "id": "l1" }),
            "issueLabelDelete",
            json!({ "success": true, "entityId": "l1" }),
            "deleted",
        ),
        (
            "linear.issue_archive",
            json!({ "identifier": ISSUE_UUID }),
            "issueArchive",
            json!({ "success": true, "entity": { "id": ISSUE_UUID } }),
            "issue",
        ),
        (
            "linear.issue_unarchive",
            json!({ "identifier": ISSUE_UUID }),
            "issueUnarchive",
            json!({ "success": true, "entity": { "id": ISSUE_UUID } }),
            "issue",
        ),
        (
            "linear.issue_delete",
            json!({ "identifier": ISSUE_UUID }),
            "issueDelete",
            json!({ "success": true, "entity": { "id": ISSUE_UUID, "trashed": true } }),
            "issue",
        ),
        (
            "linear.comment_delete",
            json!({ "id": "c1" }),
            "commentDelete",
            json!({ "success": true, "entityId": "c1" }),
            "deleted",
        ),
        (
            "linear.comment_unresolve",
            json!({ "id": "c1" }),
            "commentUnresolve",
            json!({ "success": true, "comment": { "id": "c1", "body": "hi" } }),
            "comment",
        ),
        (
            "linear.attachment_delete",
            json!({ "id": "a1" }),
            "attachmentDelete",
            json!({ "success": true, "entityId": "a1" }),
            "deleted",
        ),
        (
            "linear.project_archive",
            json!({ "id": PROJECT_UUID }),
            "projectArchive",
            json!({ "success": true, "entity": { "id": PROJECT_UUID } }),
            "project",
        ),
        (
            "linear.project_unarchive",
            json!({ "id": PROJECT_UUID }),
            "projectUnarchive",
            json!({ "success": true, "entity": { "id": PROJECT_UUID } }),
            "project",
        ),
        (
            "linear.project_delete",
            json!({ "id": PROJECT_UUID }),
            "projectDelete",
            json!({ "success": true, "entity": { "id": PROJECT_UUID } }),
            "project",
        ),
        (
            "linear.project_milestone_delete",
            json!({ "id": "m1" }),
            "projectMilestoneDelete",
            json!({ "success": true, "entityId": "m1" }),
            "deleted",
        ),
        (
            "linear.project_update_archive",
            json!({ "id": "u1" }),
            "projectUpdateArchive",
            json!({ "success": true, "entity": { "id": "u1" } }),
            "update",
        ),
        (
            "linear.project_update_unarchive",
            json!({ "id": "u1" }),
            "projectUpdateUnarchive",
            json!({ "success": true, "entity": { "id": "u1" } }),
            "update",
        ),
        (
            "linear.project_relation_delete",
            json!({ "id": "r1" }),
            "projectRelationDelete",
            json!({ "success": true, "entityId": "r1" }),
            "deleted",
        ),
        (
            "linear.initiative_archive",
            json!({ "id": OTHER_UUID }),
            "initiativeArchive",
            json!({ "success": true, "entity": { "id": OTHER_UUID } }),
            "initiative",
        ),
        (
            "linear.initiative_unarchive",
            json!({ "id": OTHER_UUID }),
            "initiativeUnarchive",
            json!({ "success": true, "entity": { "id": OTHER_UUID } }),
            "initiative",
        ),
        (
            "linear.initiative_delete",
            json!({ "id": OTHER_UUID }),
            "initiativeDelete",
            json!({ "success": true, "entityId": OTHER_UUID }),
            "deleted",
        ),
        (
            "linear.document_delete",
            json!({ "id": OTHER_UUID }),
            "documentDelete",
            json!({ "success": true, "entity": { "id": OTHER_UUID, "content": "x" } }),
            "document",
        ),
        (
            "linear.document_unarchive",
            json!({ "id": OTHER_UUID }),
            "documentUnarchive",
            json!({ "success": true, "entity": { "id": OTHER_UUID } }),
            "document",
        ),
    ] {
        let server = MockServer::start().await;
        answer(&server, field, payload.clone()).await;
        let res = call(&server, tool, input.clone()).await;
        let out = ok(&res);
        assert_eq!(out["success"], true, "{tool}");
        let mut expected = payload.as_object().unwrap().clone();
        expected.remove("success");
        let expected = expected.into_values().next().unwrap();
        match expected.as_str() {
            Some(id) => assert_eq!(out[key], id, "{tool}"),
            None => assert_eq!(out[key]["id"], expected["id"], "{tool}"),
        }
        for text in ["content", "body"]
            .iter()
            .filter_map(|k| out[key][k].as_str())
        {
            assert!(fence(text), "{tool}");
        }
        let id = input.as_object().unwrap().values().next().unwrap();
        assert_eq!(vars(&server, field).await, json!({ "id": id }), "{tool}");
    }
}

#[tokio::test]
async fn a_ticket_named_by_identifier_is_looked_up_once_then_acted_on_by_uuid() {
    let server = MockServer::start().await;
    tickets(&server, &[ISSUE_UUID]).await;
    answer(
        &server,
        "issueArchive",
        json!({ "success": true, "entity": { "id": ISSUE_UUID } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.issue_archive",
        json!({ "identifier": "ENG-1" }),
    )
    .await);
    let lookups: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .filter(|b| b["query"].as_str().unwrap().contains("t0: issue("))
        .collect();
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0]["variables"], json!({ "t0": "ENG-1" }));
    assert_eq!(
        vars(&server, "issueArchive").await,
        json!({ "id": ISSUE_UUID })
    );
}

#[tokio::test]
async fn a_write_linear_refuses_says_so() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueLabelRetire",
        json!({ "success": false, "issueLabel": null }),
    )
    .await;
    let error = refused(call(&server, "linear.label_retire", json!({ "id": "l1" })).await);
    assert!(
        error.contains("didn't complete issueLabelRetire"),
        "{error}"
    );
}

#[tokio::test]
async fn creates_and_updates_send_their_fields_as_linear_names_them() {
    for (tool, input, field, expected) in [
        (
            "linear.label_create",
            json!({ "name": "Bug", "color": "#ff0000", "team_id": "team-2", "parent_id": "", "is_group": false, "group_type": "multiSelect" }),
            "issueLabelCreate",
            json!({ "input": { "name": "Bug", "color": "#ff0000", "teamId": "team-2", "isGroup": false, "groupType": "multiSelect" } }),
        ),
        (
            "linear.label_update",
            json!({ "id": "l1", "parent_id": null, "description": "Broken things" }),
            "issueLabelUpdate",
            json!({ "id": "l1", "input": { "parentId": null, "description": "Broken things" } }),
        ),
        (
            "linear.comment_update",
            json!({ "id": "c1", "body": "line one\\nline two" }),
            "commentUpdate",
            json!({ "id": "c1", "input": { "body": "line one\nline two" } }),
        ),
        (
            "linear.project_milestone_create",
            json!({ "project_id": PROJECT_UUID, "name": "Beta", "target_date": "2027-02-01" }),
            "projectMilestoneCreate",
            json!({ "input": { "projectId": PROJECT_UUID, "name": "Beta", "targetDate": "2027-02-01" } }),
        ),
        (
            "linear.project_milestone_update",
            json!({ "id": "m1", "target_date": "", "project_id": OTHER_UUID }),
            "projectMilestoneUpdate",
            json!({ "id": "m1", "input": { "targetDate": null, "projectId": OTHER_UUID } }),
        ),
        (
            "linear.project_update_create",
            json!({ "project_id": PROJECT_UUID, "body": "Shipped", "health": "atRisk" }),
            "projectUpdateCreate",
            json!({ "input": { "projectId": PROJECT_UUID, "body": "Shipped", "health": "atRisk" } }),
        ),
        (
            "linear.project_update_edit",
            json!({ "id": "u1", "health": "onTrack" }),
            "projectUpdateUpdate",
            json!({ "id": "u1", "input": { "health": "onTrack" } }),
        ),
        (
            "linear.project_update",
            json!({ "id": PROJECT_UUID, "lead_id": "", "member_ids": ["u1", "u2"], "priority": 2, "content": "# Plan" }),
            "projectUpdate",
            json!({ "id": PROJECT_UUID, "input": { "leadId": null, "memberIds": ["u1", "u2"], "priority": 2, "content": "# Plan" } }),
        ),
        (
            "linear.initiative_create",
            json!({ "name": "Grow", "status": "Planned", "owner_id": "u1" }),
            "initiativeCreate",
            json!({ "input": { "name": "Grow", "status": "Planned", "ownerId": "u1" } }),
        ),
        (
            "linear.initiative_update",
            json!({ "id": OTHER_UUID, "target_date": null }),
            "initiativeUpdate",
            json!({ "id": OTHER_UUID, "input": { "targetDate": null } }),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({ "data": { field: { "success": true, "x": { "id": "new" } } } }),
            ))
            .mount(&server)
            .await;
        let res = call(&server, tool, input).await;
        assert_eq!(ok(&res)["success"], true, "{tool}");
        assert_eq!(vars(&server, field).await, expected, "{tool}");
    }
}

#[tokio::test]
async fn a_write_with_nothing_or_something_wrong_in_it_is_refused_before_any_request() {
    for (tool, input, says) in [
        (
            "linear.label_update",
            json!({ "id": "l1" }),
            "Nothing to change",
        ),
        (
            "linear.label_create",
            json!({ "color": "#fff" }),
            "'name' is required",
        ),
        (
            "linear.label_create",
            json!({ "name": "x", "group_type": "many" }),
            "must be one of: singleSelect, multiSelect",
        ),
        (
            "linear.project_update",
            json!({ "id": PROJECT_UUID, "priority": 7 }),
            "'priority' must be 0",
        ),
        (
            "linear.project_update",
            json!({ "id": PROJECT_UUID, "start_date": "next week" }),
            "YYYY-MM-DD",
        ),
        (
            "linear.project_update",
            json!({ "id": PROJECT_UUID, "member_ids": "u1" }),
            "list of strings",
        ),
        (
            "linear.project_update_create",
            json!({ "project_id": PROJECT_UUID }),
            "'body' is required",
        ),
        (
            "linear.issue_bulk_update",
            json!({ "identifiers": [ISSUE_UUID] }),
            "Nothing to change",
        ),
        (
            "linear.issue_bulk_update",
            json!({ "identifiers": [ISSUE_UUID], "state_id": "s", "label_ids": ["l"] }),
            "linear.issue_labels_bulk_update",
        ),
        (
            "linear.issue_labels_update",
            json!({ "identifier": ISSUE_UUID }),
            "add, remove or set",
        ),
        (
            "linear.issue_labels_update",
            json!({ "identifier": ISSUE_UUID, "set": ["a"], "add": ["b"] }),
            "can't be given with",
        ),
        (
            "linear.issue_labels_update",
            json!({ "identifier": ISSUE_UUID, "add": ["a"], "remove": ["a"] }),
            "both added and removed",
        ),
        (
            "linear.labels_list",
            json!({ "team_id": "t", "workspace_only": true }),
            "not both",
        ),
        (
            "linear.cycles_list",
            json!({ "which": "soon" }),
            "'which' must be",
        ),
        (
            "linear.issue_relation_delete",
            json!({ "identifier": "ENG-1", "related_identifier": "ENG-2", "type": "parent" }),
            "'type' must be",
        ),
        (
            "linear.document_create",
            json!({ "title": "Notes" }),
            "Say where it goes",
        ),
        (
            "linear.document_create",
            json!({ "title": "Notes", "project_id": "p", "team_id": "t" }),
            "only one of",
        ),
        (
            "linear.document_update",
            json!({ "id": OTHER_UUID }),
            "Nothing to change",
        ),
        (
            "linear.initiative_projects_update",
            json!({ "id": OTHER_UUID }),
            "add or remove",
        ),
        (
            "linear.project_relation_create",
            json!({ "project_id": "a", "related_project_id": "b", "anchor_type": "end" }),
            "'related_anchor_type' is required",
        ),
    ] {
        let server = MockServer::start().await;
        let error = refused(call(&server, tool, input).await);
        assert!(error.contains(says), "{tool}: {error}");
        nothing_sent(&server).await;
    }
}

#[tokio::test]
async fn one_ticket_s_labels_are_added_and_removed_or_set() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueUpdate",
        json!({ "success": true, "issue": { "id": ISSUE_UUID, "labels": { "nodes": [] } } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.issue_labels_update",
        json!({ "identifier": ISSUE_UUID, "add": ["a", "b"], "remove": ["c"] }),
    )
    .await);
    ok(&call(
        &server,
        "linear.issue_labels_update",
        json!({ "identifier": ISSUE_UUID, "set": [] }),
    )
    .await);
    let sent = sent(&server, "issueUpdate").await;
    assert_eq!(
        sent[0].1,
        json!({ "id": ISSUE_UUID, "input": { "addedLabelIds": ["a", "b"], "removedLabelIds": ["c"] } })
    );
    assert_eq!(
        sent[1].1,
        json!({ "id": ISSUE_UUID, "input": { "labelIds": [] } })
    );
}

#[tokio::test]
async fn many_tickets_labels_change_in_one_batch_of_distinct_uuids() {
    let server = MockServer::start().await;
    tickets(&server, &[ISSUE_UUID, OTHER_UUID]).await;
    answer(
        &server,
        "issueBatchUpdate",
        json!({ "success": true, "issues": [{ "id": ISSUE_UUID }, { "id": OTHER_UUID }] }),
    )
    .await;
    let res = call(
        &server,
        "linear.issue_labels_bulk_update",
        json!({ "identifiers": ["ENG-1", "ENG-2", "ENG-1"], "remove": ["l9"] }),
    )
    .await;
    assert_eq!(ok(&res)["count"], 2);
    assert_eq!(
        vars(&server, "issueBatchUpdate").await,
        json!({ "ids": [ISSUE_UUID, OTHER_UUID], "input": { "removedLabelIds": ["l9"] } })
    );
    let too_many: Vec<String> = (0..51).map(|i| format!("ENG-{i}")).collect();
    let error = refused(
        call(
            &server,
            "linear.issue_labels_bulk_update",
            json!({ "identifiers": too_many, "add": ["l"] }),
        )
        .await,
    );
    assert!(error.contains("more than the 50"), "{error}");
}

#[tokio::test]
async fn bulk_update_moves_tickets_into_a_project_and_clears_what_is_emptied() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueBatchUpdate",
        json!({ "success": true, "issues": [{ "id": ISSUE_UUID }] }),
    )
    .await;
    let res = call(
        &server,
        "linear.issue_bulk_update",
        json!({ "identifiers": [ISSUE_UUID], "project_id": PROJECT_UUID, "project_milestone_id": "m1", "cycle_id": "", "estimate": "3", "due_date": null, "priority": 1 }),
    )
    .await;
    assert_eq!(ok(&res)["count"], 1);
    assert_eq!(
        vars(&server, "issueBatchUpdate").await,
        json!({ "ids": [ISSUE_UUID], "input": { "projectId": PROJECT_UUID, "projectMilestoneId": "m1", "cycleId": null, "estimate": 3, "dueDate": null, "priority": 1 } })
    );
}

fn cancel_states(states: Value) -> Value {
    json!({
        "id": ISSUE_UUID,
        "identifier": "ENG-1",
        "team": { "markedAsDuplicateWorkflowState": { "id": "dup" }, "states": { "nodes": states } },
    })
}

#[tokio::test]
async fn cancel_moves_to_the_first_canceled_state_that_isn_t_duplicate_then_comments() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issue",
        cancel_states(json!([
            { "id": "dup", "name": "Duplicate", "position": 0 },
            { "id": "late", "name": "Won't do", "position": 5 },
            { "id": "canceled", "name": "Canceled", "position": 2 },
        ])),
    )
    .await;
    answer(
        &server,
        "issueUpdate",
        json!({ "success": true, "issue": { "id": ISSUE_UUID, "state": { "id": "canceled" } } }),
    )
    .await;
    answer(
        &server,
        "commentCreate",
        json!({ "success": true, "comment": { "id": "c1" } }),
    )
    .await;
    let res = call(
        &server,
        "linear.issue_cancel",
        json!({ "identifier": "ENG-1", "comment": "Out of scope" }),
    )
    .await;
    assert_eq!(ok(&res)["comment"]["id"], "c1");
    assert_eq!(vars(&server, "issue").await, json!({ "id": "ENG-1" }));
    assert_eq!(
        vars(&server, "issueUpdate").await,
        json!({ "id": ISSUE_UUID, "input": { "stateId": "canceled" } })
    );
    assert_eq!(
        vars(&server, "commentCreate").await,
        json!({ "input": { "issueId": ISSUE_UUID, "body": "Out of scope" } })
    );
}

#[tokio::test]
async fn cancel_refuses_a_state_that_isn_t_canceled_and_a_team_with_none() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issue",
        cancel_states(json!([{ "id": "canceled", "position": 1 }])),
    )
    .await;
    let error = refused(
        call(
            &server,
            "linear.issue_cancel",
            json!({ "identifier": "ENG-1", "state_id": "started" }),
        )
        .await,
    );
    assert!(error.contains("isn't a canceled state"), "{error}");
    let none = MockServer::start().await;
    answer(&none, "issue", cancel_states(json!([]))).await;
    let error = refused(
        call(
            &none,
            "linear.issue_cancel",
            json!({ "identifier": "ENG-1" }),
        )
        .await,
    );
    assert!(error.contains("no canceled state"), "{error}");
    assert!(sent(&none, "issueUpdate").await.is_empty());
}

#[tokio::test]
async fn a_comment_that_fails_after_the_cancel_says_the_cancel_happened() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issue",
        cancel_states(json!([{ "id": "dup", "position": 0 }])),
    )
    .await;
    answer(
        &server,
        "issueUpdate",
        json!({ "success": true, "issue": { "id": ISSUE_UUID } }),
    )
    .await;
    answer(
        &server,
        "commentCreate",
        json!({ "success": false, "comment": null }),
    )
    .await;
    let error = refused(
        call(
            &server,
            "linear.issue_cancel",
            json!({ "identifier": "ENG-1", "comment": "why" }),
        )
        .await,
    );
    assert!(
        error.contains("ENG-1 was canceled, but the comment wasn't posted"),
        "{error}"
    );
    assert_eq!(
        vars(&server, "issueUpdate").await["input"]["stateId"],
        "dup"
    );
}

#[tokio::test]
async fn relation_delete_removes_the_relation_whichever_ticket_made_it() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issue",
        json!({
            "id": ISSUE_UUID,
            "identifier": "ENG-1",
            "relations": { "nodes": [
                { "id": "r-related", "type": "related", "relatedIssue": { "id": OTHER_UUID, "identifier": "ENG-2" } },
                { "id": "r-elsewhere", "type": "blocks", "relatedIssue": { "id": "x", "identifier": "ENG-9" } },
            ] },
            "inverseRelations": { "nodes": [
                { "id": "r-blocked", "type": "blocks", "issue": { "id": OTHER_UUID, "identifier": "ENG-2" } },
            ] },
        }),
    )
    .await;
    answer(
        &server,
        "issueRelationDelete",
        json!({ "success": true, "entityId": "r" }),
    )
    .await;
    ok(&call(
        &server,
        "linear.issue_relation_delete",
        json!({ "identifier": "ENG-1", "related_identifier": "eng-2", "type": "blocked_by" }),
    )
    .await);
    assert_eq!(
        vars(&server, "issueRelationDelete").await,
        json!({ "id": "r-blocked" })
    );
    ok(&call(
        &server,
        "linear.issue_relation_delete",
        json!({ "identifier": "ENG-1", "related_identifier": "ENG-2" }),
    )
    .await);
    let mut deleted: Vec<String> = sent(&server, "issueRelationDelete")
        .await
        .into_iter()
        .skip(1)
        .map(|(_, v)| v["id"].as_str().unwrap().to_string())
        .collect();
    deleted.sort();
    assert_eq!(deleted, ["r-blocked", "r-related"]);
    let error = refused(
        call(
            &server,
            "linear.issue_relation_delete",
            json!({ "identifier": "ENG-1", "related_identifier": "ENG-2", "type": "duplicate" }),
        )
        .await,
    );
    assert!(error.contains("no such relation"), "{error}");
}

#[tokio::test]
async fn subscribing_names_someone_or_no_one_for_the_connected_user() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueSubscribe",
        json!({ "success": true, "issue": { "id": ISSUE_UUID } }),
    )
    .await;
    answer(
        &server,
        "issueUnsubscribe",
        json!({ "success": true, "issue": { "id": ISSUE_UUID } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.issue_subscribe",
        json!({ "identifier": ISSUE_UUID, "user_email": "a@example.com" }),
    )
    .await);
    ok(&call(
        &server,
        "linear.issue_unsubscribe",
        json!({ "identifier": ISSUE_UUID }),
    )
    .await);
    assert_eq!(
        vars(&server, "issueSubscribe").await,
        json!({ "id": ISSUE_UUID, "userId": null, "userEmail": "a@example.com" })
    );
    assert_eq!(
        vars(&server, "issueUnsubscribe").await,
        json!({ "id": ISSUE_UUID, "userId": null, "userEmail": null })
    );
}

#[tokio::test]
async fn comment_resolve_and_attachment_link_send_their_arguments() {
    let server = MockServer::start().await;
    answer(
        &server,
        "commentResolve",
        json!({ "success": true, "comment": { "id": "c1", "body": "done" } }),
    )
    .await;
    answer(
        &server,
        "attachmentLinkURL",
        json!({ "success": true, "attachment": { "id": "a1" } }),
    )
    .await;
    let res = call(
        &server,
        "linear.comment_resolve",
        json!({ "id": "c1", "resolving_comment_id": "c2" }),
    )
    .await;
    assert!(fence(ok(&res)["comment"]["body"].as_str().unwrap()));
    ok(&call(
        &server,
        "linear.attachment_link",
        json!({ "identifier": ISSUE_UUID, "url": "https://example.com/spec" }),
    )
    .await);
    assert_eq!(
        vars(&server, "commentResolve").await,
        json!({ "id": "c1", "resolvingCommentId": "c2" })
    );
    assert_eq!(
        vars(&server, "attachmentLinkURL").await,
        json!({ "issueId": ISSUE_UUID, "url": "https://example.com/spec", "title": null })
    );
}

#[tokio::test]
async fn lists_page_with_typed_filters() {
    let page_of = |key: &str| json!({ "nodes": [{ "id": key, "description": "said by someone" }], "pageInfo": { "hasNextPage": true, "endCursor": "cur" } });
    for (tool, input, field, expected) in [
        (
            "linear.labels_list",
            json!({ "team_id": "team-2", "groups_only": true, "limit": 500, "after": "c0" }),
            "issueLabels",
            json!({ "first": 250, "after": "c0", "includeArchived": false, "filter": { "or": [{ "team": { "id": { "eq": "team-2" } } }, { "team": { "null": true } }], "isGroup": { "eq": true } } }),
        ),
        (
            "linear.labels_list",
            json!({ "workspace_only": true, "name": "bug" }),
            "issueLabels",
            json!({ "first": 100, "after": null, "includeArchived": false, "filter": { "team": { "null": true }, "name": { "containsIgnoreCase": "bug" } } }),
        ),
        (
            "linear.cycles_list",
            json!({ "which": "active" }),
            "cycles",
            json!({ "first": 25, "after": null, "includeArchived": false, "filter": { "team": { "id": { "eq": "team-1" } }, "isActive": { "eq": true } } }),
        ),
        (
            "linear.project_list",
            json!({ "team_id": "team-2", "status_type": "started", "include_archived": true }),
            "projects",
            json!({ "first": 50, "after": null, "includeArchived": true, "filter": { "accessibleTeams": { "some": { "id": { "eq": "team-2" } } }, "status": { "type": { "eq": "started" } } } }),
        ),
        (
            "linear.project_updates_list",
            json!({ "project_id": PROJECT_UUID }),
            "projectUpdates",
            json!({ "first": 25, "after": null, "includeArchived": false, "filter": { "project": { "id": { "eq": PROJECT_UUID } } } }),
        ),
        (
            "linear.initiatives_list",
            json!({ "status": "Active", "owner_id": "u1" }),
            "initiatives",
            json!({ "first": 50, "after": null, "includeArchived": false, "filter": { "status": { "eq": "Active" }, "owner": { "id": { "eq": "u1" } } } }),
        ),
        (
            "linear.project_statuses_list",
            json!({}),
            "projectStatuses",
            json!({ "first": 50, "after": null, "includeArchived": false }),
        ),
        (
            "linear.document_list",
            json!({ "project_id": PROJECT_UUID, "creator_id": "u1", "updated_since": "2026-12-01T00:00:00Z" }),
            "documents",
            json!({ "first": 50, "after": null, "includeArchived": false, "orderBy": "updatedAt", "filter": { "project": { "id": { "eq": PROJECT_UUID } }, "creator": { "id": { "eq": "u1" } }, "updatedAt": { "gte": "2026-12-01T00:00:00Z" } } }),
        ),
    ] {
        let server = MockServer::start().await;
        answer(&server, field, page_of(field)).await;
        let res = call(&server, tool, input).await;
        let out = ok(&res);
        assert_eq!(out["count"], 1, "{tool}");
        assert_eq!(out["next_cursor"], "cur", "{tool}");
        let listed = out
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| v.is_array())
            .unwrap()
            .1;
        assert!(fence(listed[0]["description"].as_str().unwrap()), "{tool}");
        assert_eq!(vars(&server, field).await, expected, "{tool}");
    }
}

#[tokio::test]
async fn a_last_page_has_no_cursor_and_a_list_with_no_filter_sends_null() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueLabels",
        json!({ "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": "end" } }),
    )
    .await;
    let res = call(&server, "linear.labels_list", json!({})).await;
    assert_eq!(ok(&res)["next_cursor"], Value::Null);
    assert_eq!(vars(&server, "issueLabels").await["filter"], Value::Null);
}

#[tokio::test]
async fn reads_by_url_send_the_slug_and_fence_what_people_wrote() {
    for (tool, url, field, key) in [
        (
            "linear.project_get",
            "https://linear.app/acme/project/launch-plan-8f3a2b1c9d0e/overview",
            "project",
            "project",
        ),
        (
            "linear.document_get",
            "https://linear.app/acme/document/release-notes-4b5c6d7e8f90",
            "document",
            "document",
        ),
        (
            "linear.initiative_get",
            "https://linear.app/acme/initiative/grow-1a2b3c4d5e6f?tab=projects",
            "initiative",
            "initiative",
        ),
    ] {
        let server = MockServer::start().await;
        answer(&server, field, json!({ "id": "x", "content": "# Written by someone", "lastUpdate": { "body": "Going well" } })).await;
        let res = call(&server, tool, json!({ "id": url })).await;
        let out = &ok(&res)[key];
        assert!(fence(out["content"].as_str().unwrap()), "{tool}");
        assert!(fence(out["lastUpdate"]["body"].as_str().unwrap()), "{tool}");
        let slug = url
            .split(['?', '/'])
            .rfind(|s| s.contains('-'))
            .unwrap()
            .rsplit('-')
            .next()
            .unwrap();
        assert_eq!(vars(&server, field).await, json!({ "id": slug }), "{tool}");
    }
}

#[tokio::test]
async fn a_write_by_url_looks_the_uuid_up_first() {
    let server = MockServer::start().await;
    answer(&server, "project", json!({ "id": PROJECT_UUID })).await;
    answer(
        &server,
        "projectArchive",
        json!({ "success": true, "entity": { "id": PROJECT_UUID } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.project_archive",
        json!({ "id": "https://linear.app/acme/project/launch-8f3a2b1c9d0e" }),
    )
    .await);
    assert_eq!(
        vars(&server, "project").await,
        json!({ "id": "8f3a2b1c9d0e" })
    );
    assert_eq!(
        vars(&server, "projectArchive").await,
        json!({ "id": PROJECT_UUID })
    );
}

#[tokio::test]
async fn project_create_goes_to_the_default_team_unless_given_teams() {
    let server = MockServer::start().await;
    answer(
        &server,
        "projectCreate",
        json!({ "success": true, "project": { "id": PROJECT_UUID } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.project_create",
        json!({ "name": "Launch", "target_date": "2027-03-01" }),
    )
    .await);
    ok(&call(
        &server,
        "linear.project_create",
        json!({ "name": "Launch", "team_ids": ["a", "b"] }),
    )
    .await);
    let sent = sent(&server, "projectCreate").await;
    assert_eq!(
        sent[0].1,
        json!({ "input": { "name": "Launch", "targetDate": "2027-03-01", "teamIds": ["team-1"] } })
    );
    assert_eq!(
        sent[1].1,
        json!({ "input": { "name": "Launch", "teamIds": ["a", "b"] } })
    );
}

#[tokio::test]
async fn project_relation_create_is_a_dependency_between_anchors() {
    let server = MockServer::start().await;
    answer(
        &server,
        "projectRelationCreate",
        json!({ "success": true, "projectRelation": { "id": "r1" } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.project_relation_create",
        json!({ "project_id": PROJECT_UUID, "anchor_type": "end", "related_project_id": OTHER_UUID, "related_anchor_type": "start" }),
    )
    .await);
    assert_eq!(
        vars(&server, "projectRelationCreate").await,
        json!({ "input": { "projectId": PROJECT_UUID, "anchorType": "end", "relatedProjectId": OTHER_UUID, "relatedAnchorType": "start", "type": "dependency" } })
    );
}

#[tokio::test]
async fn initiative_projects_are_added_and_taken_out_through_their_links() {
    let server = MockServer::start().await;
    answer(
        &server,
        "project",
        json!({ "id": PROJECT_UUID, "name": "Launch", "initiativeToProjects": { "nodes": [
            { "id": "other-link", "initiative": { "id": "someone-else" } },
            { "id": "link-1", "initiative": { "id": OTHER_UUID } },
        ] } }),
    )
    .await;
    answer(
        &server,
        "initiativeToProjectCreate",
        json!({ "success": true, "initiativeToProject": { "id": "new" } }),
    )
    .await;
    answer(
        &server,
        "initiativeToProjectDelete",
        json!({ "success": true, "entityId": "link-1" }),
    )
    .await;
    let res = call(
        &server,
        "linear.initiative_projects_update",
        json!({ "id": OTHER_UUID, "add": ["p2"], "remove": [PROJECT_UUID] }),
    )
    .await;
    assert_eq!(
        ok(&res)["removed"],
        json!([{ "id": PROJECT_UUID, "name": "Launch" }])
    );
    assert_eq!(
        vars(&server, "initiativeToProjectCreate").await,
        json!({ "input": { "initiativeId": OTHER_UUID, "projectId": "p2" } })
    );
    assert_eq!(
        vars(&server, "initiativeToProjectDelete").await,
        json!({ "id": "link-1" })
    );
}

#[tokio::test]
async fn a_project_not_in_the_initiative_is_refused_before_anything_changes() {
    let server = MockServer::start().await;
    answer(
        &server,
        "project",
        json!({ "id": PROJECT_UUID, "name": "Launch", "initiativeToProjects": { "nodes": [] } }),
    )
    .await;
    let error = refused(
        call(
            &server,
            "linear.initiative_projects_update",
            json!({ "id": OTHER_UUID, "add": ["p2"], "remove": [PROJECT_UUID] }),
        )
        .await,
    );
    assert!(error.contains("isn't in that initiative"), "{error}");
    assert!(sent(&server, "initiativeToProjectCreate").await.is_empty());
}

#[tokio::test]
async fn document_search_sends_the_term_as_a_variable_never_in_the_query() {
    let server = MockServer::start().await;
    answer(
        &server,
        "searchDocuments",
        json!({ "nodes": [{ "id": "d1", "title": "Plan" }], "pageInfo": { "hasNextPage": false, "endCursor": null }, "totalCount": 1 }),
    )
    .await;
    let term = r#"he said "hi" \ then } left"#;
    let res = call(
        &server,
        "linear.document_search",
        json!({ "query": term, "team_id": "team-2", "project_id": PROJECT_UUID }),
    )
    .await;
    let out = ok(&res);
    assert_eq!(
        (
            out["query"].as_str(),
            out["total"].as_f64(),
            out["count"].as_u64()
        ),
        (Some(term), Some(1.0), Some(1))
    );
    let sent = sent(&server, "searchDocuments").await;
    assert!(!sent[0].0.contains("said"));
    assert_eq!(
        sent[0].1,
        json!({ "first": 25, "after": null, "includeArchived": false, "term": term, "teamId": "team-2", "filter": { "project": { "id": { "eq": PROJECT_UUID } } } })
    );
}

#[tokio::test]
async fn a_document_is_written_in_its_one_place_and_moved_to_another() {
    let server = MockServer::start().await;
    tickets(&server, &[ISSUE_UUID]).await;
    answer(
        &server,
        "documentCreate",
        json!({ "success": true, "document": { "id": "d1", "content": "body" } }),
    )
    .await;
    answer(
        &server,
        "documentUpdate",
        json!({ "success": true, "document": { "id": "d1" } }),
    )
    .await;
    let res = call(
        &server,
        "linear.document_create",
        json!({ "title": "Notes", "content": "# Hi", "issue_id": "ENG-1" }),
    )
    .await;
    assert!(fence(ok(&res)["document"]["content"].as_str().unwrap()));
    assert_eq!(
        vars(&server, "documentCreate").await,
        json!({ "input": { "title": "Notes", "content": "# Hi", "issueId": ISSUE_UUID } })
    );
    ok(&call(
        &server,
        "linear.document_update",
        json!({ "id": OTHER_UUID, "initiative_id": "i1", "project_id": null }),
    )
    .await);
    assert_eq!(
        vars(&server, "documentUpdate").await,
        json!({ "id": OTHER_UUID, "input": { "initiativeId": "i1" } })
    );
}

#[tokio::test]
async fn struct_issue_tools_send_the_new_plan_fields() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issueCreate",
        json!({ "success": true, "issue": { "identifier": "ENG-3" } }),
    )
    .await;
    answer(&server, "issue", json!({ "id": ISSUE_UUID })).await;
    answer(
        &server,
        "issueUpdate",
        json!({ "success": true, "issue": { "identifier": "ENG-3" } }),
    )
    .await;
    ok(&call(
        &server,
        "linear.issue_create",
        json!({ "title": "T", "due_date": "2027-01-15", "estimate": 2, "parent_id": OTHER_UUID, "subscriber_ids": ["u1"], "cycle_id": "" }),
    )
    .await);
    assert_eq!(
        vars(&server, "issueCreate").await,
        json!({ "input": { "title": "T", "teamId": "team-1", "dueDate": "2027-01-15", "estimate": 2, "parentId": OTHER_UUID, "subscriberIds": ["u1"] } })
    );
    ok(&call(
        &server,
        "linear.issue_update",
        json!({ "identifier": "ENG-3", "project_id": null, "team_id": "team-2", "due_date": "" }),
    )
    .await);
    assert_eq!(
        vars(&server, "issueUpdate").await,
        json!({ "id": ISSUE_UUID, "input": { "projectId": null, "teamId": "team-2", "dueDate": null } })
    );
    let error = refused(
        call(
            &server,
            "linear.issue_update",
            json!({ "identifier": "ENG-3", "estimate": "lots" }),
        )
        .await,
    );
    assert!(
        error.contains("'estimate' must be a whole number"),
        "{error}"
    );
}

#[test]
fn a_linear_url_gives_its_slug_and_anything_else_none() {
    for (url, entity, slug) in [
        (
            "https://linear.app/acme/project/launch-plan-8f3a2b1c9d0e/overview",
            Entity::Project,
            Some("8f3a2b1c9d0e"),
        ),
        (
            "https://linear.app/acme/project/launch-8f3a2b1c9d0e",
            Entity::Project,
            Some("8f3a2b1c9d0e"),
        ),
        (
            "https://linear.app/acme/document/notes-4b5c6d7e8f90#heading",
            Entity::Document,
            Some("4b5c6d7e8f90"),
        ),
        (
            "https://linear.app/acme/initiative/grow-1a2b3c4d5e6f?tab=x",
            Entity::Initiative,
            Some("1a2b3c4d5e6f"),
        ),
        (
            "https://linear.app/acme/document/notes-4b5c6d7e8f90",
            Entity::Project,
            None,
        ),
        (
            "https://evil.example/acme/project/launch-8f3a2b1c9d0e",
            Entity::Project,
            None,
        ),
        ("8f3a2b1c9d0e", Entity::Project, None),
        ("https://linear.app/acme/project/", Entity::Project, None),
    ] {
        assert_eq!(slug_of(url, entity), slug, "{url}");
    }
}

#[test]
fn an_operation_renders_its_arguments_as_variables() {
    assert_eq!(
        Op::new("issueLabelDelete", &[("id", "String!")], "entityId").document("mutation"),
        "mutation($id: String!) { issueLabelDelete(id: $id) { success entityId } }"
    );
    assert_eq!(
        Op::new("projectStatuses", &[], "nodes { id }").document("query"),
        "query { projectStatuses { nodes { id } } }"
    );
}

#[test]
fn a_field_left_out_is_never_sent_and_emptied_clears_only_on_update() {
    const FIELDS: &[Field] = &[
        Field::new("lead_id", "leadId", Kind::Id, "lead"),
        Field::new("name", "name", Kind::Text, "name"),
    ];
    let input = json!({ "lead_id": "", "name": "" });
    assert_eq!(
        spec::input_of(FIELDS, &input, Mode::Create).unwrap(),
        json!({ "name": "" }).as_object().unwrap().clone()
    );
    assert_eq!(
        spec::input_of(FIELDS, &input, Mode::Update).unwrap(),
        json!({ "leadId": null, "name": "" })
            .as_object()
            .unwrap()
            .clone()
    );
    assert!(spec::input_of(FIELDS, &json!({}), Mode::Update)
        .unwrap()
        .is_empty());
}

const DESTRUCTIVE: &[&str] = &[
    "linear.label_delete",
    "linear.issue_delete",
    "linear.project_delete",
    "linear.document_delete",
    "linear.initiative_delete",
    "linear.issue_labels_bulk_update",
];

#[test]
fn only_the_destructive_tools_ask_first() {
    let mut asking: Vec<&str> = specs()
        .into_iter()
        .filter(|s| matches!(s.access, Access::Asks(_)))
        .map(|s| s.name)
        .collect();
    asking.sort();
    let mut destructive = DESTRUCTIVE.to_vec();
    destructive.sort();
    assert_eq!(asking, destructive);
    for tool in all(&Ctx::unbound()) {
        assert_eq!(
            tool.approval_requirement().is_some(),
            DESTRUCTIVE.contains(&tool.name()),
            "{}",
            tool.name()
        );
    }
}

#[test]
fn every_tool_a_person_approves_says_what_it_does_on_its_card() {
    for tool in all(&Ctx::unbound())
        .into_iter()
        .filter(|t| DESTRUCTIVE.contains(&t.name()))
    {
        let view = tool
            .approval_view(&json!({ "workspace": "acme", "id": "x", "identifier": "ENG-1", "identifiers": ["ENG-1"] }))
            .unwrap_or_else(|| panic!("{} has no card", tool.name()));
        assert_eq!(
            (view.action.service.as_str(), view.connection.as_deref()),
            ("Linear", Some("acme")),
            "{}",
            tool.name()
        );
        assert!(!view.fields.is_empty(), "{}", tool.name());
    }
    let deleted = all(&Ctx::unbound())
        .into_iter()
        .find(|t| t.name() == "linear.issue_delete")
        .and_then(|t| t.approval_view(&json!({ "identifier": "ENG-12" })))
        .unwrap();
    assert_eq!(
        (deleted.action.sentence(2), deleted.summary(), deleted.undo),
        (
            "delete 2 issues in Linear".to_string(),
            "Issue: ENG-12".to_string(),
            workforce_agent::tools::view::Undo::Delete
        )
    );
}

#[test]
fn every_tool_reads_or_writes_as_its_name_says() {
    for spec in specs() {
        assert_eq!(
            spec.access.reads(),
            workforce_common::connector_binding::is_read(spec.name),
            "{}",
            spec.name
        );
    }
    for (name, reads) in STRUCT_TOOLS {
        assert_eq!(
            *reads,
            workforce_common::connector_binding::is_read(name),
            "{name}"
        );
    }
}

#[test]
fn every_tool_takes_a_workspace_and_names_only_properties_it_has() {
    for tool in all(&Ctx::unbound())
        .into_iter()
        .filter(|t| t.name() != "linear.workspaces")
    {
        let schema = tool.input_schema();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("workspace"), "{}", tool.name());
        for required in schema["required"].as_array().into_iter().flatten() {
            assert!(
                props.contains_key(required.as_str().unwrap()),
                "{}: {required}",
                tool.name()
            );
        }
    }
}

#[tokio::test]
async fn issue_list_sends_every_filter_value_as_a_variable() {
    let server = MockServer::start().await;
    answer(
        &server,
        "issues",
        json!({ "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } }),
    )
    .await;
    let state = r#"x" } , team: { id: { eq: "other"#;
    ok(&call(
        &server,
        "linear.issue_list",
        json!({ "state": state, "priority": 2, "assignee_id": "u1" }),
    )
    .await);
    ok(&call(
        &server,
        "linear.issue_list",
        json!({ "rich": true, "updated_since": "-P1D", "after": "c1", "open_only": true, "completed_since": "-P7D", "project_id": "p", "parent_id": "x" }),
    )
    .await);
    let (query, variables) = sent(&server, "issues").await.remove(0);
    assert!(!query.contains("other") && !query.contains("u1"), "{query}");
    assert_eq!(
        variables,
        json!({ "teamId": "team-1", "state": state, "priority": 2, "assigneeId": "u1" })
    );
}
