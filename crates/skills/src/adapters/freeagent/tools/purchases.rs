//! Buying: bills from suppliers and expenses people claim.

use super::spec::{create, delete, get, list, update, Param, Resource, ToolSpec, CONNECTION};
use workforce_agent::tools::view::{FieldKind, FieldSpec, Undo, ViewSpec};

const BILL_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "record a supplier's bill",
    many: "record {n} supplier bills",
    service: "FreeAgent",
    connection: CONNECTION,
    fields: &[
        FieldSpec::new("Supplier", FieldKind::Ref, &["/bill/contact"]),
        FieldSpec::new("Date", FieldKind::Date, &["/bill/dated_on"]),
        FieldSpec::new("Due", FieldKind::Date, &["/bill/due_on"]),
        FieldSpec::new("Reference", FieldKind::Mono, &["/bill/reference"]),
        FieldSpec::new("Comments", FieldKind::Text, &["/bill/comments"]),
    ],
    undo: Undo::Undoable,
};

const BILL_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "change a bill",
    many: "change {n} bills",
    fields: &[
        FieldSpec::new("Bill", FieldKind::Ref, &["/id"]),
        FieldSpec::new("Supplier", FieldKind::Ref, &["/bill/contact"]),
        FieldSpec::new("Date", FieldKind::Date, &["/bill/dated_on"]),
        FieldSpec::new("Due", FieldKind::Date, &["/bill/due_on"]),
        FieldSpec::new("Reference", FieldKind::Mono, &["/bill/reference"]),
    ],
    ..BILL_CREATE_VIEW
};

const BILL_DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a bill",
    many: "delete {n} bills",
    fields: &[FieldSpec::new("Bill", FieldKind::Ref, &["/id"])],
    undo: Undo::Delete,
    ..BILL_CREATE_VIEW
};

const BILL: Resource = Resource::new("bills", "bill");
const EXPENSE: Resource = Resource::new("expenses", "expense");

const BILL_FIELDS: &str = "required: contact (url), dated_on, due_on, bill_items (up to 40: \
    [{category (url, required), total_value or total_value_ex_tax, description, sales_tax_rate \
    (or \"Auto\" for the category's), manual_sales_tax_amount, sales_tax_status (TAXABLE, EXEMPT, \
    OUT_OF_SCOPE), quantity, unit, project}]); optional: reference, payment_reference, currency, \
    input_total_values_inc_tax, ec_status, comments, project, rebill_type (cost, markup, price), \
    rebill_factor, recurring (Weekly … Annually), recurring_end_date, attachment {data (base64, \
    max 5 MB), file_name, content_type (e.g. application/x-pdf, image/png), description}";

const EXPENSE_FIELDS: &str = "required: user (url), category (url), dated_on, description, \
    gross_value (negative for money spent); optional: currency, sales_tax_rate, \
    manual_sales_tax_amount, sales_tax_status, ec_status, receipt_reference, project, \
    rebill_type, rebill_factor, recurring, recurring_end_date, attachment {data (base64, max \
    5 MB), file_name, content_type (e.g. application/x-pdf, image/png), description}; mileage \
    claims take mileage, vehicle_type (Car, Motorcycle, Bicycle), engine_type, engine_size in \
    place of category and gross_value";

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        list(
            "freeagent.bills_list",
            "List bills (money the company owes suppliers), paged. view=open_or_overdue lists \
             what is still to pay; nested_bill_items=true includes each bill's lines.",
            BILL,
            [
                vec![Param::view(&[
                    "all",
                    "open",
                    "overdue",
                    "open_or_overdue",
                    "open_or_overdue_payments",
                    "open_or_overdue_refunds",
                    "paid",
                    "recurring",
                    "hire_purchase",
                    "cis",
                ])],
                Param::from_to(),
                vec![
                    Param::updated_since(),
                    Param::url("contact", "Only this supplier's"),
                    Param::url("project", "Only this project's"),
                    Param::flag("nested_bill_items", "Include each bill's lines"),
                ],
            ]
            .concat(),
        ),
        get(
            "freeagent.bill_get",
            "Get one bill with its lines.",
            BILL,
            vec![],
        ),
        create(
            "freeagent.bill_create",
            "Record a supplier's bill.",
            BILL,
            BILL_FIELDS,
            vec![],
        )
        .viewed(BILL_CREATE_VIEW),
        update(
            "freeagent.bill_update",
            "Change a bill (only the fields given change). In bill_items, a line with its `url` \
             changes that line, `{url, _destroy: 1}` removes it, and one without `url` is added.",
            BILL,
            "the fields to change, as on freeagent.bill_create",
        )
        .viewed(BILL_UPDATE_VIEW),
        delete("freeagent.bill_delete", "Delete a bill.", BILL).viewed(BILL_DELETE_VIEW),
        list(
            "freeagent.expenses_list",
            "List expenses people have claimed, paged.",
            EXPENSE,
            [
                vec![Param::view(&["recent", "recurring"])],
                Param::from_to(),
                vec![
                    Param::updated_since(),
                    Param::url("project", "Only this project's"),
                ],
            ]
            .concat(),
        ),
        get("freeagent.expense_get", "Get one expense.", EXPENSE, vec![]),
        create(
            "freeagent.expense_create",
            "Record an expense claim.",
            EXPENSE,
            EXPENSE_FIELDS,
            vec![],
        ),
        update(
            "freeagent.expense_update",
            "Change an expense (only the fields given change).",
            EXPENSE,
            "the fields to change, as on freeagent.expense_create",
        ),
        delete("freeagent.expense_delete", "Delete an expense.", EXPENSE),
    ]
}
