use super::spec::{resource_id, Access};
use super::*;
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_USER_ID};
use workforce_agent::tools::image_gen::GENERATED_IMAGES_KEY;
use workforce_common::settings::SecretStore;

use crate::adapters::test_support::{fresh_agent_id, People};

/// A context whose data calls hit the wiremock server, with a pre-seeded
/// far-future access token so the token endpoint is never contacted.
fn ctx_for(server: &MockServer) -> Ctx {
    let far_future = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 100_000)
        .to_string();
    let store = People::new(&[
        ("skills/freeagent/oauth_client/client_id", "cid"),
        ("skills/freeagent/oauth_client/client_secret", "secret"),
        ("skills/freeagent/workspaces/default/refresh_token", "rt"),
        (
            "skills/freeagent/workspaces/default/access_token",
            "at-test",
        ),
        (
            "skills/freeagent/workspaces/default/expires_at",
            &far_future,
        ),
    ]);
    store.own(
        "sarah",
        "skills/freeagent/workspaces/lumen/refresh_token",
        "rt",
    );
    let context = FreeAgentContext::with_base_for_test(
        store as Arc<dyn SecretStore>,
        super::super::client::build_http_client().unwrap(),
        server.uri(),
    );
    Ctx {
        context: Arc::new(context),
    }
}

fn tool(name: &str, ctx: &Ctx) -> Arc<dyn Tool> {
    build_tools(ctx.context.clone())
        .into_iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("tool {name} not found"))
}

async fn call(server: &MockServer, name: &str, input: Value) -> ToolResult {
    tool(name, &ctx_for(server)).execute(input).await.unwrap()
}

fn ok(res: &ToolResult) {
    assert!(res.success, "{:?}", res.error);
}

fn refused(res: ToolResult) -> String {
    assert!(!res.success, "{:?}", res.output);
    res.error.unwrap()
}

async fn requests(server: &MockServer) -> Vec<wiremock::Request> {
    server.received_requests().await.unwrap()
}

fn answers(status: u16, body: Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(body)
}

#[tokio::test]
async fn invoices_list_sends_paging_filters_and_flags_and_wraps() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/invoices"))
        .and(query_param("page", "2"))
        .and(query_param("per_page", "100"))
        .and(query_param("view", "last_3_months"))
        .and(query_param("nested_invoice_items", "true"))
        .and(header("authorization", "Bearer at-test"))
        .respond_with(answers(200, json!({ "invoices": [] })))
        .expect(1)
        .mount(&server)
        .await;
    let res = call(
        &server,
        "freeagent.invoices_list",
        json!({ "page": 2, "per_page": 5000, "view": "last_3_months", "sort": "", "nested_invoice_items": true }),
    )
    .await;
    ok(&res);
    assert_eq!(res.output["source"], "freeagent_invoices");
    assert!(res.output["data"]
        .as_str()
        .unwrap()
        .contains("EXTERNAL_UNTRUSTED_CONTENT"));
    assert!(!requests(&server).await[0]
        .url
        .query()
        .unwrap()
        .contains("sort"));
}

#[tokio::test]
async fn contact_create_posts_its_body_under_the_root() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/contacts"))
        .and(body_json(
            json!({ "contact": { "organisation_name": "Acme" } }),
        ))
        .respond_with(answers(201, json!({ "contact": { "url": "u" } })))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.contact_create",
        json!({ "contact": { "organisation_name": "Acme" } }),
    )
    .await);
}

#[tokio::test]
async fn an_unknown_workspace_is_refused_naming_the_callers_own() {
    let server = MockServer::start().await;
    let ctx = ctx_for(&server);
    let company = tool("freeagent.company", &ctx);
    let ghost = CURRENT_USER_ID
        .scope(
            "sarah".to_string(),
            company.execute(json!({ "workspace": "ghost" })),
        )
        .await
        .unwrap();
    let said = refused(ghost);
    assert!(said.contains("FreeAgent business"), "{said}");
    assert!(said.contains("ghost"), "{said}");
    assert!(said.contains("default") && said.contains("lumen"), "{said}");
    // Sarah's own is no one else's.
    let said = refused(
        company
            .execute(json!({ "workspace": "lumen" }))
            .await
            .unwrap(),
    );
    assert!(said.contains(r#"Available: ["default"]"#), "{said}");
}

#[test]
fn resource_ids_come_from_urls_or_bare_ids_and_nothing_else() {
    assert_eq!(
        resource_id("https://api.freeagent.com/v2/contacts/123").unwrap(),
        "123"
    );
    assert_eq!(resource_id(" 456 ").unwrap(), "456");
    assert_eq!(
        resource_id("https://api.freeagent.com/v2/contacts/789/").unwrap(),
        "789"
    );
    assert_eq!(resource_id("me").unwrap(), "me");
    for bad in ["", "12?view=all", "..", "1#x", "a b", "%2e%2e"] {
        assert!(resource_id(bad).is_err(), "{bad}");
    }
}

#[test]
fn every_read_and_write_is_classified_by_its_name_and_its_policy() {
    let (_, policies) = skill_tools_and_policies();
    for spec in specs() {
        let policy = policies.iter().find(|p| p.tool == spec.name).unwrap();
        let by_name = workforce_common::connector_binding::is_read(spec.name);
        match spec.access {
            Access::Reads => {
                assert!(by_name, "{} reads but its name says it writes", spec.name);
                assert_eq!(policy.action, "allow", "{}", spec.name);
            }
            Access::Writes => {
                assert!(!by_name, "{} writes but its name says it reads", spec.name);
                assert_eq!(policy.action, "require_approval", "{}", spec.name);
            }
            Access::ByMethod => {
                assert_eq!(spec.name, api::NAME);
                assert!(!by_name);
                assert_eq!(policy.action, "require_approval");
            }
        }
    }
}

#[test]
fn every_write_named_in_the_ticket_is_there_and_held_for_approval() {
    let (_, policies) = skill_tools_and_policies();
    let action = |name: &str| {
        policies
            .iter()
            .find(|p| p.tool == name)
            .map(|p| p.action.as_str())
            .unwrap_or_else(|| panic!("{name} missing"))
    };
    for write in [
        "freeagent.invoice_update",
        "freeagent.invoice_delete",
        "freeagent.invoice_duplicate",
        "freeagent.invoice_transition",
        "freeagent.invoice_send_email",
        "freeagent.bank_statement_upload",
        "freeagent.bank_transaction_explanation_create",
        "freeagent.bank_transaction_explanation_update",
        "freeagent.bank_transaction_explanation_delete",
        "freeagent.bank_transaction_explanation_attach",
        "freeagent.bill_create",
        "freeagent.bill_update",
        "freeagent.bill_delete",
        "freeagent.expense_update",
        "freeagent.expense_delete",
        "freeagent.timeslip_update",
        "freeagent.timeslip_delete",
        "freeagent.project_update",
        "freeagent.project_delete",
        "freeagent.task_update",
        "freeagent.task_delete",
        "freeagent.contact_delete",
        "freeagent.estimate_create",
        "freeagent.estimate_update",
        "freeagent.estimate_send_email",
        "freeagent.credit_note_create",
        "freeagent.journal_set_create",
        "freeagent.vat_return_mark",
    ] {
        assert_eq!(action(write), "require_approval", "{write}");
    }
    for read in [
        "freeagent.invoice_pdf_get",
        "freeagent.bank_transaction_get",
        "freeagent.bank_transaction_explanations_list",
        "freeagent.recurring_invoices_list",
        "freeagent.balance_sheet_get",
        "freeagent.trial_balance_get",
        "freeagent.vat_returns_list",
        "freeagent.capital_assets_list",
        "freeagent.attachment_get",
    ] {
        assert_eq!(action(read), "allow", "{read}");
    }
}

#[test]
fn every_tool_has_a_workspace_and_a_policy_and_a_unique_name() {
    let (tools, policies) = skill_tools_and_policies();
    assert_eq!(tools.len(), policies.len());
    for t in &tools {
        assert!(
            t.input_schema["properties"].get("workspace").is_some(),
            "{} missing workspace prop",
            t.name
        );
    }
    let mut names = tool_names();
    assert_eq!(names.len(), tools.len());
    names.sort();
    names.dedup();
    assert_eq!(names.len(), tools.len(), "a tool name is repeated");
}

#[tokio::test]
async fn a_write_without_its_body_fails_before_calling() {
    let server = MockServer::start().await;
    let said = refused(call(&server, "freeagent.invoice_create", json!({})).await);
    assert!(said.contains("invoice"), "{said}");
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn reads_say_they_only_read_and_the_raw_tool_only_on_a_get() {
    let server = MockServer::start().await;
    let ctx = ctx_for(&server);
    let reach = |name, input| tool(name, &ctx).reach(&input);
    let reads = Some(workforce_agent::tools::Reach::Reads);
    assert_eq!(reach("freeagent.invoices_list", json!({})), reads);
    assert_eq!(reach("freeagent.invoice_create", json!({})), None);
    assert_eq!(reach(api::NAME, json!({ "method": "get" })), reads);
    for m in ["POST", "PUT", "DELETE", "", "PATCH"] {
        assert_eq!(reach(api::NAME, json!({ "method": m })), None, "{m}");
    }
}

#[tokio::test]
async fn the_raw_tool_is_gated_as_a_named_write_on_all_but_a_get() {
    let server = MockServer::start().await;
    let ctx = ctx_for(&server);
    let raw = tool(api::NAME, &ctx);
    let effect = |name, input| tool(name, &ctx).effect(&input);
    let books = |write| Effect::Connector {
        connector: "freeagent".to_string(),
        write,
    };
    assert_eq!(effect(api::NAME, json!({ "method": "get" })), books(false));
    assert_eq!(effect("freeagent.invoices_list", json!({})), books(false));
    for m in ["POST", "put", "DELETE", ""] {
        let input = json!({ "method": m });
        assert_eq!(effect(api::NAME, input.clone()), books(true), "{m}");
        assert_eq!(
            effect("freeagent.invoice_delete", input.clone()),
            books(true)
        );
        assert!(raw.approval_requirement_for(&input).is_none(), "{m}");
    }
}

#[test]
fn the_raw_tool_reaches_only_paths_under_the_api_root() {
    assert_eq!(api::checked_path(" /invoices/1/ ").unwrap(), "/invoices/1");
    assert_eq!(
        api::checked_path("/accounting/trial_balance/summary").unwrap(),
        "/accounting/trial_balance/summary"
    );
    for bad in [
        "",
        "invoices",
        "https://evil.example/invoices",
        "//evil.example/invoices",
        "/invoices?view=all",
        "/invoices#x",
        "/invoices/../token_endpoint",
        "/invoices/%2e%2e/x",
        "/invoices\\x",
        "/invoices/1 2",
        "/invoices//1",
        "/api.evil.example",
        "/token_endpoint",
        "/approve_app",
        "/",
    ] {
        assert!(api::checked_path(bad).is_err(), "{bad}");
    }
    assert!(api::method(&json!({ "method": "PATCH" })).is_err());
    assert_eq!(
        api::method(&json!({ "method": " delete " })).unwrap(),
        reqwest::Method::DELETE
    );
}

#[tokio::test]
async fn the_raw_tool_sends_its_query_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/notes"))
        .and(query_param(
            "contact",
            "https://api.freeagent.com/v2/contacts/1",
        ))
        .and(query_param("page", "2"))
        .respond_with(answers(200, json!({ "notes": [] })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/notes"))
        .and(body_json(json!({ "note": { "note": "hi" } })))
        .respond_with(answers(201, json!({ "note": {} })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/notes/5"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let read = call(
        &server,
        api::NAME,
        json!({ "method": "GET", "path": "/notes", "query": { "contact": "https://api.freeagent.com/v2/contacts/1", "page": 2 } }),
    )
    .await;
    ok(&read);
    assert_eq!(read.output["source"], "freeagent_api");
    ok(&call(
        &server,
        api::NAME,
        json!({ "method": "POST", "path": "/notes", "body": { "note": { "note": "hi" } } }),
    )
    .await);
    let deleted = call(
        &server,
        api::NAME,
        json!({ "method": "DELETE", "path": "/notes/5" }),
    )
    .await;
    ok(&deleted);
    assert_eq!(deleted.output["done"], "DELETE /notes/5");
}

#[tokio::test]
async fn the_raw_tool_refuses_a_bad_call_before_any_request() {
    let server = MockServer::start().await;
    for input in [
        json!({ "method": "GET", "path": "https://evil.example/x" }),
        json!({ "method": "GET", "path": "/token_endpoint" }),
        json!({ "method": "PATCH", "path": "/notes" }),
        json!({ "method": "GET", "path": "/notes", "query": { "ids": [1, 2] } }),
        json!({ "method": "GET", "path": "/notes", "body": { "x": 1 } }),
        json!({ "method": "POST", "path": "/notes", "body": [1] }),
    ] {
        refused(call(&server, api::NAME, input.clone()).await);
    }
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn an_invoice_transition_puts_to_its_transition_and_others_are_refused() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/invoices/42/transitions/mark_as_sent"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let res = call(
        &server,
        "freeagent.invoice_transition",
        json!({ "id": "https://api.freeagent.com/v2/invoices/42", "transition": "mark_as_sent" }),
    )
    .await;
    ok(&res);
    assert_eq!(res.output["done"], "mark_as_sent on /invoices/42");
    let said = refused(
        call(
            &server,
            "freeagent.invoice_transition",
            json!({ "id": "42", "transition": "mark_as_paid" }),
        )
        .await,
    );
    assert!(said.contains("mark_as_cancelled"), "{said}");
    assert_eq!(requests(&server).await.len(), 1);
}

#[tokio::test]
async fn an_invoice_is_emailed_with_its_files_under_invoice_email() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/invoices/7/send_email"))
        .and(body_json(json!({ "invoice": { "email": {
            "to": "a@example.com",
            "subject": "Invoice",
            "attachments": [{ "data": "JVBERi0=", "file_name": "terms.pdf", "content_type": "application/pdf" }],
        } } })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.invoice_send_email",
        json!({
            "id": "7",
            "email": { "to": "a@example.com", "subject": "Invoice" },
            "attachments": [{ "data_base64": "JVBERi0=", "file_name": "terms.pdf" }],
        }),
    )
    .await);
}

fn copied_invoice() -> Value {
    json!({ "invoice": {
        "url": "https://api.freeagent.com/v2/invoices/901",
        "reference": "INV-901",
        "invoice_items": [
            { "url": "https://api.freeagent.com/v2/invoice_items/11", "description": "Old A" },
            { "url": "https://api.freeagent.com/v2/invoice_items/12", "description": "Old B" },
        ],
    } })
}

#[test]
fn duplicate_edits_add_lines_or_replace_the_copied_ones() {
    let copy = copied_invoice()["invoice"]["invoice_items"]
        .as_array()
        .cloned()
        .unwrap();
    let overrides =
        json!({ "dated_on": "2026-12-31", "invoice_items": [{ "description": "New" }] });
    assert_eq!(
        sales::duplicate_edits(&copy, overrides.clone(), false),
        overrides
    );
    assert_eq!(
        sales::duplicate_edits(&copy, overrides, true)["invoice_items"],
        json!([
            { "id": 11, "_destroy": 1 },
            { "id": 12, "_destroy": 1 },
            { "description": "New" },
        ])
    );
}

#[tokio::test]
async fn a_duplicate_answered_without_its_lines_reads_them_before_replacing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/invoices/900/duplicate"))
        .respond_with(answers(
            200,
            json!({ "invoice": { "url": "https://api.freeagent.com/v2/invoices/901", "reference": "INV-901" } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/invoices/901"))
        .respond_with(answers(200, copied_invoice()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/invoices/901"))
        .and(body_json(json!({ "invoice": { "invoice_items": [
            { "id": 11, "_destroy": 1 },
            { "id": 12, "_destroy": 1 },
            { "description": "New" },
        ] } })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let res = call(
        &server,
        "freeagent.invoice_duplicate",
        json!({ "id": "900", "invoice": { "invoice_items": [{ "description": "New" }] }, "replace_items": true }),
    )
    .await;
    ok(&res);
    assert!(
        res.output["done"]
            .as_str()
            .unwrap()
            .contains("invoices/901"),
        "{:?}",
        res.output
    );
}

#[tokio::test]
async fn a_duplicate_given_existing_line_ids_is_refused_before_copying() {
    let server = MockServer::start().await;
    for line in [
        json!({ "id": 11, "price": 5 }),
        json!({ "id": 11, "_destroy": 1 }),
    ] {
        let said = refused(
            call(
                &server,
                "freeagent.invoice_duplicate",
                json!({ "id": "900", "invoice": { "invoice_items": [line] } }),
            )
            .await,
        );
        assert!(said.contains("new lines"), "{said}");
    }
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn an_invoice_is_duplicated_and_edited_in_one_step() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/invoices/900/duplicate"))
        .respond_with(answers(200, copied_invoice()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/invoices/901"))
        .and(body_json(json!({ "invoice": {
            "dated_on": "2026-12-31",
            "invoice_items": [
                { "id": 11, "_destroy": 1 },
                { "id": 12, "_destroy": 1 },
                { "description": "December", "price": 100, "quantity": 1 },
            ],
        } })))
        .respond_with(answers(
            200,
            json!({ "invoice": { "reference": "INV-901" } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let res = call(
        &server,
        "freeagent.invoice_duplicate",
        json!({
            "id": "900",
            "invoice": { "dated_on": "2026-12-31", "invoice_items": [{ "description": "December", "price": 100, "quantity": 1 }] },
            "replace_items": true,
        }),
    )
    .await;
    ok(&res);
    assert!(res.output["data"].as_str().unwrap().contains("INV-901"));
}

#[tokio::test]
async fn a_plain_duplicate_makes_only_the_copy() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/invoices/900/duplicate"))
        .respond_with(answers(200, copied_invoice()))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.invoice_duplicate",
        json!({ "id": "900" }),
    )
    .await);
    let said = refused(
        call(
            &server,
            "freeagent.invoice_duplicate",
            json!({ "id": "900", "replace_items": true }),
        )
        .await,
    );
    assert!(said.contains("invoice_items"), "{said}");
    assert_eq!(requests(&server).await.len(), 1);
}

#[tokio::test]
async fn refused_edits_to_a_duplicate_name_the_draft_left_behind() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/invoices/900/duplicate"))
        .respond_with(answers(200, copied_invoice()))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/invoices/901"))
        .respond_with(answers(
            422,
            json!({ "errors": { "error": { "message": "Contact is invalid" } } }),
        ))
        .mount(&server)
        .await;
    let said = refused(
        call(
            &server,
            "freeagent.invoice_duplicate",
            json!({ "id": "900", "invoice": { "contact": "nope" } }),
        )
        .await,
    );
    assert!(
        said.contains("https://api.freeagent.com/v2/invoices/901") && said.contains("INV-901"),
        "{said}"
    );
    assert!(said.contains("Contact is invalid"), "{said}");
}

#[tokio::test]
async fn an_invoice_pdf_is_delivered_as_a_file_not_into_context() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/invoices/42/pdf"))
        .respond_with(answers(
            200,
            json!({ "pdf": { "content": "JVBERi0xLjQK\n" } }),
        ))
        .mount(&server)
        .await;
    let ctx = ctx_for(&server);
    let pdf = tool("freeagent.invoice_pdf_get", &ctx);
    let res = CURRENT_AGENT_ID
        .scope(
            fresh_agent_id("freeagent-pdf"),
            pdf.execute(json!({ "id": "42" })),
        )
        .await
        .unwrap();
    ok(&res);
    let file = &res.output[GENERATED_IMAGES_KEY][0];
    assert_eq!(file["media_type"], "application/pdf");
    assert_eq!(file["filename"], "invoice-42.pdf");
    assert_eq!(file["bytes"], 9);
    assert!(!res.output.to_string().contains("JVBERi0"));
    let outside = refused(pdf.execute(json!({ "id": "42" })).await.unwrap());
    assert!(outside.contains("no agent context"), "{outside}");
}

#[tokio::test]
async fn bank_transactions_need_an_account_and_take_every_filter() {
    let server = MockServer::start().await;
    let said = refused(
        call(
            &server,
            "freeagent.bank_transactions_list",
            json!({ "view": "unexplained" }),
        )
        .await,
    );
    assert!(said.contains("bank_account"), "{said}");
    assert!(requests(&server).await.is_empty());
    Mock::given(method("GET"))
        .and(path("/bank_transactions"))
        .and(query_param(
            "bank_account",
            "https://api.freeagent.com/v2/bank_accounts/1",
        ))
        .and(query_param("view", "unexplained"))
        .and(query_param("from_date", "2026-12-01"))
        .and(query_param("last_uploaded", "true"))
        .respond_with(answers(200, json!({ "bank_transactions": [] })))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.bank_transactions_list",
        json!({
            "bank_account": "https://api.freeagent.com/v2/bank_accounts/1",
            "view": "unexplained",
            "from_date": "2026-12-01",
            "last_uploaded": true,
        }),
    )
    .await);
}

#[tokio::test]
async fn an_explanation_is_created_under_its_root_and_files_attached_after() {
    let server = MockServer::start().await;
    let explanation = json!({
        "bank_transaction": "https://api.freeagent.com/v2/bank_transactions/8",
        "dated_on": "2026-12-01",
        "gross_value": 1200,
        "paid_invoice": "https://api.freeagent.com/v2/invoices/42",
    });
    Mock::given(method("POST"))
        .and(path("/bank_transaction_explanations"))
        .and(body_json(
            json!({ "bank_transaction_explanation": explanation }),
        ))
        .respond_with(answers(201, json!({ "bank_transaction_explanation": {} })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/bank_transaction_explanations/12/attachments"))
        .and(body_json(json!({ "attachments": [{
            "data": "iVBORw0KGgo=",
            "file_name": "receipt.png",
            "content_type": "image/png",
            "description": "Receipt",
        }] })))
        .respond_with(answers(201, json!({ "attachments": [] })))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.bank_transaction_explanation_create",
        json!({ "bank_transaction_explanation": explanation }),
    )
    .await);
    ok(&call(
        &server,
        "freeagent.bank_transaction_explanation_attach",
        json!({ "id": "12", "attachments": [{ "data_base64": "iVBORw0KGgo=", "file_name": "receipt.png", "description": "Receipt" }] }),
    )
    .await);
    let too_many = vec![json!({ "data_base64": "eA==", "file_name": "x.txt" }); 11];
    refused(
        call(
            &server,
            "freeagent.bank_transaction_explanation_attach",
            json!({ "id": "12", "attachments": too_many }),
        )
        .await,
    );
    refused(
        call(
            &server,
            "freeagent.bank_transaction_explanation_attach",
            json!({ "id": "12", "attachments": [{ "data_base64": "eA==" }] }),
        )
        .await,
    );
    assert_eq!(requests(&server).await.len(), 2);
}

#[tokio::test]
async fn a_statement_uploads_as_rows_or_as_a_file() {
    let server = MockServer::start().await;
    let rows = json!([{ "dated_on": "2026-12-01", "amount": -12.5, "description": "Coffee" }]);
    Mock::given(method("POST"))
        .and(path("/bank_transactions/statement"))
        .and(query_param(
            "bank_account",
            "https://api.freeagent.com/v2/bank_accounts/1",
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    let account = "https://api.freeagent.com/v2/bank_accounts/1";
    ok(&call(
        &server,
        "freeagent.bank_statement_upload",
        json!({ "bank_account": account, "statement": rows }),
    )
    .await);
    ok(&call(
        &server,
        "freeagent.bank_statement_upload",
        json!({ "bank_account": account, "file": { "data_base64": "T0ZYSEVBREVSOjEwMA==", "file_name": "dec.ofx" } }),
    )
    .await);
    for neither in [
        json!({ "bank_account": account }),
        json!({ "bank_account": account, "statement": [] }),
        json!({ "bank_account": account, "statement": rows, "file": { "data_base64": "eA==", "file_name": "a" } }),
    ] {
        refused(call(&server, "freeagent.bank_statement_upload", neither).await);
    }
    let sent = requests(&server).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&sent[0].body).unwrap(),
        json!({ "statement": rows })
    );
    let form = sent[1]
        .headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(form.starts_with("multipart/form-data"), "{form}");
    let body = String::from_utf8_lossy(&sent[1].body);
    assert!(
        body.contains("name=\"statement\"; filename=\"dec.ofx\"") && body.contains("OFXHEADER:100"),
        "{body}"
    );
}

#[tokio::test]
async fn a_task_is_created_on_its_project() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tasks"))
        .and(query_param(
            "project",
            "https://api.freeagent.com/v2/projects/3",
        ))
        .and(body_json(json!({ "task": { "name": "Design" } })))
        .respond_with(answers(201, json!({ "task": {} })))
        .expect(1)
        .mount(&server)
        .await;
    refused(
        call(
            &server,
            "freeagent.task_create",
            json!({ "task": { "name": "Design" } }),
        )
        .await,
    );
    ok(&call(
        &server,
        "freeagent.task_create",
        json!({ "project": "https://api.freeagent.com/v2/projects/3", "task": { "name": "Design" } }),
    )
    .await);
}

#[tokio::test]
async fn updates_and_deletes_address_the_record_and_say_what_was_done() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/bills/5"))
        .and(body_json(json!({ "bill": { "due_on": "2027-01-31" } })))
        .respond_with(answers(200, json!({ "bill": {} })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/bank_transactions/9"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/tasks/4"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.bill_update",
        json!({ "id": "5", "bill": { "due_on": "2027-01-31" } }),
    )
    .await);
    let deleted = call(
        &server,
        "freeagent.bank_transaction_delete",
        json!({ "id": "9" }),
    )
    .await;
    ok(&deleted);
    assert_eq!(deleted.output["done"], "deleted /bank_transactions/9");
    ok(&call(&server, "freeagent.task_delete", json!({ "id": "4" })).await);
}

#[tokio::test]
async fn a_vat_return_is_marked_filed_or_a_payment_paid() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/vat_returns/2026-09-30/mark_as_filed"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(
            "/vat_returns/2026-09-30/payments/2026-11-07/mark_as_paid",
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.vat_return_mark",
        json!({ "id": "2026-09-30", "mark": "mark_as_filed" }),
    )
    .await);
    ok(&call(
        &server,
        "freeagent.vat_return_mark",
        json!({ "id": "2026-09-30", "mark": "mark_as_paid", "payment_date": "2026-11-07" }),
    )
    .await);
    for bad in [
        json!({ "id": "2026-09-30", "mark": "mark_as_paid" }),
        json!({ "id": "2026-09-30", "mark": "mark_as_paid", "payment_date": "2026/11/07" }),
        json!({ "id": "2026-09-30", "mark": "file" }),
    ] {
        refused(call(&server, "freeagent.vat_return_mark", bad).await);
    }
    assert_eq!(requests(&server).await.len(), 2);
}

#[tokio::test]
async fn a_timer_starts_with_a_post_and_stops_with_a_delete() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/timeslips/6/timer"))
        .respond_with(answers(200, json!({ "timeslip": {} })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/timeslips/6/timer"))
        .respond_with(answers(200, json!({ "timeslip": {} })))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.timeslip_timer_start",
        json!({ "id": "6" }),
    )
    .await);
    ok(&call(
        &server,
        "freeagent.timeslip_timer_stop",
        json!({ "id": "6" }),
    )
    .await);
}

#[tokio::test]
async fn a_report_passes_its_dates_and_requires_the_ones_it_needs() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/accounting/balance_sheet"))
        .and(query_param("as_at_date", "2026-12-31"))
        .respond_with(answers(200, json!({ "balance_sheet": {} })))
        .expect(1)
        .mount(&server)
        .await;
    ok(&call(
        &server,
        "freeagent.balance_sheet_get",
        json!({ "as_at_date": "2026-12-31" }),
    )
    .await);
    let said = refused(
        call(
            &server,
            "freeagent.cashflow_get",
            json!({ "from_date": "2026-01-01" }),
        )
        .await,
    );
    assert!(said.contains("to_date"), "{said}");
}

/// A FreeAgent write to a business that only reads for the agent never
/// reaches FreeAgent, however the call was let through (on its own, or
/// asked and approved): the named write and the raw tool's POST are refused
/// where the business is resolved, while the raw tool's GET still reads.
/// Once `writable` names the business, the write goes.
#[tokio::test]
async fn a_write_to_a_business_that_only_reads_never_reaches_freeagent() {
    use workforce_agent::tools::registry::ToolRegistry;
    use workforce_common::connector_binding::ConnectorBinding;
    use workforce_common::credential_pin::{PinSource, TierPin};
    struct Pins(ConnectorBinding);
    impl PinSource for Pins {
        fn pin(&self, _: &str) -> TierPin {
            TierPin::All
        }
        fn read_only_instance(&self, connector: &str, instance: &str) -> bool {
            self.0.reads_only_instance(connector, instance)
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(answers(200, json!({ "notes": [] })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(answers(200, json!({ "bank_transaction_explanation": {} })))
        .mount(&server)
        .await;
    let ctx = ctx_for(&server);
    let registered = |writable: Vec<String>| {
        let registry = ToolRegistry::new();
        registry
            .credential_pins()
            .fill(Arc::new(Pins(ConnectorBinding {
                enabled: Some(vec![CONNECTOR.into()]),
                writable,
                ..ConnectorBinding::default()
            })));
        build_tools(ctx.context.clone())
            .into_iter()
            .for_each(|t| registry.register(t));
        registry
    };
    let run = |registry: &ToolRegistry, name: &str, input: Value| {
        let tool = registry.get(name).unwrap();
        async move { tool.execute(input).await.unwrap() }
    };
    let update = json!({ "id": "7", "bank_transaction_explanation": { "description": "Fuel" } });
    let post = json!({ "method": "POST", "path": "/notes", "body": { "note": { "note": "x" } } });
    let get = json!({ "method": "GET", "path": "/notes" });

    let reads_only = registered(Vec::new());
    for (name, input) in [
        (
            "freeagent.bank_transaction_explanation_update",
            update.clone(),
        ),
        (api::NAME, post),
    ] {
        let why = refused(run(&reads_only, name, input).await);
        assert!(why.contains("only reads"), "{name}: {why}");
    }
    assert!(
        requests(&server).await.is_empty(),
        "nothing reached FreeAgent"
    );
    ok(&run(&reads_only, api::NAME, get).await);
    assert_eq!(requests(&server).await.len(), 1, "the GET read");

    let writable = registered(vec!["freeagent:default".into()]);
    ok(&run(
        &writable,
        "freeagent.bank_transaction_explanation_update",
        update,
    )
    .await);
    let sent = requests(&server).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].method.as_str(), "PUT");
}

fn view_of(name: &str, input: Value) -> workforce_agent::tools::view::ApprovalView {
    specs()
        .into_iter()
        .find(|spec| spec.name == name)
        .and_then(|spec| spec.view)
        .unwrap_or_else(|| panic!("{name} declares no view"))
        .render(&input)
}

#[test]
fn an_approval_card_shows_a_bank_explanation_as_the_books_would() {
    use workforce_agent::tools::view::Undo;
    let view = view_of(
        "freeagent.bank_transaction_explanation_create",
        json!({
            "workspace": "Acme Ltd",
            "bank_transaction_explanation": {
                "bank_transaction": "https://api.freeagent.com/v2/bank_transactions/991",
                "dated_on": "2026-12-01",
                "gross_value": -42.5,
                "category": "https://api.freeagent.com/v2/categories/285",
                "description": "Train to the client"
            }
        }),
    );
    assert_eq!(
        view.action.sentence(12),
        "explain 12 bank transactions in FreeAgent"
    );
    assert_eq!(view.connection.as_deref(), Some("Acme Ltd"));
    assert_eq!(
        view.summary(),
        "Date: 2026-12-01 · On the bank statement: 991 · Amount: -42.5 · Category: 285 · Note: Train to the client"
    );
    assert_eq!(view.undo, Undo::Undoable);
}

#[test]
fn every_freeagent_invoice_bill_and_contact_write_declares_its_view() {
    use workforce_agent::tools::view::Undo;
    for name in [
        "freeagent.bank_transaction_explanation_update",
        "freeagent.bank_transaction_explanation_delete",
        "freeagent.invoice_create",
        "freeagent.invoice_update",
        "freeagent.invoice_delete",
        "freeagent.invoice_transition",
        "freeagent.bill_create",
        "freeagent.bill_update",
        "freeagent.bill_delete",
        "freeagent.contact_create",
        "freeagent.contact_update",
        "freeagent.contact_delete",
    ] {
        view_of(name, json!({}));
    }
    let invoice = view_of(
        "freeagent.invoice_create",
        json!({ "invoice": { "contact": "https://api.freeagent.com/v2/contacts/7", "dated_on": "2026-12-02", "payment_terms_in_days": 30 } }),
    );
    assert_eq!(
        invoice.summary(),
        "Customer: 7 · Date: 2026-12-02 · Payment terms (days): 30"
    );
    assert_eq!(
        view_of("freeagent.bill_delete", json!({ "id": "12" })).undo,
        Undo::Delete
    );
    let contact = view_of(
        "freeagent.contact_create",
        json!({ "contact": { "organisation_name": "Northwind" } }),
    );
    assert_eq!(contact.action.sentence(1), "add a contact in FreeAgent");
}

#[tokio::test]
async fn explaining_a_bank_transaction_may_be_trusted_for_the_day_and_deleting_one_never() {
    use workforce_agent::tools::registry::ToolRegistry;
    use workforce_agent::tools::view::trustable_view;
    let server = MockServer::start().await;
    let ctx = ctx_for(&server);
    let tools = ToolRegistry::new();
    build_tools(ctx.context.clone())
        .into_iter()
        .for_each(|tool| tools.register(tool));
    let input = json!({ "workspace": "Acme Ltd", "id": "12" });
    let trusted = |name| trustable_view(&tools, name, &input);
    assert_eq!(
        trusted("freeagent.bank_transaction_explanation_create").and_then(|view| view.connection),
        Some("Acme Ltd".to_string())
    );
    for held in [
        "freeagent.bank_transaction_explanation_delete",
        "freeagent.bank_transaction_delete",
        "freeagent.invoice_delete",
        api::NAME,
    ] {
        assert!(trusted(held).is_none(), "{held}");
    }
}
