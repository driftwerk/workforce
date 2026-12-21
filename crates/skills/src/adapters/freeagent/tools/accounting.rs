//! Accounting: the company, its chart of accounts, journals, VAT, capital
//! assets and the reports drawn from them.

use eyre::eyre;
use reqwest::Method;
use serde_json::{json, Map};

use super::super::client::Payload;
use super::spec::{
    answer, create, delete, get, handler, is_segment, item_id, list, object, report, require_str,
    update, Param, Resource, ToolSpec,
};

const CATEGORY: Resource = Resource::new("categories", "category").keyed_by("nominal code");
const JOURNAL_SET: Resource = Resource::new("journal_sets", "journal_set");
const VAT_RETURN: Resource =
    Resource::new("vat_returns", "vat_return").keyed_by("period end date (YYYY-MM-DD)");
const CAPITAL_ASSET: Resource = Resource::new("capital_assets", "capital_asset");

const VAT_MARKS: &[&str] = &[
    "mark_as_filed",
    "mark_as_unfiled",
    "mark_as_paid",
    "mark_as_unpaid",
];

fn vat_return_mark() -> ToolSpec {
    let props = Map::from_iter([
        ("id".to_string(), VAT_RETURN.id_prop()),
        (
            "mark".to_string(),
            json!({ "type": "string", "enum": VAT_MARKS, "description": "mark_as_filed or mark_as_unfiled the return; mark_as_paid or mark_as_unpaid one of its payments" }),
        ),
        (
            "payment_date".to_string(),
            json!({ "type": "string", "description": "With mark_as_paid or mark_as_unpaid: the payment's due date (YYYY-MM-DD), from freeagent.vat_return_get" }),
        ),
    ]);
    ToolSpec::write(
        "freeagent.vat_return_mark",
        "Record a VAT return as filed or not, or one of its payments as paid or not. This only \
         records it in FreeAgent; it neither files with HMRC nor pays.",
        object(props, &["id", "mark"]),
        handler(|c, input| async move {
            let period = item_id(&input, "id")?;
            let mark = require_str(&input, "mark")?;
            let mark = VAT_MARKS.iter().find(|m| **m == mark).ok_or_else(|| {
                eyre!(
                    "'mark' must be one of {}, not '{mark}'",
                    VAT_MARKS.join(", ")
                )
            })?;
            let base = VAT_RETURN.item_path(&period);
            let path = match *mark {
                "mark_as_filed" | "mark_as_unfiled" => format!("{base}/{mark}"),
                _ => {
                    let date = require_str(&input, "payment_date")?;
                    if !is_segment(date) {
                        return Err(eyre!("'payment_date' must be a date (YYYY-MM-DD)"));
                    }
                    format!("{base}/payments/{date}/{mark}")
                }
            };
            let marked = c.send(Method::PUT, &path, &[], Payload::None).await?;
            Ok(answer(marked, &VAT_RETURN.source(), || {
                format!("{mark} on {base}")
            }))
        }),
    )
}

pub(super) fn specs() -> Vec<ToolSpec> {
    vec![
        report(
            "freeagent.company",
            "Get the connected company's profile: name, type, base currency, VAT registration, and financial year end.",
            "/company",
            "freeagent_company",
            vec![],
        ),
        report(
            "freeagent.tax_timeline_get",
            "The company's upcoming tax deadlines: VAT, corporation tax, payroll and filings, with dates.",
            "/company/tax_timeline",
            "freeagent_tax_timeline",
            vec![],
        ),
        report(
            "freeagent.categories_list",
            "List accounting categories (the chart of accounts: income, cost of sales, admin \
             expenses, general), each with the `url` that invoice lines, bills, expenses and \
             explanations take as `category`.",
            "/categories",
            "freeagent_categories",
            vec![Param::flag("sub_accounts", "List sub-accounts (e.g. 602-1) in place of their parents")],
        ),
        get("freeagent.category_get", "Get one category.", CATEGORY, vec![]),
        list(
            "freeagent.journal_sets_list",
            "List journal sets (manual journals), paged.",
            JOURNAL_SET,
            [
                Param::from_to(),
                vec![
                    Param::updated_since(),
                    Param::text("tag", "Only sets with this tag"),
                ],
            ]
            .concat(),
        ),
        get("freeagent.journal_set_get", "Get one journal set with its entries.", JOURNAL_SET, vec![]),
        create(
            "freeagent.journal_set_create",
            "Post a manual journal. Its entries share one date and must balance.",
            JOURNAL_SET,
            "required: dated_on, description, journal_entries [{category (url), debit_value \
             (negative for a credit), description, user (url, for user categories), \
             capital_asset_type, stock_item, stock_altering_quantity, contact, property}]; \
             optional: tag",
            vec![],
        ),
        update(
            "freeagent.journal_set_update",
            "Change a journal set. In journal_entries, an entry with its `url` changes that entry, \
             `{url, _destroy: true}` removes it, and one without `url` is added.",
            JOURNAL_SET,
            "the fields to change, as on freeagent.journal_set_create",
        ),
        delete("freeagent.journal_set_delete", "Delete a journal set.", JOURNAL_SET),
        report(
            "freeagent.journal_opening_balances_get",
            "The opening balances journal, with its bank account and stock item balances.",
            "/journal_sets/opening_balances",
            "freeagent_opening_balances",
            vec![],
        ),
        report(
            "freeagent.vat_returns_list",
            "List VAT returns with their periods, amounts, filing status and payments.",
            "/vat_returns",
            "freeagent_vat_returns",
            vec![],
        ),
        get("freeagent.vat_return_get", "Get one VAT return with its boxes and payments.", VAT_RETURN, vec![]),
        vat_return_mark(),
        list(
            "freeagent.capital_assets_list",
            "List capital assets, paged.",
            CAPITAL_ASSET,
            vec![
                Param::view(&["all", "disposed", "disposable"]),
                Param::flag("include_history", "Include purchase, depreciation, disposal and allowance history"),
            ],
        ),
        get(
            "freeagent.capital_asset_get",
            "Get one capital asset.",
            CAPITAL_ASSET,
            vec![Param::flag("include_history", "Include its purchase, depreciation, disposal and allowance history")],
        ),
        report(
            "freeagent.profit_and_loss_summary",
            "Profit and Loss summary. Defaults to the current accounting year to date; narrow \
             with from_date/to_date (at most 12 months, or within one accounting year) or \
             accounting_period (YYYY/YY).",
            "/accounting/profit_and_loss/summary",
            "freeagent_profit_and_loss",
            [
                Param::from_to(),
                vec![Param::text("accounting_period", "Accounting period, e.g. 2024/25")],
            ]
            .concat(),
        ),
        report(
            "freeagent.balance_sheet_get",
            "Balance sheet as at a date (default today).",
            "/accounting/balance_sheet",
            "freeagent_balance_sheet",
            vec![Param::date("as_at_date", "The date")],
        ),
        report(
            "freeagent.trial_balance_get",
            "Trial balance: every category's balance. With only to_date, from the start of that \
             accounting period. Prefer each row's `display_nominal_code`.",
            "/accounting/trial_balance/summary",
            "freeagent_trial_balance",
            Param::from_to(),
        ),
        report(
            "freeagent.accounting_transactions_list",
            "The ledger's transactions over a period (at most 12 months; default this accounting \
             period to date), optionally for one nominal code.",
            "/accounting/transactions",
            "freeagent_accounting_transactions",
            [
                Param::from_to(),
                vec![Param::text("nominal_code", "Only this category's, e.g. 250")],
            ]
            .concat(),
        ),
        report(
            "freeagent.cashflow_get",
            "Money in and out across the bank accounts over a period, by month.",
            "/cashflow",
            "freeagent_cashflow",
            Param::from_to().into_iter().map(Param::required).collect(),
        ),
    ]
}
