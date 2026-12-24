//! The one way a person lets a skill of theirs read their bank (DW-1084):
//! its card in their own Desk, ticking the accounts it may read.
//!
//! - `GET /api/approvals/{request_id}/bank` lists the person's accounts,
//!   read live and without balances, for the card to tick.
//! - `POST /api/approvals/{request_id}/bank {accounts}` allows it for the
//!   ticked accounts: the skill's tools grant and its bank grant, made only
//!   by the decision that wins the ask, first-wins across replicas.
//!
//! Only the person the ask is of answers it, from a paired Desk device:
//! never an agent, a boss, Act fully, Allow all, Slack or a web session.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use workforce_core::policy::PermissionChoice;
use workforce_skills::adapters::bank::tools::Choice;

use super::decide::{
    approvable, claimed, kept_in, person_on, refused, settle, DecideError, Decided, Decider,
    DecisionQuery,
};
use super::grant::{self, Ask};
use super::store::{PendingApproval, PendingApprovalStore, Target};
use crate::gateway::GatewayState;
use crate::serve::AgentService;
use crate::skill_bank::TickedAccount;
use crate::skill_consent::{Consent, Surface};

/// What a bank skill's ask answers anywhere but a paired Desk.
const ONLY_IN_DESK: &str = "Allow it in Desk.";

/// One account the person ticked, as the card names it.
#[derive(Debug, Deserialize)]
pub(crate) struct Pick {
    connection: String,
    account: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AllowBody {
    accounts: Vec<Pick>,
}

/// A bank skill's ask waiting on the person answering it, and where it is
/// kept.
struct Asking {
    person: String,
    svc: Arc<AgentService>,
    store: Arc<dyn PendingApprovalStore>,
    asker: Arc<AgentService>,
    row: PendingApproval,
    targets: Vec<Target>,
    ask: Ask,
}

fn decide_refusal(e: DecideError) -> Response {
    match e {
        DecideError::Unknown => refused(StatusCode::NOT_FOUND, "no such approval request"),
        DecideError::NotAnApprover => refused(
            StatusCode::FORBIDDEN,
            "you are not an approver of this request",
        ),
        DecideError::NotOffered(why) => refused(StatusCode::CONFLICT, why),
        DecideError::Failed(e) => {
            tracing::warn!(error = %e, "a bank skill's ask couldn't be answered");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not record the decision; retry",
            )
        }
    }
}

/// The bank skill's ask `request_id`, pending on the person a paired Desk
/// device of theirs belongs to, who it asks, when the skill still stands
/// to read their bank; else the refusal to answer with.
async fn asking(
    state: &GatewayState,
    headers: &HeaderMap,
    token: Option<&str>,
    request_id: &str,
) -> Result<Asking, Response> {
    let (person, device) = person_on(state, headers, token).await?;
    if device.is_none() {
        return Err(refused(StatusCode::FORBIDDEN, ONLY_IN_DESK));
    }
    let (svc, store) = kept_in(&state.registry).map_err(decide_refusal)?;
    let (row, targets) =
        approvable(store.as_ref(), request_id, Decider::Person(&person)).map_err(decide_refusal)?;
    let ask = Ask::of_row(&row)
        .filter(Ask::reads_bank)
        .ok_or_else(|| decide_refusal(DecideError::Unknown))?;
    if row.requester_id != person {
        return Err(decide_refusal(DecideError::NotAnApprover));
    }
    if !row.is_pending() {
        return Err(refused(StatusCode::CONFLICT, "already_resolved"));
    }
    let asker = super::resume::resume_service(&state.registry, &row)
        .ok_or_else(|| decide_refusal(DecideError::Unknown))?;
    grant::bank_standing(&person, &ask.skill)
        .map_err(|refusal| refused(StatusCode::CONFLICT, &refusal.to_string()))?;
    Ok(Asking {
        person,
        svc,
        store,
        asker,
        row,
        targets,
        ask,
    })
}

/// The accounts `person` may tick now, read as them.
async fn choices(asker: &AgentService, person: &str) -> Vec<Choice> {
    workforce_agent::runner::CURRENT_USER_ID
        .scope(person.to_string(), crate::skill_loader::bank_choices(asker))
        .await
}

/// How the card and Settings name `choice`.
fn label(choice: &Choice) -> String {
    match choice
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => format!("{name} {}", choice.number),
        None => choice.number.clone(),
    }
}

/// The accounts `picks` tick, each among `choices`, once each; refused when
/// none is ticked or one isn't the person's now.
fn ticked(picks: &[Pick], choices: &[Choice]) -> Result<Vec<TickedAccount>, &'static str> {
    if picks.is_empty() {
        return Err("Tick at least one account it may read.");
    }
    let wanted: BTreeSet<(&str, &str)> = picks
        .iter()
        .map(|p| (p.connection.as_str(), p.account.as_str()))
        .collect();
    let found: Vec<TickedAccount> = choices
        .iter()
        .filter(|c| wanted.contains(&(c.connection.as_str(), c.account.as_str())))
        .map(|c| TickedAccount {
            connection: c.connection.clone(),
            account: c.account.clone(),
            label: label(c),
        })
        .collect();
    match found.len() == wanted.len() {
        true => Ok(found),
        false => Err("One of the ticked accounts isn't one of your bank accounts now. Look again and tick from the list."),
    }
}

/// `GET /api/approvals/{request_id}/bank`: the card's question, what the
/// skill may do, and the person's accounts to tick, without balances.
pub(crate) async fn accounts(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    Query(query): Query<DecisionQuery>,
) -> Response {
    let asked = match asking(&state, &headers, query.token(), &request_id).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let accounts: Vec<_> = choices(&asked.asker, &asked.person)
        .await
        .iter()
        .map(|c| {
            json!({
                "connection": c.connection,
                "account": c.account,
                "label": label(c),
                "type": c.kind,
                "currency": c.currency,
            })
        })
        .collect();
    Json(json!({
        "question": asked.ask.question(&crate::desk_crew::name_of(&asked.asker)),
        "lines": asked.ask.lines(),
        "accounts": accounts,
    }))
    .into_response()
}

/// `POST /api/approvals/{request_id}/bank {accounts: [{connection,
/// account}]}`: the person allows the skill to read the accounts ticked.
/// Answers `{"status": "approved" | "already_resolved", "resolved_by"?}`.
pub(crate) async fn allow(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    Query(query): Query<DecisionQuery>,
    Json(body): Json<AllowBody>,
) -> Response {
    let asked = match asking(&state, &headers, query.token(), &request_id).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let Some(grants) = crate::skill_bank::installed() else {
        return refused(StatusCode::CONFLICT, crate::skill_bank::NO_STORE);
    };
    let Some(build) = asked.ask.build.clone() else {
        return decide_refusal(DecideError::NotOffered(
            "The helper changed since you were asked, so it has to ask again.",
        ));
    };
    let granting = match grant::checked(
        Consent::for_service(&asked.asker, &asked.person, Surface::Approval),
        &asked.row,
        false,
        &crate::desk_crew::name_of(&asked.asker),
    ) {
        Ok(granting) => granting,
        Err(e) => return decide_refusal(e),
    };
    let ticked = match ticked(&body.accounts, &choices(&asked.asker, &asked.person).await) {
        Ok(ticked) => ticked,
        Err(why) => return refused(StatusCode::UNPROCESSABLE_ENTITY, why),
    };
    let decider = Decider::Person(&asked.person);
    let choice = PermissionChoice::AllowOnce;
    let row = match claimed(
        &asked.svc,
        asked.store.as_ref(),
        asked.row,
        &asked.targets,
        decider,
        choice,
    ) {
        Ok(Decided::Resolved(row)) => row,
        Ok(Decided::AlreadyResolved(row)) => {
            return Json(json!({
                "status": "already_resolved",
                "resolved_by": row.resolved_by,
            }))
            .into_response()
        }
        Err(e) => return decide_refusal(e),
    };
    if let Err(e) = granting.make() {
        return decide_refusal(e);
    }
    if let Err(e) = grants
        .grant(&asked.person, &asked.ask.skill, &build, &ticked)
        .await
    {
        tracing::warn!(error = %format!("{e:#}"), skill = %asked.ask.skill, "a skill's bank grant won but wasn't kept");
        return refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Its bank access couldn't be kept, so it reads nothing: ask it again.",
        );
    }
    tracing::info!(
        target: "sentinel.audit",
        skill = %asked.ask.skill, person = %asked.person, request = %row.request_id,
        accounts = ticked.len(),
        "a person let a skill of theirs read their bank"
    );
    settle(
        &state.registry,
        asked.svc,
        asked.store,
        vec![(row.clone(), choice)],
        decider,
    );
    Json(json!({ "status": row.status })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(connection: &str, account: &str, name: Option<&str>) -> Choice {
        Choice {
            connection: connection.into(),
            account: account.into(),
            name: name.map(str::to_string),
            number: "•••• 1234".into(),
            kind: "checking".into(),
            currency: "GBP".into(),
        }
    }

    fn pick(connection: &str, account: &str) -> Pick {
        Pick {
            connection: connection.into(),
            account: account.into(),
        }
    }

    #[test]
    fn only_accounts_the_person_has_now_are_ticked_once_each() {
        let choices = [
            choice("natwest", "1", Some("Current")),
            choice("natwest", "2", None),
            choice("revolut", "1", Some(" ")),
        ];
        assert!(ticked(&[], &choices).is_err());
        assert!(ticked(&[pick("natwest", "9")], &choices).is_err());
        assert!(
            ticked(&[pick("natwest", "1"), pick("monzo", "1")], &choices).is_err(),
            "one forged account refuses them all"
        );
        let kept = ticked(
            &[
                pick("natwest", "1"),
                pick("natwest", "1"),
                pick("revolut", "1"),
            ],
            &choices,
        )
        .unwrap();
        assert_eq!(
            kept,
            [
                TickedAccount {
                    connection: "natwest".into(),
                    account: "1".into(),
                    label: "Current •••• 1234".into(),
                },
                TickedAccount {
                    connection: "revolut".into(),
                    account: "1".into(),
                    label: "•••• 1234".into(),
                },
            ]
        );
    }
}
