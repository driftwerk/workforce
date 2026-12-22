//! Selling: contacts, invoices, credit notes, estimates and recurring
//! invoices.

use eyre::{eyre, Result, WrapErr};
use serde_json::{json, Map, Value};

use super::super::client::FreeAgentClient;
use super::files::{attachment, attachment_schema, pdf};
use super::spec::{
    answer, create, create_with, delete, described, duplicate, get, handler, item_id, list, object,
    report, require_object, resource_id, transition, update, update_with, wrap_payload, Param,
    Resource, ToolSpec, CONNECTION,
};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

const CONTACT_FIELDS: &[FieldSpec] = &[
    FieldSpec::new(
        "Organisation",
        FieldKind::Text,
        &["/contact/organisation_name"],
    ),
    FieldSpec::new("First name", FieldKind::Text, &["/contact/first_name"]),
    FieldSpec::new("Last name", FieldKind::Text, &["/contact/last_name"]),
    FieldSpec::new("Email", FieldKind::Mono, &["/contact/email"]),
    FieldSpec::new("Status", FieldKind::Tag, &["/contact/status"]),
];

const CONTACT_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "add a contact",
    many: "add {n} contacts",
    service: "FreeAgent",
    connection: CONNECTION,
    fields: CONTACT_FIELDS,
    undo: Undo::Undoable,
};

const CONTACT_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "change a contact",
    many: "change {n} contacts",
    fields: &[
        FieldSpec::new("Contact", FieldKind::Ref, &["/id"]),
        FieldSpec::new(
            "Organisation",
            FieldKind::Text,
            &["/contact/organisation_name"],
        ),
        FieldSpec::new("First name", FieldKind::Text, &["/contact/first_name"]),
        FieldSpec::new("Last name", FieldKind::Text, &["/contact/last_name"]),
        FieldSpec::new("Email", FieldKind::Mono, &["/contact/email"]),
        FieldSpec::new("Status", FieldKind::Tag, &["/contact/status"]),
    ],
    ..CONTACT_CREATE_VIEW
};

const CONTACT_DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a contact",
    many: "delete {n} contacts",
    fields: &[FieldSpec::new("Contact", FieldKind::Ref, &["/id"])],
    undo: Undo::Delete,
    ..CONTACT_CREATE_VIEW
};

const INVOICE_FIELDS: &[FieldSpec] = &[
    FieldSpec::new("Customer", FieldKind::Ref, &["/invoice/contact"]),
    FieldSpec::new("Date", FieldKind::Date, &["/invoice/dated_on"]),
    FieldSpec::new("Reference", FieldKind::Mono, &["/invoice/reference"]),
    FieldSpec::new(
        "Payment terms (days)",
        FieldKind::Text,
        &["/invoice/payment_terms_in_days"],
    ),
    FieldSpec::new("Currency", FieldKind::Tag, &["/invoice/currency"]),
];

const INVOICE_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "create a draft invoice",
    many: "create {n} draft invoices",
    service: "FreeAgent",
    connection: CONNECTION,
    fields: INVOICE_FIELDS,
    undo: Undo::Undoable,
};

const INVOICE_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "change an invoice",
    many: "change {n} invoices",
    fields: &[
        FieldSpec::new("Invoice", FieldKind::Ref, &["/id"]),
        FieldSpec::new("Customer", FieldKind::Ref, &["/invoice/contact"]),
        FieldSpec::new("Date", FieldKind::Date, &["/invoice/dated_on"]),
        FieldSpec::new("Reference", FieldKind::Mono, &["/invoice/reference"]),
        FieldSpec::new(
            "Payment terms (days)",
            FieldKind::Text,
            &["/invoice/payment_terms_in_days"],
        ),
    ],
    ..INVOICE_CREATE_VIEW
};

const INVOICE_DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete an invoice",
    many: "delete {n} invoices",
    fields: &[FieldSpec::new("Invoice", FieldKind::Ref, &["/id"])],
    undo: Undo::Delete,
    ..INVOICE_CREATE_VIEW
};

const INVOICE_TRANSITION_VIEW: ViewSpec = ViewSpec {
    one: "change an invoice's status",
    many: "change {n} invoices' status",
    fields: &[
        FieldSpec::new("Invoice", FieldKind::Ref, &["/id"]),
        FieldSpec::new("To", FieldKind::Tag, &["/transition"]),
    ],
    undo: Undo::Irreversible,
    ..INVOICE_CREATE_VIEW
};

const CONTACT: Resource = Resource::new("contacts", "contact");
const INVOICE: Resource = Resource::new("invoices", "invoice");
const CREDIT_NOTE: Resource = Resource::new("credit_notes", "credit_note");
const ESTIMATE: Resource = Resource::new("estimates", "estimate");
const ESTIMATE_ITEM: Resource = Resource::new("estimate_items", "estimate_item");
const RECURRING_INVOICE: Resource = Resource::new("recurring_invoices", "recurring_invoice");

const EC_STATUSES: &[&str] = &[
    "UK/Non-EC",
    "EC Goods",
    "EC Services",
    "Reverse Charge",
    "EC VAT MOSS",
];

const ITEM_TYPES: &[&str] = &[
    "Hours", "Days", "Weeks", "Months", "Years", "Products", "Services", "Training", "Expenses",
    "Comment", "Bills", "Discount", "Credit", "VAT", "Stock",
];

fn url_field(description: &str) -> Value {
    json!({ "type": "string", "description": format!("{description}: the full FreeAgent `url`") })
}

fn text_field(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

/// An invoice or credit note line, of one of `item_types`.
fn line_schema(item_types: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "integer", "description": "On an update: the existing line to change or remove (the number at the end of its `url`)" },
            "_destroy": { "type": "integer", "enum": [1], "description": "With `id`: remove that line" },
            "position": { "type": "integer", "description": "Order on the document, from 1" },
            "item_type": { "type": "string", "enum": item_types, "description": "The unit; omit for no unit" },
            "quantity": { "type": "number", "description": "How many units (default 0)" },
            "price": { "type": "number", "description": "Price per unit, before tax" },
            "description": text_field("What the line is for (required on a new line)"),
            "sales_tax_rate": { "type": "number", "description": "VAT rate in percent, e.g. 20; omitted, the contact's charge_sales_tax setting decides" },
            "second_sales_tax_rate": { "type": "number", "description": "Second sales tax rate (US/Universal companies)" },
            "sales_tax_status": { "type": "string", "enum": ["TAXABLE", "EXEMPT", "OUT_OF_SCOPE"] },
            "category": url_field("Income category the line books to (from freeagent.categories_list)"),
            "project": url_field("Project the line bills"),
            "stock_item": url_field("Stock item, when item_type is Stock"),
        },
    })
}

/// The fields an invoice and a credit note share, with lines under
/// `lines_key` of one of `item_types`.
fn document_fields(lines_key: &str, item_types: &[&str]) -> Map<String, Value> {
    Map::from_iter(
        [
            ("contact", url_field("Who it is for (from freeagent.contacts_list)")),
            ("dated_on", text_field("Its date (YYYY-MM-DD)")),
            ("payment_terms_in_days", json!({ "type": "integer", "minimum": 0, "description": "Days until due; 0 shows Due on Receipt" })),
            ("due_on", text_field("Due date (YYYY-MM-DD), instead of payment terms")),
            ("reference", text_field("Its number; omitted on create, the next in the sequence")),
            ("project", url_field("Project it bills")),
            ("currency", text_field("ISO currency code; defaults to the company's")),
            ("exchange_rate", json!({ "type": "number", "description": "Rate to the company's currency, for a foreign currency" })),
            ("comments", text_field("Additional text printed on it")),
            ("discount_percent", json!({ "type": "number", "description": "Discount across every line, in percent" })),
            ("client_contact_name", text_field("The person it is addressed to")),
            ("payment_terms", text_field("Free-text terms printed in place of the computed ones")),
            ("po_reference", text_field("The customer's purchase order reference")),
            ("bank_account", url_field("Bank account whose details it prints for payment")),
            ("ec_status", json!({ "type": "string", "enum": EC_STATUSES, "description": "VAT treatment across borders" })),
            ("place_of_supply", text_field("EU country of supply, with EC VAT MOSS only")),
            ("cis_rate", text_field("CIS deduction band, for a CIS contractor")),
            ("omit_header", json!({ "type": "boolean" })),
            ("show_project_name", json!({ "type": "boolean" })),
            (lines_key, json!({ "type": "array", "items": line_schema(item_types), "description": "The lines. On an update, a line with `id` changes that line, `{id, _destroy: 1}` removes it, and one without `id` is added." })),
        ]
        .map(|(k, v)| (k.to_string(), v)),
    )
}

fn invoice_fields() -> Map<String, Value> {
    let mut fields = document_fields("invoice_items", ITEM_TYPES);
    fields.extend(
        [
            ("include_timeslips", json!({ "type": "string", "enum": ["billed_grouped_by_single_timeslip", "billed_grouped_by_timeslip", "billed_grouped_by_timeslip_task", "billed_grouped_by_timeslip_date"], "description": "Bill the project's unbilled time, grouped this way" })),
            ("include_expenses", json!({ "type": "string", "enum": ["billed_grouped_by_single_expense", "billed_grouped_by_expense"], "description": "Bill the project's unbilled expenses" })),
            ("include_estimates", json!({ "type": "string", "enum": ["billed_grouped_by_single_estimate", "billed_grouped_by_estimate"], "description": "Bill the project's estimates" })),
            ("send_new_invoice_emails", json!({ "type": "boolean", "description": "Email it automatically (needs an email template)" })),
            ("send_reminder_emails", json!({ "type": "boolean" })),
            ("send_thank_you_emails", json!({ "type": "boolean" })),
            ("always_show_bic_and_iban", json!({ "type": "boolean" })),
            ("payment_methods", json!({ "type": "object", "description": "Online payment options, e.g. {\"stripe\": true}: paypal, gocardless_preauth, gocardless_instant_bank_pay, stripe, tyl" })),
        ]
        .map(|(k, v)| (k.to_string(), v)),
    );
    fields
}

fn invoice_schema(required: &[&str]) -> Value {
    object(invoice_fields(), required)
}

/// A credit note's fields: an invoice's lines, but never stock.
fn credit_note_schema(required: &[&str]) -> Value {
    let item_types: Vec<&str> = ITEM_TYPES
        .iter()
        .copied()
        .filter(|t| *t != "Stock")
        .collect();
    object(document_fields("credit_note_items", &item_types), required)
}

const INVOICE_TRANSITIONS: &[&str] = &[
    "mark_as_sent",
    "mark_as_scheduled",
    "mark_as_draft",
    "mark_as_cancelled",
    "convert_to_credit_note",
];

/// The edits that turn a fresh duplicate into the invoice wanted:
/// `overrides` as given, and with `replace_items` every line of `copied`
/// removed ahead of the new ones.
pub(super) fn duplicate_edits(
    copied: &[Value],
    mut overrides: Value,
    replace_items: bool,
) -> Value {
    if !replace_items {
        return overrides;
    }
    let removed = copied
        .iter()
        .filter_map(|item| item["url"].as_str().and_then(|url| resource_id(url).ok()))
        .map(|id| json!({ "id": id.parse::<u64>().map_or_else(|_| json!(id), |n| json!(n)), "_destroy": 1 }));
    let added = overrides["invoice_items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    overrides["invoice_items"] = Value::Array(removed.chain(added).collect());
    overrides
}

/// The changes a duplicate call asks for, checked before anything is copied:
/// its lines are new ones, since the copy's own lines have no ids yet.
fn duplicate_overrides(input: &Value, replace: bool) -> Result<Option<Value>> {
    let overrides = match &input["invoice"] {
        Value::Null => None,
        changes @ Value::Object(_) => Some(changes.clone()),
        _ => return Err(eyre!("'invoice' must be a JSON object of the changes")),
    };
    let lines = overrides
        .as_ref()
        .and_then(|o| o["invoice_items"].as_array())
        .map_or(&[][..], Vec::as_slice);
    if replace && lines.is_empty() {
        return Err(eyre!(
            "'replace_items' needs the new lines in 'invoice.invoice_items'"
        ));
    }
    if lines
        .iter()
        .any(|line| !line["id"].is_null() || !line["_destroy"].is_null())
    {
        return Err(eyre!(
            "'invoice.invoice_items' here are new lines for the copy, without 'id' or \
             '_destroy': replace the copied lines with replace_items, or change them afterwards \
             with freeagent.invoice_update using the copy's line ids"
        ));
    }
    Ok(overrides)
}

/// The copied lines: from FreeAgent's answer to the duplicate, or read
/// from the draft when the answer leaves them out.
async fn copied_lines(c: &FreeAgentClient, draft: &Value, path: &str) -> Result<Vec<Value>> {
    match draft["invoice_items"].as_array() {
        Some(lines) => Ok(lines.clone()),
        None => Ok(c.get(path, &[]).await?["invoice"]["invoice_items"]
            .as_array()
            .cloned()
            .unwrap_or_default()),
    }
}

/// The fields a repeat invoice usually changes, its lines all new ones;
/// any other goes through `freeagent.invoice_update` afterwards.
fn duplicate_changes_schema() -> Value {
    const CHANGED: &[&str] = &[
        "dated_on",
        "reference",
        "contact",
        "payment_terms_in_days",
        "due_on",
        "po_reference",
        "comments",
        "project",
        "discount_percent",
        "client_contact_name",
    ];
    let mut line = line_schema(ITEM_TYPES);
    if let Some(props) = line["properties"].as_object_mut() {
        props.remove("id");
        props.remove("_destroy");
    }
    let fields = invoice_fields()
        .into_iter()
        .filter(|(k, _)| CHANGED.contains(&k.as_str()))
        .chain([(
            "invoice_items".to_string(),
            json!({ "type": "array", "items": line, "description": "New lines for the copy" }),
        )])
        .collect();
    described(
        object(fields, &[]),
        "Changes to make to the copy; anything else afterwards with freeagent.invoice_update. \
         Omit to keep the copy as it is.",
    )
}

fn invoice_duplicate() -> ToolSpec {
    let props = Map::from_iter([
        ("id".to_string(), INVOICE.id_prop()),
        ("invoice".to_string(), duplicate_changes_schema()),
        (
            "replace_items".to_string(),
            json!({ "type": "boolean", "description": "Remove the copied lines, leaving only `invoice.invoice_items`. Default false: the given lines are added to the copied ones." }),
        ),
    ]);
    ToolSpec::write(
        "freeagent.invoice_duplicate",
        "Make a new invoice from an earlier one and edit it in the same step: the quickest way \
         to raise a repeat invoice. FreeAgent copies it as a Draft with the next reference, dated \
         today; `invoice` changes are then applied to the copy. To repeat a customer's last \
         invoice: find it with freeagent.invoices_list (contact=<url>, sort=-created_at, \
         per_page=1), read its lines with freeagent.invoice_get, then call this with its id and \
         the changes (all new lines with replace_items=true to change the lines). The copy stays \
         a Draft until freeagent.invoice_send_email or freeagent.invoice_transition. If the \
         changes fail, the error names the draft already made.",
        object(props, &["id"]),
        handler(|c, input| async move {
            let id = item_id(&input, "id")?;
            let replace = input["replace_items"].as_bool().unwrap_or(false);
            let overrides = duplicate_overrides(&input, replace)?;
            let copied = duplicate(&c, INVOICE, &id).await?;
            let Some(overrides) = overrides else {
                return Ok(wrap_payload(copied, &INVOICE.source()));
            };
            let draft = &copied["invoice"];
            let draft_url = draft["url"].as_str().ok_or_else(|| {
                eyre!(
                    "Copied invoice {id}, but FreeAgent answered without the copy's url, so the \
                     changes were not made; find the draft with freeagent.invoices_list \
                     (view=draft, sort=-created_at)"
                )
            })?;
            let path = INVOICE.item_path(resource_id(draft_url)?);
            let edited = async {
                let lines = match replace {
                    true => copied_lines(&c, draft, &path).await?,
                    false => Vec::new(),
                };
                let edits = duplicate_edits(&lines, overrides, replace);
                c.put(&path, json!({ "invoice": edits })).await
            }
            .await
            .wrap_err_with(|| {
                format!(
                    "Copied invoice {id} as draft {draft_url} (reference {}), but its changes \
                     failed; fix the draft with freeagent.invoice_update or remove it with \
                     freeagent.invoice_delete",
                    draft["reference"].as_str().unwrap_or("unknown")
                )
            })?;
            Ok(answer(edited, &INVOICE.source(), || {
                format!("copied invoice {id} as draft {draft_url} and made its changes")
            }))
        }),
    )
}

/// Email one `resource` (`POST /{collection}/:id/send_email`).
fn send_email(name: &'static str, description: &'static str, resource: Resource) -> ToolSpec {
    let mut email = json!({
        "type": "object",
        "description": "The email. Either `{\"use_template\": true}` to send with the saved template, or to/subject/body.",
        "properties": {
            "use_template": { "type": "boolean", "description": "Send with the company's saved email template" },
            "to": text_field("Recipient address(es), comma-separated"),
            "from": text_field("Sender: a FreeAgent user's address, as `Name <addr>` or `addr`"),
            "subject": text_field("Subject line"),
            "body": text_field("Message text; the document is attached as a PDF"),
            "email_to_sender": { "type": "boolean", "description": "Copy the sender (default true)" },
        },
    });
    if resource.singular == INVOICE.singular {
        email["properties"]["attach_expense_receipts"] =
            json!({ "type": "boolean", "description": "Attach rebilled expenses' receipts" });
    }
    let props = Map::from_iter([
        ("id".to_string(), resource.id_prop()),
        ("email".to_string(), email),
        (
            "attachments".to_string(),
            json!({ "type": "array", "items": attachment_schema(), "description": "Extra files to attach (5 MB each)" }),
        ),
    ]);
    ToolSpec::write(
        name,
        description,
        object(props, &["id", "email"]),
        handler(move |c, input| async move {
            let id = item_id(&input, "id")?;
            let mut email = require_object(&input, "email")?;
            let files = input["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .map(attachment)
                .collect::<Result<Vec<_>>>()?;
            if !files.is_empty() {
                email["attachments"] = Value::Array(files);
            }
            let path = format!("{}/send_email", resource.item_path(&id));
            let sent = c
                .post(&path, json!({ resource.singular: { "email": email } }))
                .await?;
            Ok(answer(sent, &resource.source(), || {
                format!("emailed {}", resource.item_path(&id))
            }))
        }),
    )
}

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        list(
            "freeagent.contacts_list",
            "List contacts (customers and suppliers), paged. Each contact's `url` is what invoices, bills and filters take.",
            CONTACT,
            vec![
                Param::view(&["active", "all", "clients", "suppliers", "active_projects", "completed_projects", "open_clients", "open_suppliers", "hidden"]),
                Param::sort(&["name", "created_at", "updated_at"]),
                Param::updated_since(),
            ],
        ),
        get("freeagent.contact_get", "Get one contact.", CONTACT, vec![]),
        create(
            "freeagent.contact_create",
            "Create a contact.",
            CONTACT,
            "organisation_name, or first_name and last_name; email, billing_email, phone_number, \
             address1-3, town, region, postcode, country, charge_sales_tax (Auto, Always, Never), \
             sales_tax_registration_number, default_payment_terms_in_days, locale, \
             contact_name_on_invoices, uses_contact_invoice_sequence",
            vec![],
        )
        .viewed(CONTACT_CREATE_VIEW),
        update(
            "freeagent.contact_update",
            "Change a contact's fields.",
            CONTACT,
            "the fields to change, as on freeagent.contact_create; status (Active, Hidden)",
        )
        .viewed(CONTACT_UPDATE_VIEW),
        delete("freeagent.contact_delete", "Delete a contact.", CONTACT)
            .viewed(CONTACT_DELETE_VIEW),
        list(
            "freeagent.invoices_list",
            "List invoices, paged, newest first with sort=-created_at. Use `view` for what is \
             open, overdue, draft or paid (or last_N_months, e.g. last_3_months, for a period), \
             and `contact`/`project` to narrow. nested_invoice_items=true includes each \
             invoice's lines.",
            INVOICE,
            vec![
                Param::text("view", "all (default), recent_open_or_overdue, open, overdue, open_or_overdue, draft, paid, scheduled_to_email, thank_you_emails, reminder_emails, or last_N_months (e.g. last_6_months)"),
                Param::sort(&["created_at", "updated_at"]),
                Param::url("contact", "Only this contact's"),
                Param::url("project", "Only this project's"),
                Param::updated_since(),
                Param::flag("nested_invoice_items", "Include each invoice's lines"),
            ],
        ),
        get(
            "freeagent.invoice_get",
            "Get one invoice with its lines (invoice_items), status, amounts due and paid.",
            INVOICE,
            vec![],
        ),
        create_with(
            "freeagent.invoice_create",
            "Create an invoice. It is always created as a Draft; send it with \
             freeagent.invoice_send_email or mark it sent with freeagent.invoice_transition. \
             To repeat an earlier invoice, freeagent.invoice_duplicate is quicker.",
            INVOICE,
            invoice_schema(&["contact", "dated_on", "payment_terms_in_days"]),
            vec![],
        )
        .viewed(INVOICE_CREATE_VIEW),
        update_with(
            "freeagent.invoice_update",
            "Change an invoice's fields or lines (only the fields given change). Its status \
             changes only through freeagent.invoice_transition.",
            INVOICE,
            invoice_schema(&[]),
        )
        .viewed(INVOICE_UPDATE_VIEW),
        delete("freeagent.invoice_delete", "Delete an invoice.", INVOICE)
            .viewed(INVOICE_DELETE_VIEW),
        invoice_duplicate(),
        transition(
            "freeagent.invoice_transition",
            "Change an invoice's status: mark_as_sent (also reopens a cancelled one), \
             mark_as_scheduled, mark_as_draft, mark_as_cancelled (writes off a sent invoice past \
             its due date as unpaid), convert_to_credit_note (a draft with a negative total). \
             There is no mark-as-paid: an invoice is paid by explaining the bank transaction that \
             paid it with freeagent.bank_transaction_explanation_create (paid_invoice).",
            INVOICE,
            INVOICE_TRANSITIONS,
        )
        .viewed(INVOICE_TRANSITION_VIEW),
        send_email(
            "freeagent.invoice_send_email",
            "Email an invoice to the customer as a PDF, and mark it sent.",
            INVOICE,
        ),
        pdf(
            "freeagent.invoice_pdf_get",
            "Download an invoice as a PDF, delivered to this conversation as a file.",
            INVOICE,
        ),
        report(
            "freeagent.invoice_timeline_get",
            "The company's invoice timeline: what was invoiced, sent and paid, with dates and amounts.",
            "/invoices/timeline",
            "freeagent_invoice_timeline",
            vec![],
        ),
        list(
            "freeagent.credit_notes_list",
            "List credit notes, paged.",
            CREDIT_NOTE,
            vec![
                Param::text("view", "all (default), recent_open_or_overdue, open, overdue, open_or_overdue, draft, refunded, or last_N_months"),
                Param::sort(&["created_at", "updated_at"]),
                Param::url("contact", "Only this contact's"),
                Param::url("project", "Only this project's"),
                Param::updated_since(),
                Param::flag("nested_credit_note_items", "Include each credit note's lines"),
            ],
        ),
        get("freeagent.credit_note_get", "Get one credit note with its lines.", CREDIT_NOTE, vec![]),
        create_with(
            "freeagent.credit_note_create",
            "Create a credit note (as a Draft). Refund it by explaining the bank transaction with \
             paid_invoice set to the credit note's url.",
            CREDIT_NOTE,
            credit_note_schema(&["contact", "dated_on", "payment_terms_in_days"]),
            vec![],
        ),
        update_with(
            "freeagent.credit_note_update",
            "Change a credit note's fields or lines.",
            CREDIT_NOTE,
            credit_note_schema(&[]),
        ),
        delete("freeagent.credit_note_delete", "Delete a credit note.", CREDIT_NOTE),
        transition(
            "freeagent.credit_note_transition",
            "Change a credit note's status: mark_as_sent (also reopens a cancelled one) or mark_as_draft.",
            CREDIT_NOTE,
            &["mark_as_sent", "mark_as_draft"],
        ),
        send_email("freeagent.credit_note_send_email", "Email a credit note to the customer as a PDF.", CREDIT_NOTE),
        pdf(
            "freeagent.credit_note_pdf_get",
            "Download a credit note as a PDF, delivered to this conversation as a file.",
            CREDIT_NOTE,
        ),
        list(
            "freeagent.estimates_list",
            "List estimates, quotes and proposals, paged.",
            ESTIMATE,
            [
                vec![Param::view(&["all", "recent", "draft", "non_draft", "sent", "approved", "rejected", "invoiced"])],
                Param::from_to(),
                vec![
                Param::url("contact", "Only this contact's"),
                Param::url("project", "Only this project's"),
                Param::url("invoice", "Only the ones billed on this invoice"),
                Param::updated_since(),
                Param::flag("nested_estimate_items", "Include each estimate's lines"),
                ],
            ]
            .concat(),
        ),
        get("freeagent.estimate_get", "Get one estimate with its lines.", ESTIMATE, vec![]),
        create(
            "freeagent.estimate_create",
            "Create an estimate, quote or proposal.",
            ESTIMATE,
            "required: contact (url), estimate_type (Estimate, Quote, Proposal), status (Draft), \
             reference, dated_on, currency; optional: project, notes, discount_percent, \
             client_contact_name, ec_status, include_sales_tax_on_total_value, estimate_items \
             [{item_type, description, quantity, price, sales_tax_rate, category}]",
            vec![],
        ),
        update(
            "freeagent.estimate_update",
            "Change an estimate's fields (its status changes through freeagent.estimate_transition).",
            ESTIMATE,
            "the fields to change, as on freeagent.estimate_create",
        ),
        delete("freeagent.estimate_delete", "Delete an estimate.", ESTIMATE),
        ToolSpec::write(
            "freeagent.estimate_duplicate",
            "Copy an estimate as a new Draft with the next reference, dated today; change it with freeagent.estimate_update.",
            object(Map::from_iter([("id".to_string(), ESTIMATE.id_prop())]), &["id"]),
            handler(|c, input| async move {
                let id = item_id(&input, "id")?;
                Ok(wrap_payload(duplicate(&c, ESTIMATE, &id).await?, &ESTIMATE.source()))
            }),
        ),
        transition(
            "freeagent.estimate_transition",
            "Change an estimate's status: mark_as_sent, mark_as_draft, mark_as_approved, \
             mark_as_rejected, or convert_to_invoice (makes an invoice of it; the answer's \
             `invoice` is the new invoice's url).",
            ESTIMATE,
            &["mark_as_sent", "mark_as_draft", "mark_as_approved", "mark_as_rejected", "convert_to_invoice"],
        ),
        send_email("freeagent.estimate_send_email", "Email an estimate to the customer as a PDF.", ESTIMATE),
        pdf(
            "freeagent.estimate_pdf_get",
            "Download an estimate as a PDF, delivered to this conversation as a file.",
            ESTIMATE,
        ),
        ToolSpec::write(
            "freeagent.estimate_item_create",
            "Add a line to an estimate.",
            object(
                Map::from_iter([
                    ("estimate".to_string(), url_field("The estimate")),
                    (
                        "estimate_item".to_string(),
                        json!({ "type": "object", "description": "The line: item_type (required: Hours, Days, Weeks, Months, Years, -no unit-, Products, Services, Training, Expenses, Comments, Bills, Discount, Credit), description, price (required), quantity, position, sales_tax_rate, sales_tax_status, category" }),
                    ),
                ]),
                &["estimate", "estimate_item"],
            ),
            handler(|c, input| async move {
                let estimate = super::spec::require_str(&input, "estimate")?.to_string();
                let item = require_object(&input, "estimate_item")?;
                let created = c
                    .post("/estimate_items", json!({ "estimate": estimate, "estimate_item": item }))
                    .await?;
                Ok(answer(created, &ESTIMATE_ITEM.source(), || "added the line".to_string()))
            }),
        ),
        update(
            "freeagent.estimate_item_update",
            "Change one estimate line.",
            ESTIMATE_ITEM,
            "the fields to change: item_type, description, price, quantity, position, sales_tax_rate, sales_tax_status, category",
        ),
        delete("freeagent.estimate_item_delete", "Remove one estimate line.", ESTIMATE_ITEM),
        list(
            "freeagent.recurring_invoices_list",
            "List recurring invoice profiles (frequency, next date, status), paged. FreeAgent's API only reads these.",
            RECURRING_INVOICE,
            vec![
                Param::view(&["draft", "active", "inactive"]),
                Param::url("contact", "Only this contact's"),
            ],
        ),
        get("freeagent.recurring_invoice_get", "Get one recurring invoice profile.", RECURRING_INVOICE, vec![]),
    ]
}
