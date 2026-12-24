//! Deciding a routed approval, however the approver answers: a button in a
//! Slack DM, Desk's `POST /api/approvals/{request_id}/decision`, or several
//! of a batch's card at once (`POST /api/approvals/decisions`), which the
//! card reads at `GET /api/approvals/batches/{batch}`. The first decision
//! of each request wins; it rewrites the approvers' Slack cards and resumes
//! the run that asked once the decision is answered: the resumed run is a
//! whole turn, which no answer waits on and no caller hanging up can stop.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use workforce_agent::tools::view::ApprovalView;
use workforce_core::policy::PermissionChoice;

use super::store::{ApprovalOutcome, PendingApproval, PendingApprovalStore, Target};
use crate::agent_registry::AgentRegistry;
use crate::gateway::{resolve_caller_context, AuthFailure, GatewayState};
use crate::serve::AgentService;

/// Who answers a routed approval.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Decider<'a> {
    /// A Slack user, by their Slack id.
    Slack(&'a str),
    /// A person, by their identity id.
    Person(&'a str),
}

impl Decider<'_> {
    /// Whether they are one of the request's approvers.
    pub(crate) fn eligible(&self, targets: &[Target]) -> bool {
        targets.iter().any(|target| match self {
            Self::Slack(slack_id) => !slack_id.is_empty() && target.slack_user_id == *slack_id,
            Self::Person(identity) => target.approver_id == *identity,
        })
    }

    /// The identity the decision is recorded as.
    fn resolver_id(&self, svc: &AgentService) -> String {
        match self {
            Self::Slack(slack_id) => svc
                .identity_store
                .read()
                .clone()
                .and_then(|store| store.get_by_linked_id("slack", slack_id).ok().flatten())
                .map(|identity| identity.id.to_string())
                .unwrap_or_else(|| slack_id.to_string()),
            Self::Person(identity) => identity.to_string(),
        }
    }

    /// How the resumed run names who decided.
    fn display(&self, svc: &AgentService) -> String {
        match self {
            Self::Slack(slack_id) => format!("<@{slack_id}>"),
            Self::Person(identity) => {
                crate::desk_surface::person_name(svc.identity_store.read().as_ref(), identity)
                    .unwrap_or_else(|| "The person you work for".to_string())
            }
        }
    }
}

/// What a decision came to.
#[derive(Debug)]
pub(crate) enum Decided {
    /// This decision resolved the request; the run resumes.
    Resolved(PendingApproval),
    /// Another decision, or expiry, got there first.
    AlreadyResolved(PendingApproval),
}

/// Why a decision was not taken.
#[derive(Debug)]
pub(crate) enum DecideError {
    /// No routed request has that id.
    Unknown,
    /// The decider is not one of its approvers.
    NotAnApprover,
    /// That answer isn't one the request offers here, and why.
    NotOffered(&'static str),
    Failed(eyre::Report),
}

/// The default service and the store routed approvals are kept in.
pub(crate) fn kept_in(
    registry: &AgentRegistry,
) -> Result<(Arc<AgentService>, Arc<dyn PendingApprovalStore>), DecideError> {
    let svc = registry.resolve(None).ok_or(DecideError::Unknown)?;
    let store = svc
        .pending_approval_store
        .read()
        .clone()
        .ok_or(DecideError::Unknown)?;
    Ok((svc, store))
}

/// Decide the routed request `request_id` as `decider`, choosing `choice`.
pub(crate) async fn decide(
    registry: &Arc<AgentRegistry>,
    request_id: &str,
    decider: Decider<'_>,
    choice: PermissionChoice,
) -> Result<Decided, DecideError> {
    let (svc, store) = kept_in(registry)?;
    let decided = claim_decision(registry, &svc, &store, request_id, decider, choice)?;
    if let Decided::Resolved(row) = &decided {
        settle(registry, svc, store, vec![(row.clone(), choice)], decider);
    }
    Ok(decided)
}

/// Decide each of `decisions` (a request and the answer chosen for it) as
/// `decider`, each claimed first-wins as [`decide`] does, and resume each
/// run whose requests were resolved once ([`super::resume::launch_resumes`]).
pub(crate) async fn decide_many(
    registry: &Arc<AgentRegistry>,
    decisions: &[(String, PermissionChoice)],
    decider: Decider<'_>,
) -> Result<Vec<Result<Decided, DecideError>>, DecideError> {
    let (svc, store) = kept_in(registry)?;
    let decided: Vec<_> = decisions
        .iter()
        .map(|(request_id, choice)| {
            claim_decision(registry, &svc, &store, request_id, decider, *choice)
        })
        .collect();
    let resolved = decided
        .iter()
        .zip(decisions)
        .filter_map(|(decided, (_, choice))| match decided {
            Ok(Decided::Resolved(row)) => Some((row.clone(), *choice)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !resolved.is_empty() {
        settle(registry, svc, store, resolved, decider);
    }
    Ok(decided)
}

/// Claim `request_id` for `decider`'s `choice`, first-wins across replicas:
/// whether this decision resolved it.
fn claim_decision(
    registry: &Arc<AgentRegistry>,
    svc: &AgentService,
    store: &Arc<dyn PendingApprovalStore>,
    request_id: &str,
    decider: Decider<'_>,
    choice: PermissionChoice,
) -> Result<Decided, DecideError> {
    let (row, targets) = approvable(store.as_ref(), request_id, decider)?;
    // A linked engine's ask: only the answers it offers.
    if row.tool_name == crate::boss_links::asks::TOOL {
        if let Some(why) = crate::boss_links::asks::refuses(&row, choice) {
            return Err(DecideError::NotOffered(why));
        }
    }
    // A grant of a skill's tools: checked before the decision is claimed,
    // made only by the person's decision that wins it.
    let granting = match row.tool_name == super::grant::TOOL {
        true => {
            let Decider::Person(person) = decider else {
                return Err(DecideError::NotOffered("Decide this in Desk."));
            };
            let asker =
                super::resume::resume_service(registry, &row).ok_or(DecideError::Unknown)?;
            super::grant::check(&asker, &row, person, choice)?
        }
        false => None,
    };
    let decided = claimed(svc, store.as_ref(), row, &targets, decider, choice)?;
    if let Decided::Resolved(_) = &decided {
        granting
            .as_ref()
            .map_or(Ok(()), super::grant::Granting::make)?;
    }
    Ok(decided)
}

/// The request `request_id` and its approvers, when `decider` is one.
pub(super) fn approvable(
    store: &dyn PendingApprovalStore,
    request_id: &str,
    decider: Decider<'_>,
) -> Result<(PendingApproval, Vec<Target>), DecideError> {
    let row = store
        .get(request_id)
        .map_err(DecideError::Failed)?
        .ok_or(DecideError::Unknown)?;
    let targets = store.targets(request_id).map_err(DecideError::Failed)?;
    match decider.eligible(&targets) {
        true => Ok((row, targets)),
        false => Err(DecideError::NotAnApprover),
    }
}

/// Claims `row`, asking `targets`, for `decider`'s `choice`, first-wins
/// across replicas: whether this decision resolved it.
pub(super) fn claimed(
    svc: &AgentService,
    store: &dyn PendingApprovalStore,
    row: PendingApproval,
    targets: &[Target],
    decider: Decider<'_>,
    choice: PermissionChoice,
) -> Result<Decided, DecideError> {
    let request_id = row.request_id.clone();
    let won = store
        .claim(&request_id, outcome_of(choice), &decider.resolver_id(svc))
        .map_err(DecideError::Failed)?;
    let row = store.get(&request_id).ok().flatten().unwrap_or(row);
    if !won {
        return Ok(Decided::AlreadyResolved(row));
    }
    super::approvers_changed(targets.iter().map(|t| t.approver_id.as_str()));
    Ok(Decided::Resolved(row))
}

fn outcome_of(choice: PermissionChoice) -> ApprovalOutcome {
    match choice.is_allow() {
        true => ApprovalOutcome::Approved,
        false => ApprovalOutcome::Denied,
    }
}

/// What follows the requests `resolved` (each with the answer that resolved
/// it) by `decider`: a linked engine's ask is answered down its link; the
/// rest have their approvers' Slack cards rewritten, and the runs that
/// asked them resume, once a run, in a task no caller hanging up stops.
pub(super) fn settle(
    registry: &Arc<AgentRegistry>,
    svc: Arc<AgentService>,
    store: Arc<dyn PendingApprovalStore>,
    resolved: Vec<(PendingApproval, PermissionChoice)>,
    decider: Decider<'_>,
) {
    let resolver_id = decider.resolver_id(&svc);
    let (asks, runs): (Vec<_>, Vec<_>) = resolved
        .into_iter()
        .partition(|(row, _)| row.tool_name == crate::boss_links::asks::TOOL);
    let (via, slack) = match decider {
        Decider::Slack(s) => ("slack", Some(s.to_string())),
        Decider::Person(_) => ("desk", None),
    };
    let asks: Vec<_> = asks
        .into_iter()
        .map(|(row, choice)| {
            let went =
                crate::boss_links::asks::decided(&row, choice, &resolver_id, via, slack.as_deref());
            (row, choice, went)
        })
        .collect();
    let registry = Arc::clone(registry);
    let display = decider.display(&svc);
    tokio::spawn(async move {
        for (row, choice, went) in &asks {
            crate::boss_links::asks::rewrite_decided(&svc, &store, row, *choice, *went).await;
        }
        let runs: Vec<_> = runs
            .into_iter()
            .map(|(row, choice)| (row, outcome_of(choice)))
            .collect();
        for (row, outcome) in &runs {
            super::slack::rewrite_all_targets(&svc, &store, row, *outcome, &resolver_id).await;
        }
        super::resume::launch_resumes(&registry, runs, &display).await;
    });
}

#[derive(Debug, Deserialize)]
pub(crate) struct DecisionBody {
    choice: PermissionChoice,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DecisionQuery {
    token: Option<String>,
}

impl DecisionQuery {
    pub(super) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
}

pub(super) fn refused(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// The person a request to decide or read approvals comes from: the
/// signed-in person, or the person a paired device belongs to, not
/// suspended; else the refusal to answer with.
async fn person_of(
    state: &GatewayState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<String, Response> {
    person_on(state, headers, token)
        .await
        .map(|(person, _)| person)
}

/// [`person_of`], and the paired device they ask from, if they do.
pub(super) async fn person_on(
    state: &GatewayState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Option<String>), Response> {
    let caller = resolve_caller_context(state, headers, token).await;
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => {
            return Err(refused(StatusCode::UNAUTHORIZED, "not signed in"))
        }
        Some(AuthFailure::StoreError) => {
            return Err(refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "the hub could not check that token",
            ))
        }
        None => {}
    }
    let Some(person) = caller.identity_id else {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "only a person decides an approval: sign in, or pair this device to yourself",
        ));
    };
    if crate::standing::suspended(state.identity_store.as_ref(), &person).is_some() {
        return Err(refused(StatusCode::FORBIDDEN, "this person is suspended"));
    }
    Ok((person, caller.device_id))
}

/// `POST /api/approvals/{request_id}/decision {choice}`: the signed-in
/// person, or the person a paired device belongs to, decides a routed
/// approval they are an approver of. Answers `{"status": "approved" |
/// "denied" | "already_resolved", "resolved_by"?}`.
pub(crate) async fn decision(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    Query(query): Query<DecisionQuery>,
    Json(body): Json<DecisionBody>,
) -> Response {
    let person = match person_of(&state, &headers, query.token.as_deref()).await {
        Ok(person) => person,
        Err(refusal) => return refusal,
    };
    match decide(
        &state.registry,
        &request_id,
        Decider::Person(&person),
        body.choice,
    )
    .await
    {
        Ok(Decided::Resolved(row)) => Json(json!({ "status": row.status })).into_response(),
        Ok(Decided::AlreadyResolved(row)) => Json(json!({
            "status": "already_resolved",
            "resolved_by": row.resolved_by,
        }))
        .into_response(),
        Err(DecideError::Unknown) => refused(StatusCode::NOT_FOUND, "no such approval request"),
        Err(DecideError::NotAnApprover) => refused(
            StatusCode::FORBIDDEN,
            "you are not an approver of this request",
        ),
        Err(DecideError::NotOffered(why)) => refused(StatusCode::CONFLICT, why),
        Err(DecideError::Failed(e)) => {
            tracing::warn!(error = %e, request = %request_id, "deciding an approval failed");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not record the decision; retry",
            )
        }
    }
}

/// The most requests one `POST /api/approvals/decisions` decides.
const MOST_DECISIONS: usize = 500;

#[derive(Debug, Deserialize)]
pub(crate) struct DecisionsBody {
    decisions: Vec<OneDecision>,
    trust_today: Option<TrustToday>,
}

/// "Don't ask again today": trust the agent of `batch` with its action on
/// its connection until the next midnight in `time_zone` (IANA).
#[derive(Debug, Deserialize)]
struct TrustToday {
    batch: String,
    time_zone: String,
}

#[derive(Debug, Deserialize)]
struct OneDecision {
    request_id: String,
    choice: PermissionChoice,
}

/// How one decision of several came out, as `POST /api/approvals/decisions`
/// answers it.
fn outcome_json(request_id: &str, decided: &Result<Decided, DecideError>) -> serde_json::Value {
    match decided {
        Ok(Decided::Resolved(row)) => json!({ "request_id": request_id, "status": row.status }),
        Ok(Decided::AlreadyResolved(row)) => json!({
            "request_id": request_id,
            "status": "already_resolved",
            "resolved_by": row.resolved_by,
        }),
        Err(DecideError::Unknown) => json!({ "request_id": request_id, "status": "not_found" }),
        Err(DecideError::NotAnApprover) => {
            json!({ "request_id": request_id, "status": "not_an_approver" })
        }
        Err(DecideError::NotOffered(why)) => {
            json!({ "request_id": request_id, "status": "not_offered", "error": why })
        }
        Err(DecideError::Failed(e)) => {
            tracing::warn!(error = %e, request = %request_id, "deciding an approval failed");
            json!({ "request_id": request_id, "status": "failed", "error": "could not record the decision; retry" })
        }
    }
}

/// `POST /api/approvals/decisions {decisions: [{request_id, choice}],
/// trust_today?: {batch, time_zone}}`: the person decides several routed
/// approvals at once, each claimed first-wins, and each run whose requests
/// this resolved resumes once; with `trust_today`, they trust the batch's
/// agent with its action on its connection until their next midnight
/// ([`super::trust`]), refused with nothing decided when it isn't theirs to
/// give. Answers `{"results": [{"request_id", "status": "approved" |
/// "denied" | "already_resolved" | "not_found" | "not_an_approver" |
/// "not_offered" | "failed", "resolved_by"?, "error"?}], "trusted_until"?}`,
/// in the order asked.
pub(crate) async fn decisions(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(query): Query<DecisionQuery>,
    Json(body): Json<DecisionsBody>,
) -> Response {
    let person = match person_of(&state, &headers, query.token.as_deref()).await {
        Ok(person) => person,
        Err(refusal) => return refusal,
    };
    if body.decisions.len() > MOST_DECISIONS {
        return refused(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too many decisions at once; send them in parts",
        );
    }
    let Ok((svc, store)) = kept_in(&state.registry) else {
        return refused(StatusCode::NOT_FOUND, "no approvals are kept on this hub");
    };
    let trust = match body.trust_today.as_ref().map(|t| {
        super::trust::offer(
            &state.registry,
            store.as_ref(),
            &person,
            &t.batch,
            &t.time_zone,
        )
        .map(|offered| (offered, t.batch.as_str()))
    }) {
        None => None,
        Some(Ok(offered)) => Some(offered),
        Some(Err(refusal)) => return trust_refused(refusal),
    };
    let asked: Vec<(String, PermissionChoice)> = body
        .decisions
        .into_iter()
        .map(|d| (d.request_id, d.choice))
        .collect();
    let decided = match decide_many(&state.registry, &asked, Decider::Person(&person)).await {
        Ok(decided) => decided,
        Err(_) => return refused(StatusCode::NOT_FOUND, "no approvals are kept on this hub"),
    };
    let trusted_until = match trust.map(|((trust, zone), given)| {
        super::trust::grant(
            store.as_ref(),
            &svc.telemetry_store,
            &trust,
            zone,
            Utc::now(),
        )
        .map(|until| (trust, given, until))
    }) {
        None => None,
        Some(Ok((trust, given, until))) => {
            let covered: Vec<(String, PermissionChoice)> =
                super::trust::covered(&state.registry, store.as_ref(), &trust, given, Utc::now())
                    .into_iter()
                    .map(|request_id| (request_id, PermissionChoice::AllowOnce))
                    .collect();
            if !covered.is_empty() {
                if let Err(e) =
                    decide_many(&state.registry, &covered, Decider::Person(&person)).await
                {
                    tracing::warn!(error = ?e, "the requests a trust for the day covers weren't allowed: they still wait on the person");
                }
            }
            Some(until)
        }
        Some(Err(e)) => {
            tracing::warn!(error = %e, "keeping a trust for the day failed");
            return refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the decisions were recorded, but not the trust for today; retry it",
            );
        }
    };
    Json(json!({
        "results": asked
            .iter()
            .zip(&decided)
            .map(|((request_id, _), decided)| outcome_json(request_id, decided))
            .collect::<Vec<_>>(),
        "trusted_until": trusted_until,
    }))
    .into_response()
}

/// The answer to a trust for the day that wasn't given, nothing decided.
fn trust_refused(refusal: super::trust::Refused) -> Response {
    use super::trust::Refused;
    match refusal {
        Refused::NotAnApprover => refused(StatusCode::NOT_FOUND, "no such batch"),
        Refused::NotOffered => refused(
            StatusCode::FORBIDDEN,
            "this action can't be trusted for the day: it isn't one that can be undone, or isn't yours alone to allow",
        ),
        Refused::UnknownZone => refused(
            StatusCode::BAD_REQUEST,
            "time_zone isn't a known IANA time zone",
        ),
        Refused::Failed(e) => {
            tracing::warn!(error = %e, "checking a trust for the day failed");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not check the trust for today; retry",
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct BatchQuery {
    since: DateTime<Utc>,
    card: Option<String>,
    token: Option<String>,
}

/// `GET /api/approvals/batches/{batch}?since=&card=`: what the card of
/// `batch` standing since `since`, its message `card` (the one `since` makes
/// when unsaid), lists for the person, one of its requests'
/// approvers (anyone else is answered 404): the agent, the action in words,
/// the connection, where it came from, and each request with its fields,
/// pending or resolved, oldest first.
pub(crate) async fn batch(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(batch): Path<String>,
    Query(query): Query<BatchQuery>,
) -> Response {
    let person = match person_of(&state, &headers, query.token.as_deref()).await {
        Ok(person) => person,
        Err(refusal) => return refusal,
    };
    let Ok((_, store)) = kept_in(&state.registry) else {
        return refused(StatusCode::NOT_FOUND, "no such batch");
    };
    let card = query
        .card
        .unwrap_or_else(|| super::card::message_id(&batch, query.since));
    match store.batch(&batch, &person, query.since, &card) {
        Ok(rows) if rows.is_empty() => refused(StatusCode::NOT_FOUND, "no such batch"),
        Ok(rows) => Json(batch_json(
            &state.registry,
            store.as_ref(),
            &person,
            &batch,
            query.since,
            &rows,
        ))
        .into_response(),
        Err(e) => {
            tracing::warn!(error = %e, %batch, "reading a batch of approvals failed");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read the batch; retry",
            )
        }
    }
}

/// A batch's card as `GET /api/approvals/batches/{batch}` answers it for
/// `person`, from its `rows` (never empty): with whether they may trust it
/// for the day, and until when they do.
fn batch_json(
    registry: &Arc<AgentRegistry>,
    store: &dyn PendingApprovalStore,
    person: &str,
    batch: &str,
    since: DateTime<Utc>,
    rows: &[PendingApproval],
) -> serde_json::Value {
    let trust = super::trust::offered(registry, store, person, rows);
    let trusted_until = trust.as_ref().and_then(|trust| {
        store
            .trusted_until(trust, Utc::now())
            .inspect_err(
                |e| tracing::warn!(error = %e, %batch, "reading a trust for the day failed"),
            )
            .ok()
            .flatten()
    });
    let first = &rows[0];
    let (name, view) = super::card::shown(registry, first);
    let requests: Vec<(ApprovalView, &PendingApproval)> = rows
        .iter()
        .map(|row| (super::card::shown(registry, row).1, row))
        .collect();
    let columns = requests
        .iter()
        .flat_map(|(view, _)| view.fields.iter().map(|f| f.label.clone()))
        .fold(Vec::<String>::new(), |mut columns, label| {
            if !columns.contains(&label) {
                columns.push(label);
            }
            columns
        });
    json!({
        "batch": batch,
        "since": since,
        "agent": { "id": first.agent_id, "name": name },
        "action": view.action,
        "connection": view.connection,
        "undo": view.undo,
        "source": first.source,
        "from": first.source.as_ref().map(|source| source.said()),
        "columns": columns,
        "requests": requests
            .iter()
            .map(|(view, row)| json!({
                "request_id": row.request_id,
                "status": row.status,
                "fields": view.fields,
                "reason": row.reason,
                "created_at": row.created_at,
                "resolved_by": row.resolved_by,
                "resolved_at": row.resolved_at,
            }))
            .collect::<Vec<_>>(),
        "pending": rows.iter().filter(|row| row.is_pending()).count(),
        "grant": (first.tool_name == super::grant::TOOL)
            .then(|| super::resume::resume_service(registry, first))
            .flatten()
            .map(|service| super::grant::offered(&service, person, first)),
        "trustable": trust.is_some(),
        "trusted_until": trusted_until,
        "place": rows.iter().find_map(|row| row.card.as_ref()).map(|card| json!({
            "agent": card.agent,
            "channel": card.channel,
            "place": card.place,
        })),
    })
}

/// `GET /api/approvals/{request_id}`: where one routed request stands, for
/// one of its approvers (anyone else is answered 404): `{"request_id",
/// "status", "resolved_by", "resolved_at", "batch"}`.
pub(crate) async fn request(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    Query(query): Query<DecisionQuery>,
) -> Response {
    let person = match person_of(&state, &headers, query.token.as_deref()).await {
        Ok(person) => person,
        Err(refusal) => return refusal,
    };
    let Ok((_, store)) = kept_in(&state.registry) else {
        return refused(StatusCode::NOT_FOUND, "no such approval request");
    };
    let asks_them = store
        .targets(&request_id)
        .is_ok_and(|targets| Decider::Person(&person).eligible(&targets));
    match store.get(&request_id) {
        Ok(Some(row)) if asks_them => Json(json!({
            "request_id": row.request_id,
            "status": row.status,
            "resolved_by": row.resolved_by,
            "resolved_at": row.resolved_at,
            "batch": row.batch,
        }))
        .into_response(),
        Ok(_) => refused(StatusCode::NOT_FOUND, "no such approval request"),
        Err(e) => {
            tracing::warn!(error = %e, request = %request_id, "reading an approval request failed");
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read the request; retry",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(approver: &str, slack: &str) -> Target {
        Target {
            request_id: "r1".into(),
            approver_id: approver.into(),
            slack_user_id: slack.into(),
            dm_channel: None,
            message_ts: None,
        }
    }

    #[test]
    fn only_an_approver_decides_by_whichever_way_they_answer() {
        let targets = [target("p1", "U1"), target("p2", "")];
        assert!(Decider::Slack("U1").eligible(&targets));
        assert!(!Decider::Slack("U9").eligible(&targets));
        assert!(Decider::Person("p2").eligible(&targets));
        assert!(!Decider::Person("p3").eligible(&targets));
        assert!(
            !Decider::Slack("").eligible(&targets),
            "a Desk approver's empty Slack id is no one's"
        );
    }
}
