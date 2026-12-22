//! Banking: accounts, their transactions and statements, and explaining
//! each transaction — what it paid, what paid it, or where it moved.

use eyre::{eyre, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};

use super::super::client::Payload;
use super::files::{attachment, attachment_schema, file_input};
use super::spec::{
    answer, create_with, delete, described, get, handler, item_id, list, object, require_str,
    update_with, wrap_payload, Param, Resource, ToolSpec, CONNECTION,
};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

const BANK_ACCOUNT: Resource = Resource::new("bank_accounts", "bank_account");
const BANK_TRANSACTION: Resource = Resource::new("bank_transactions", "bank_transaction");
const EXPLANATION: Resource = Resource::new(
    "bank_transaction_explanations",
    "bank_transaction_explanation",
);
const ATTACHMENT: Resource = Resource::new("attachments", "attachment");

/// What an approval card shows of an explanation: the transaction it
/// explains, when, how much, and what it was.
const EXPLAINED: &[FieldSpec] = &[
    FieldSpec::new(
        "Date",
        FieldKind::Date,
        &["/bank_transaction_explanation/dated_on"],
    ),
    FieldSpec::new(
        "On the bank statement",
        FieldKind::Ref,
        &["/bank_transaction_explanation/bank_transaction"],
    ),
    FieldSpec::new(
        "Amount",
        FieldKind::Amount,
        &["/bank_transaction_explanation/gross_value"],
    ),
    FieldSpec::new(
        "Category",
        FieldKind::Ref,
        &["/bank_transaction_explanation/category"],
    ),
    FieldSpec::new(
        "Pays invoice",
        FieldKind::Ref,
        &["/bank_transaction_explanation/paid_invoice"],
    ),
    FieldSpec::new(
        "Pays bill",
        FieldKind::Ref,
        &["/bank_transaction_explanation/paid_bill"],
    ),
    FieldSpec::new(
        "Transfer to",
        FieldKind::Ref,
        &["/bank_transaction_explanation/transfer_bank_account"],
    ),
    FieldSpec::new(
        "Note",
        FieldKind::Text,
        &["/bank_transaction_explanation/description"],
    ),
];

const EXPLAIN_VIEW: ViewSpec = ViewSpec {
    one: "explain a bank transaction",
    many: "explain {n} bank transactions",
    service: "FreeAgent",
    connection: CONNECTION,
    fields: EXPLAINED,
    undo: Undo::Undoable,
};

const REEXPLAIN_VIEW: ViewSpec = ViewSpec {
    one: "change a bank transaction's explanation",
    many: "change {n} bank transactions' explanations",
    ..EXPLAIN_VIEW
};

const UNEXPLAIN_VIEW: ViewSpec = ViewSpec {
    one: "delete a bank transaction's explanation",
    many: "delete {n} bank transactions' explanations",
    service: "FreeAgent",
    connection: CONNECTION,
    fields: &[FieldSpec::new("Explanation", FieldKind::Ref, &["/id"])],
    undo: Undo::Delete,
};

/// The most files FreeAgent takes in one call to an explanation.
const ATTACHMENTS_PER_CALL: usize = 10;

fn field(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

fn explanation_fields() -> Map<String, Value> {
    Map::from_iter(
        [
            ("bank_transaction", field("string", "The transaction being explained: its full `url` (from freeagent.bank_transactions_list)")),
            ("bank_account", field("string", "Instead of bank_transaction: the account's `url`, to record a new transaction together with its explanation")),
            ("dated_on", field("string", "Date (YYYY-MM-DD), normally the transaction's")),
            ("gross_value", field("number", "Amount this explanation covers, in the account's currency, signed as the transaction is: negative for money out, positive for money in")),
            ("description", field("string", "What it was (not needed for an invoice receipt or a transfer)")),
            ("category", field("string", "For spending or income: the category's `url` from freeagent.categories_list (e.g. a 2xx admin expense such as travel, or an income category)")),
            ("paid_invoice", field("string", "Money in that pays an invoice: the invoice's `url`; also a credit note's `url` for a refund of it. Marks the invoice paid by this amount")),
            ("paid_bill", field("string", "Money out that pays a bill: the bill's `url`")),
            ("paid_user", field("string", "Money paid to or from a user (salary, expenses, a director's loan): the user's `url`; without category it is a Smart User Payment")),
            ("transfer_bank_account", field("string", "A move between the business's own accounts: the other account's `url`. FreeAgent explains the other side too")),
            ("foreign_currency_value", field("number", "For an invoice or bill in another currency: the amount in that currency")),
            ("sales_tax_rate", field("number", "VAT rate in percent, e.g. 20; omitted, the category's default")),
            ("sales_tax_value", field("number", "VAT amount, to override the computed one")),
            ("sales_tax_status", json!({ "type": "string", "enum": ["TAXABLE", "EXEMPT", "OUT_OF_SCOPE"] })),
            ("second_sales_tax_rate", field("number", "Second sales tax rate (US/Universal companies)")),
            ("second_sales_tax_value", field("number", "Second sales tax amount, to override the computed one")),
            ("second_sales_tax_status", json!({ "type": "string", "enum": ["TAXABLE", "EXEMPT", "OUT_OF_SCOPE"] })),
            ("ec_status", json!({ "type": "string", "enum": ["UK/Non-EC", "EC Goods", "EC Services", "Reverse Charge", "EC VAT MOSS"] })),
            ("place_of_supply", field("string", "EU country of supply, with EC VAT MOSS only")),
            ("project", field("string", "Project to rebill the cost to: its `url`")),
            ("rebill_type", json!({ "type": "string", "enum": ["cost", "markup", "price"], "description": "How a rebilled cost is charged on" })),
            ("rebill_factor", field("number", "Markup fraction or price, with rebill_type markup or price")),
            ("receipt_reference", field("string", "Receipt reference")),
            ("cheque_number", field("string", "Cheque number")),
            ("marked_for_review", field("boolean", "Flag it for an accountant to review")),
            ("stock_item", field("string", "Stock item bought or sold: its `url`")),
            ("stock_altering_quantity", field("number", "How many of the stock item")),
            ("disposed_asset", field("string", "Capital asset sold: its `url`")),
            ("property", field("string", "Property, for landlord companies: its `url`")),
            ("direct_contact", field("string", "Opening balance receipts and payments (categories 681, 796): the contact's `url`")),
            ("tracking_group_labels", json!({ "type": "array", "items": { "type": "string" }, "description": "Tracking label urls; replaces every label, [] clears them" })),
        ]
        .map(|(k, v)| (k.to_string(), v)),
    )
}

fn explanation_schema(required: &[&str]) -> Value {
    object(explanation_fields(), required)
}

const EXPLAIN: &str = "Explain a bank transaction: say what it was, so FreeAgent books it. \
    Find what needs explaining with freeagent.bank_transactions_list (bank_account=<the \
    account's url>, view=unexplained); each transaction carries `amount` and \
    `unexplained_amount` (negative is money out). Then create one explanation with \
    bank_transaction=<its url>, dated_on, gross_value (signed like the transaction) and exactly \
    one kind: \
    paid_invoice=<invoice url> for a customer paying an invoice (find it with \
    freeagent.invoices_list view=open_or_overdue; this marks the invoice paid); \
    paid_bill=<bill url> for paying a supplier's bill (freeagent.bills_list view=open_or_overdue); \
    transfer_bank_account=<other account url> for a move between the business's own accounts; \
    category=<category url> (from freeagent.categories_list) with a description for any other \
    spending or income, plus sales_tax_rate where VAT applies; or paid_user=<user url> for money \
    to or from a person. \
    To split one transaction (one payment covering two invoices, or a card payment that is part \
    travel and part subsistence), create one explanation per part against the same \
    bank_transaction, each with its own gross_value; together they must add up to the \
    transaction's amount, and `unexplained_amount` shows what is left. Attach a receipt \
    afterwards with freeagent.bank_transaction_explanation_attach.";

fn statement_upload() -> ToolSpec {
    let row = json!({
        "type": "object",
        "properties": {
            "dated_on": field("string", "Date (YYYY-MM-DD)"),
            "amount": field("number", "Signed: negative for money out, positive for money in"),
            "description": field("string", "The bank's description"),
            "fitid": field("string", "The bank's unique id for the transaction"),
            "transaction_type": json!({ "type": "string", "enum": ["CREDIT", "DEBIT", "INT", "DIV", "FEE", "SRVCHG", "DEP", "ATM", "POS", "XFER", "CHECK", "PAYMENT", "CASH", "DIRECTDEP", "DIRECTDEBIT", "REPEATPMT", "OTHER"], "description": "Default OTHER. CREDIT, DIV, DEP, DIRECTDEP are always money in; DEBIT, FEE, SRVCHG, XFER, CHECK, PAYMENT, CASH, DIRECTDEBIT, REPEATPMT always money out" }),
        },
        "required": ["dated_on", "amount"],
    });
    let props = Map::from_iter([
        ("bank_account".to_string(), field("string", "The account's full `url`")),
        (
            "statement".to_string(),
            json!({ "type": "array", "items": row, "description": "The transactions, as rows" }),
        ),
        (
            "file".to_string(),
            described(
                attachment_schema(),
                "Instead of rows: a statement file (OFX or QBO best; QIF and some CSV layouts work)",
            ),
        ),
    ]);
    ToolSpec::write(
        "freeagent.bank_statement_upload",
        "Upload bank transactions into an account, as rows or as a statement file. FreeAgent \
         skips a transaction it already has (same date, amount and description), so upload whole \
         days. An accepted upload may still import nothing: check with \
         freeagent.bank_transactions_list (last_uploaded=true).",
        object(props, &["bank_account"]),
        handler(|c, input| async move {
            let account = require_str(&input, "bank_account")?.to_string();
            let query = [("bank_account", account)];
            let payload = match (&input["statement"], &input["file"]) {
                (Value::Array(rows), Value::Null) if !rows.is_empty() => {
                    Payload::Json(json!({ "statement": rows }))
                }
                (Value::Null, file @ Value::Object(_)) => {
                    let file = file_input(file)?;
                    Payload::File {
                        field: "statement",
                        bytes: file.bytes,
                        file_name: file.file_name,
                        mime: file.content_type,
                    }
                }
                _ => {
                    return Err(eyre!(
                        "give exactly one of 'statement' (a non-empty array of rows) or 'file'"
                    ))
                }
            };
            let uploaded = c
                .send(
                    Method::POST,
                    "/bank_transactions/statement",
                    &query,
                    payload,
                )
                .await?;
            Ok(answer(uploaded, "freeagent_bank_statement", || {
                "uploaded; list the account's transactions with last_uploaded=true to see what was imported"
                    .to_string()
            }))
        }),
    )
}

fn attachments_path(input: &Value) -> Result<String> {
    Ok(format!(
        "{}/attachments",
        EXPLANATION.item_path(&item_id(input, "id")?)
    ))
}

fn explanation_attach() -> ToolSpec {
    let props = Map::from_iter([
        ("id".to_string(), EXPLANATION.id_prop()),
        (
            "attachments".to_string(),
            json!({ "type": "array", "items": attachment_schema(), "minItems": 1, "maxItems": ATTACHMENTS_PER_CALL, "description": "The files: receipts, invoices (up to 10 a call, 50 an explanation)" }),
        ),
    ]);
    ToolSpec::write(
        "freeagent.bank_transaction_explanation_attach",
        "Attach receipts or other files to a bank transaction explanation.",
        object(props, &["id", "attachments"]),
        handler(|c, input| async move {
            let path = attachments_path(&input)?;
            let files = input["attachments"]
                .as_array()
                .filter(|files| (1..=ATTACHMENTS_PER_CALL).contains(&files.len()))
                .ok_or_else(|| eyre!("'attachments' must hold 1 to {ATTACHMENTS_PER_CALL} files"))?
                .iter()
                .map(attachment)
                .collect::<Result<Vec<_>>>()?;
            let attached = c.post(&path, json!({ "attachments": files })).await?;
            Ok(answer(attached, &ATTACHMENT.list_source(), || {
                format!("attached to {path}")
            }))
        }),
    )
}

fn explanation_attachments_list() -> ToolSpec {
    ToolSpec::read(
        "freeagent.bank_transaction_explanation_attachments_list",
        "List the files attached to a bank transaction explanation; read one with freeagent.attachment_get.",
        object(Map::from_iter([("id".to_string(), EXPLANATION.id_prop())]), &["id"]),
        handler(|c, input| async move {
            let path = attachments_path(&input)?;
            Ok(wrap_payload(c.get(&path, &[]).await?, &ATTACHMENT.list_source()))
        }),
    )
}

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        list(
            "freeagent.bank_accounts_list",
            "List the business's bank accounts and their balances, such as its HSBC or Revolut \
             Business feeds. Each account's `url` is what freeagent.bank_transactions_list takes.",
            BANK_ACCOUNT,
            vec![Param::view(&["standard_bank_accounts", "credit_card_accounts", "paypal_accounts"])],
        ),
        get("freeagent.bank_account_get", "Get one bank account with its balance.", BANK_ACCOUNT, vec![]),
        list(
            "freeagent.bank_transactions_list",
            "List one bank account's transactions, paged; view=unexplained lists what still \
             needs explaining. Each transaction has `amount` and `unexplained_amount` (negative \
             is money out) and its explanations. Narrow by from_date/to_date.",
            BANK_TRANSACTION,
            [
                vec![
                    Param::url("bank_account", "The account (from freeagent.bank_accounts_list)").required(),
                    Param::view(&["all", "unexplained", "explained", "manual", "imported", "marked_for_review"]),
                ],
                Param::from_to(),
                vec![
                    Param::updated_since(),
                    Param::flag("last_uploaded", "Only the last statement uploaded"),
                ],
            ]
            .concat(),
        ),
        get(
            "freeagent.bank_transaction_get",
            "Get one bank transaction with its explanations and what is left unexplained.",
            BANK_TRANSACTION,
            vec![],
        ),
        delete(
            "freeagent.bank_transaction_delete",
            "Delete a bank transaction; FreeAgent allows it only while it has no explanations.",
            BANK_TRANSACTION,
        ),
        statement_upload(),
        list(
            "freeagent.bank_transaction_explanations_list",
            "List the explanations booked in one bank account, paged.",
            EXPLANATION,
            [
                vec![Param::url("bank_account", "The account").required()],
                Param::from_to(),
                vec![Param::updated_since()],
            ]
            .concat(),
        ),
        get(
            "freeagent.bank_transaction_explanation_get",
            "Get one bank transaction explanation.",
            EXPLANATION,
            vec![],
        ),
        create_with(
            "freeagent.bank_transaction_explanation_create",
            EXPLAIN,
            EXPLANATION,
            explanation_schema(&["dated_on", "gross_value"]),
            vec![],
        )
        .viewed(EXPLAIN_VIEW),
        update_with(
            "freeagent.bank_transaction_explanation_update",
            "Change an explanation (only the fields given change): re-categorise it, point it at \
             another invoice or bill, or change its amount to re-split a transaction.",
            EXPLANATION,
            explanation_schema(&[]),
        )
        .viewed(REEXPLAIN_VIEW),
        delete(
            "freeagent.bank_transaction_explanation_delete",
            "Delete an explanation, leaving that part of the transaction unexplained (and the \
             invoice or bill it paid unpaid again).",
            EXPLANATION,
        )
        .viewed(UNEXPLAIN_VIEW),
        explanation_attach(),
        explanation_attachments_list(),
        get(
            "freeagent.attachment_get",
            "Get an attachment's details: file name, type, size and a signed `content_src` link to the file that expires at `expires_at`.",
            ATTACHMENT,
            vec![],
        ),
        delete("freeagent.attachment_delete", "Delete an attachment.", ATTACHMENT),
    ]
}
