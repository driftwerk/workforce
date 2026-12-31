//! `/api/desk/activity`, `/overview`, `/manager` and `/suggestions`: the
//! crew as Floor and the overseer's DM read it, and the person's answers to
//! the overseer's suggestions; `/decisions/{id}/undo`, the person undoing
//! one of its decisions; `/items/{id}/answer`, `/drop` and `/always`, the
//! person settling what the boss asked them (and keeping the answer);
//! `/items/{id}/done`, the person saying they did what only they could;
//! `/handled`, what the boss handled and how; `/dm/{agent}/typing` and
//! `/presence`, the person typing to a boss and whether its DM is on
//! screen. `/preferences`: the person's preferences for their bosses,
//! listed, changed, set aside, resumed and forgotten. `/unread` and
//! `/reads`: what is unread on this
//! Desk, and how far the person has read each place.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;

use crate::api::{Authorize, Signed};
use crate::crew::{
    By, Card, Crew, Filter, GroupBoss, ItemRefused, Kind, ManagerView, NeedsAct, RoundupNow,
    SuggestionState, UndoRefused, REWORDED,
};
use crate::preference::{plain_when, PrefScope, PrefState, Preference};
use crate::preference_store::PrefChange;
use crate::questions::Given;
use crate::reads::{AllScope, Read, ReadPut};
use crate::rooms::YOU;
use crate::service::{Desk, DeskError};

struct CrewApi {
    desk: Desk,
    auth: Arc<dyn Authorize>,
    crew: Arc<dyn Crew>,
}

type S = State<Arc<CrewApi>>;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn failed(e: eyre::Report) -> Response {
    tracing::error!(error = %e, "desk crew request failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Desk could not read the crew",
    )
}

/// Who a request is from, when it may read the crew.
async fn guard(
    s: &CrewApi,
    h: &HeaderMap,
    token: Option<&str>,
) -> Result<Option<String>, Response> {
    s.auth
        .authorize(h, token)
        .await
        .map_err(|status| error(status, "not allowed"))
}

/// What a card that isn't there, or isn't the caller's, is said to be.
const GONE: &str = "That isn’t open any more.";
/// Said to whoever accepts a card that warns of a charge and isn't the
/// hub's holder, or whose app doesn't say that it is them.
const ONLY_THEIR_YES: &str = "Only the person whose Desk this is can agree to a charge, so nothing was started. If that is you, start it yourself in Desk, or update Desk and answer this again.";
/// Said to the person on a device that isn't their Desk.
const FROM_YOUR_DESK: &str = "Accept this from Desk on your computer.";
const NO_DECISION: &str = "That decision isn’t there.";

/// The card `id` names, as `card` reads it, when the caller may settle it:
/// an administrator any, a person only their own. To anyone else it isn't
/// there, as `gone` says.
async fn own(
    s: &CrewApi,
    h: &HeaderMap,
    token: Option<&str>,
    (id, card): (&str, fn(uuid::Uuid) -> Card),
    gone: &str,
) -> Result<uuid::Uuid, Response> {
    let signed = s
        .auth
        .authorize_own(h, token)
        .await
        .map_err(|status| error(status, "not allowed"))?;
    let missing = || error(StatusCode::NOT_FOUND, gone);
    let id = id.parse::<uuid::Uuid>().map_err(|_| missing())?;
    match signed {
        Signed::Admin => Ok(id),
        Signed::Person(person) | Signed::Phone { person, .. }
            if s.crew.is_theirs(card(id), &person).await =>
        {
            Ok(id)
        }
        Signed::Person(_) | Signed::Phone { .. } => Err(missing()),
    }
}

#[derive(Deserialize)]
struct ActivityQuery {
    token: Option<String>,
    limit: Option<i64>,
    before: Option<String>,
    #[serde(default)]
    filter: Filter,
}

async fn activity(State(s): S, h: HeaderMap, Query(q): Query<ActivityQuery>) -> Response {
    let person = match guard(&s, &h, q.token.as_deref()).await {
        Ok(person) => person,
        Err(r) => return r,
    };
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let before = q.before.as_deref().filter(|b| !b.trim().is_empty());
    let page = match q.filter {
        Filter::NeedsYou => {
            s.desk
                .needs_you(&*s.crew, person.as_deref(), before, limit)
                .await
        }
        filter => s.desk.activity(filter, before, limit).await,
    };
    match page {
        Ok(page) => Json(page).into_response(),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

async fn overview(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let person = match guard(&s, &h, q.token.as_deref()).await {
        Ok(person) => person,
        Err(r) => return r,
    };
    match s.desk.overview(&*s.crew, person.as_deref()).await {
        Ok(o) => Json(o).into_response(),
        Err(e) => failed(e),
    }
}

async fn manager(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let o = s.crew.overseer();
    let today = s.crew.midnight();
    // Today's counts: a boss whose log can't be read shows none.
    let handled = async |boss: &str| match s.desk.store().decisions_handled(boss, today).await {
        Ok(h) => Some(h),
        Err(e) => {
            tracing::info!(error = %format!("{e:#}"), "a boss's handled counts couldn't be read");
            None
        }
    };
    let mut bosses = Vec::new();
    for b in s.desk.bosses() {
        let Some(group) = b.scope.group().map(str::to_string) else {
            continue;
        };
        bosses.push(GroupBoss {
            handled: handled(&b.agent).await,
            group,
            agent_id: b.agent,
            name: b.name,
            level: b.level,
        });
    }
    let main = match &o {
        Some(o) => handled(&o.id).await,
        None => None,
    };
    Json(ManagerView {
        agent_id: o.as_ref().map(|o| o.id.clone()),
        level: o.map(|o| o.level),
        bosses,
        sealed: s.desk.sealed(),
        handled: main,
    })
    .into_response()
}

async fn suggestions(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.desk.store().suggestions(200).await {
        Ok(list) => Json(json!({ "suggestions": list })).into_response(),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Accept,
    Dismiss,
}

async fn answer(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((id, what)): Path<(String, Answer)>,
) -> Response {
    // The person's own Desk is no administrator: it is let in only to accept
    // a card that warns of a charge ([`crate::crew::paired_desk_accepts`]).
    let theirs = match what {
        Answer::Accept => crate::api::yes_from(&*s.auth, &h).await,
        Answer::Dismiss => Err(StatusCode::FORBIDDEN),
    };
    let not_let_in = guard(&s, &h, q.token.as_deref()).await.err();
    let turned_away = not_let_in.as_ref().map(|r| r.status());
    if let (Err(status), Some(refused)) = (theirs, turned_away) {
        if status == StatusCode::SERVICE_UNAVAILABLE {
            return error(status, crate::api::CANT_TELL);
        }
        // Another device of theirs is told where they answer it.
        let accepts = matches!(what, Answer::Accept);
        if accepts && s.auth.authorize_holder(&h, None).await.is_ok() {
            return error(status, FROM_YOUR_DESK);
        }
        return error(refused, "not allowed");
    }
    let mut suggestion = match s.desk.store().suggestion(&id).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            return error(
                StatusCode::NOT_FOUND,
                "That suggestion isn’t there any more.",
            )
        }
        Err(e) => return failed(e),
    };
    // The yes to what may be charged is the holder's alone. Refused as a
    // conflict: who asks is signed in, and is told what to do instead.
    match matches!(what, Answer::Accept) && crate::crew::may_charge(&suggestion) {
        true => match theirs {
            Ok(_) => {}
            Err(StatusCode::SERVICE_UNAVAILABLE) => {
                return error(StatusCode::SERVICE_UNAVAILABLE, crate::api::CANT_TELL)
            }
            Err(_) => return error(StatusCode::CONFLICT, ONLY_THEIR_YES),
        },
        // Let in as an administrator, or as the holder for this card.
        false => {
            let may = theirs.is_ok() && crate::crew::paired_desk_accepts(&suggestion);
            if let Some(r) = not_let_in.filter(|_| !may) {
                return r;
            }
        }
    }
    // An overseer's own limits are the holder's to change, as plans and
    // breakers are: nobody else's accept (or dismiss) of that card counts.
    if crate::crew::holder_only(&suggestion) {
        if let Err(status) = s.auth.authorize_holder(&h, q.token.as_deref()).await {
            return error(status, "not allowed");
        }
    }
    match suggestion.state {
        SuggestionState::Open => {}
        SuggestionState::Done => {
            return error(StatusCode::CONFLICT, "That suggestion was already done.")
        }
        SuggestionState::Dismissed => {
            return error(StatusCode::CONFLICT, "That suggestion was dismissed.")
        }
    }
    match what {
        Answer::Accept => {
            if let Err(problem) = s.crew.accept(&suggestion).await {
                return error(StatusCode::BAD_REQUEST, problem);
            }
            suggestion.state = SuggestionState::Done;
        }
        Answer::Dismiss => {
            suggestion.state = SuggestionState::Dismissed;
            let about = suggestion
                .subject
                .as_ref()
                .map_or("a suggestion".to_string(), |p| {
                    format!("the suggestion about {}", p.name)
                });
            let mut by = By::you();
            by.suggestion_id = Some(suggestion.id.clone());
            s.desk.note(by.event(
                Kind::Dismissed,
                suggestion.subject.clone(),
                format!("dismissed {about}"),
            ));
        }
    }
    if let Err(e) = s.desk.store().put_suggestion(&suggestion).await {
        return failed(e);
    }
    s.crew.answered(&suggestion).await;
    Json(suggestion).into_response()
}

/// Undoes one of the boss's decisions, as the person.
async fn undo(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    let id = match own(
        &s,
        &h,
        q.token.as_deref(),
        (&id, Card::Decision),
        NO_DECISION,
    )
    .await
    {
        Ok(id) => id,
        Err(r) => return r,
    };
    match s.crew.undo_decision(id).await {
        Ok(done) => Json(json!({ "done": done })).into_response(),
        Err(UndoRefused::NotFound) => error(StatusCode::NOT_FOUND, NO_DECISION),
        Err(UndoRefused::Already) => {
            error(StatusCode::CONFLICT, "That decision was already undone.")
        }
        Err(UndoRefused::Cant(why)) => error(StatusCode::BAD_REQUEST, why),
    }
}

#[derive(Deserialize)]
struct ItemAnswer {
    #[serde(default)]
    answer: String,
    /// A form's answers, by each question's key, in place of `answer`.
    #[serde(default)]
    questions: Vec<Given>,
    /// "Always": the answer is kept as a preference for the kind of case
    /// the item settles, at once.
    #[serde(default)]
    always: bool,
}

/// The person's answers to the form item `id` asks, as its boss reads them
/// ([`crate::questions::answered`]).
async fn form_answer(s: &CrewApi, id: uuid::Uuid, given: &[Given]) -> Result<String, Response> {
    let item = s
        .desk
        .store()
        .open_item(id)
        .await
        .map_err(failed)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, GONE))?;
    crate::questions::answered(&item.layout.questions, given)
        .map_err(|why| error(StatusCode::BAD_REQUEST, why))
}

fn item_result(r: Result<String, ItemRefused>) -> Response {
    match r {
        Ok(done) => Json(json!({ "done": done })).into_response(),
        Err(ItemRefused::NotFound) => error(StatusCode::NOT_FOUND, GONE),
        Err(ItemRefused::Closed) => error(StatusCode::CONFLICT, "That was already settled."),
        Err(ItemRefused::Reworded) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": REWORDED, "code": "item_reworded" })),
        )
            .into_response(),
        Err(ItemRefused::Cant(why)) => error(StatusCode::BAD_REQUEST, why),
    }
}

/// The person answers one of the boss's open items from its buttons: it is
/// closed in this request, with no model involved.
async fn item_answer(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
    Json(body): Json<ItemAnswer>,
) -> Response {
    let id = match own(&s, &h, q.token.as_deref(), (&id, Card::Item), GONE).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let answer = match body.questions.is_empty() {
        true => body.answer.trim().to_string(),
        false => match form_answer(&s, id, &body.questions).await {
            Ok(answer) => answer,
            Err(r) => return r,
        },
    };
    if answer.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Say your answer.");
    }
    let done = match s.crew.answer_item(id, &answer).await {
        Ok(done) => done,
        Err(e) => return item_result(Err(e)),
    };
    if !body.always {
        return Json(json!({ "done": done })).into_response();
    }
    // Answered either way: what keeping it said, or why it couldn't.
    match s.crew.always_item(id, Some(answer.as_str())).await {
        Ok(kept) => Json(json!({ "done": done, "kept": kept })).into_response(),
        Err(e) => Json(json!({ "done": done, "notKept": refused_why(&e) })).into_response(),
    }
}

/// What a refusal says to the person.
fn refused_why(e: &ItemRefused) -> String {
    match e {
        ItemRefused::NotFound => GONE.into(),
        ItemRefused::Closed => "That was already settled.".into(),
        ItemRefused::Reworded => REWORDED.into(),
        ItemRefused::Cant(why) => why.clone(),
    }
}

/// The person drops one of the boss's open items unanswered.
async fn item_drop(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    let id = match own(&s, &h, q.token.as_deref(), (&id, Card::Item), GONE).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    item_result(s.crew.drop_item(id).await)
}

/// The person did what only they could (a "for you" line's Done).
async fn item_done(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    let id = match own(&s, &h, q.token.as_deref(), (&id, Card::Item), GONE).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    item_result(s.crew.done_item(id).await)
}

/// The person's Needs you list: what waits on them, blocking work first.
async fn needs_you(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.crew.needs_listed().await {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(why) => error(StatusCode::SERVICE_UNAVAILABLE, why),
    }
}

#[derive(Deserialize, Default)]
struct NeedsBody {
    #[serde(default)]
    answer: Option<String>,
    /// A form's answers, by each question's key, in place of `answer`.
    #[serde(default)]
    questions: Vec<Given>,
    #[serde(default)]
    until: Option<String>,
    /// The item's revision as the person read it.
    #[serde(default)]
    revision: Option<String>,
}

/// What `act`, with `body`, asks of an item; why not, in words.
fn needs_act_of(act: &str, body: NeedsBody) -> Result<NeedsAct, &'static str> {
    match act {
        "answer" => body
            .answer
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .map(NeedsAct::Answer)
            .ok_or("Say your answer."),
        "snooze" => body
            .until
            .as_deref()
            .and_then(|u| crate::needs_you::Snooze::parse(u).ok())
            .map(NeedsAct::Snooze)
            .ok_or("Say until when: hour, tomorrow or week."),
        "wake" => Ok(NeedsAct::Wake),
        "dismiss" => Ok(NeedsAct::Dismiss),
        "delegate" => Ok(NeedsAct::Delegate),
        "done" => Ok(NeedsAct::Done),
        "undo" => Ok(NeedsAct::Undo),
        _ => Err("Say answer, snooze, wake, dismiss, delegate, done or undo."),
    }
}

/// The person answers, snoozes, dismisses, delegates, does or takes back
/// an item of their Needs you list: the item as it is now.
async fn needs_you_act(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((id, act)): Path<(String, String)>,
    body: Option<Json<NeedsBody>>,
) -> Response {
    let id = match own(&s, &h, q.token.as_deref(), (&id, Card::Item), GONE).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let mut body = body.map(|Json(b)| b).unwrap_or_default();
    let seen = body.revision.take();
    if act == "answer" && !body.questions.is_empty() {
        match form_answer(&s, id, &body.questions).await {
            Ok(answer) => body.answer = Some(answer),
            Err(r) => return r,
        }
    }
    let act = match needs_act_of(&act, body) {
        Ok(act) => act,
        Err(why) => return error(StatusCode::BAD_REQUEST, why),
    };
    if let Some(phone) = s.auth.phone() {
        if let Err(refused) = s.crew.phone_may_act(phone, id, &act).await {
            return refused.into_response();
        }
    }
    match s.crew.needs_act(id, act, seen.as_deref()).await {
        Ok(item) => Json(json!({ "item": item })).into_response(),
        Err(e) => item_result(Err(e)),
    }
}

/// Where the person's Needs you list looks, every source.
async fn needs_sources(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.crew.needs_sources().await {
        Ok(sources) => Json(json!({ "sources": sources })).into_response(),
        Err(why) => error(StatusCode::SERVICE_UNAVAILABLE, why),
    }
}

/// The person changes where their Needs you list looks for one source:
/// the source as it is now.
async fn needs_source_set(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(from): Path<String>,
    body: Result<Json<crate::needs_you::SourceChange>, JsonRejection>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let Ok(from) = crate::needs_you::NeedsFrom::parse(&from) else {
        return error(StatusCode::NOT_FOUND, "There is no such source.");
    };
    let change = match body {
        Ok(Json(change)) => change,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "Say what changes: enabled, loudness, accounts, people, dms, mentions, channels or boards.",
            )
        }
    };
    match s.crew.needs_source_set(from, change).await {
        Ok(source) => Json(json!({ "source": source })).into_response(),
        Err(e) => item_result(Err(e)),
    }
}

/// The person is typing in `agent`'s DM: Desk sends it every few seconds
/// while the composer has keystrokes, and what the agent posts on its own
/// (a boss's updates, what monitors saw) waits for a pause.
async fn dm_typing(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(agent): Path<String>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.crew.dm_typing(&agent) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => error(
            StatusCode::NOT_FOUND,
            "There is no agent by that name here.",
        ),
    }
}

/// The boss `agent`'s updates as its card shows them: when its next
/// roundup comes (null: none comes).
async fn updates_of(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(agent): Path<String>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.crew.next_roundup(&agent) {
        Some(next) => Json(serde_json::json!({ "nextRoundup": next })).into_response(),
        None => error(StatusCode::NOT_FOUND, "There is no boss by that name here."),
    }
}

/// "Roundup now": the boss `agent` sends its roundup, or tells the person
/// in its DM that nothing is new since the last.
async fn roundup_now(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(agent): Path<String>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.crew.roundup_now(&agent).await {
        Some(RoundupNow::Asked | RoundupNow::Nothing(_)) => StatusCode::NO_CONTENT.into_response(),
        Some(RoundupNow::Unasked(why)) => error(StatusCode::SERVICE_UNAVAILABLE, why),
        None => error(StatusCode::NOT_FOUND, "There is no boss by that name here."),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PresenceBody {
    attending: bool,
    #[serde(default)]
    dm_on_screen: Option<String>,
}

/// Whether Desk's window is attended and which boss's DM is on screen:
/// sent on focus and view changes, and each minute.
async fn presence(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(b): Json<PresenceBody>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let dm = b
        .dm_on_screen
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    s.desk.attended(b.attending);
    s.crew.presence(b.attending, dm);
    StatusCode::NO_CONTENT.into_response()
}

/// A preference as Desk's boss settings show it.
fn preference_json(p: &Preference) -> serde_json::Value {
    json!({
        "id": p.id,
        "bossScope": p.boss_scope,
        "whenText": p.when_text,
        "thenText": p.then_text,
        "scope": p.scope.text(),
        "source": p.source.as_str(),
        "fromItem": p.from_item,
        "createdAt": p.created_at,
        "changedAt": p.changed_at,
        "appliedCount": p.applied_count,
        "lastAppliedAt": p.last_applied_at,
        "overruledCount": p.overruled_count,
        "state": p.state.as_str(),
        "directive": p.directive,
        "directiveAnswer": p.directive_answer,
    })
}

// ── Act fully's directives ──────────────────────────────────────────────

/// The boss scope a request names (`main` when none), if it is a boss
/// scope here: the main boss, or a group.
fn directive_scope(s: &CrewApi, boss: Option<&str>) -> Option<String> {
    let b = boss
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or(crate::preference::MAIN);
    (b == crate::preference::MAIN || s.desk.is_group(b)).then(|| b.to_string())
}

const NO_GROUP: &str = "That group isn’t there any more.";

async fn directive_view(s: &CrewApi, scope: &str) -> Response {
    match s.desk.store().directive_view(YOU, scope).await {
        Ok((v, _)) => Json(v).into_response(),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct DirectivesQuery {
    token: Option<String>,
    boss: Option<String>,
}

/// How a boss's directives stand: each question with its answer (or the
/// main boss's, for a group's), the person's own, and the asking.
async fn directives(State(s): S, h: HeaderMap, Query(q): Query<DirectivesQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match directive_scope(&s, q.boss.as_deref()) {
        Some(scope) => directive_view(&s, &scope).await,
        None => error(StatusCode::NOT_FOUND, NO_GROUP),
    }
}

#[derive(Deserialize)]
struct DirectiveAnswerBody {
    boss: Option<String>,
    key: String,
    /// An answer's key or label; none clears it.
    #[serde(default)]
    answer: Option<String>,
}

/// The person answers one directive (or clears their answer): the
/// directives as they now stand.
async fn directive_answer(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(b): Json<DirectiveAnswerBody>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let Some(scope) = directive_scope(&s, b.boss.as_deref()) else {
        return error(StatusCode::NOT_FOUND, NO_GROUP);
    };
    match s
        .desk
        .store()
        .directive_answer(YOU, &scope, &b.key, b.answer.as_deref())
        .await
    {
        Ok(Ok(kept)) => {
            // Their directives are their standing orders.
            s.desk.picture_note(crate::picture::Note::new(
                crate::picture::What::Order,
                match kept {
                    Some(p) => format!("directive: when {}, {}", p.when_text, p.then_text),
                    None => format!("cleared their answer to the directive {}", b.key),
                },
            ));
            directive_view(&s, &scope).await
        }
        Ok(Err(why)) => error(StatusCode::BAD_REQUEST, why),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct DirectiveOwnBody {
    boss: Option<String>,
    text: String,
}

/// The person adds a directive in their own words.
async fn directive_own(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(b): Json<DirectiveOwnBody>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let Some(scope) = directive_scope(&s, b.boss.as_deref()) else {
        return error(StatusCode::NOT_FOUND, NO_GROUP);
    };
    match s.desk.store().directive_own(YOU, &scope, &b.text).await {
        Ok(Ok(p)) => {
            // The person's own words carry nothing in.
            if let Err(e) = s.desk.store().put_written_outside(p.id, None).await {
                tracing::warn!(id = %p.id, error = %e, "the person's directive wasn't kept as theirs");
            }
            s.desk.picture_note(crate::picture::Note::new(
                crate::picture::What::Order,
                format!("directive: {}", p.then_text),
            ));
            directive_view(&s, &scope).await
        }
        Ok(Err(why)) => error(StatusCode::BAD_REQUEST, why),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct DirectiveAskingBody {
    boss: Option<String>,
    #[serde(default)]
    skipped: Option<bool>,
    #[serde(default)]
    stop: Option<bool>,
}

/// "Skip for now" and "Stop asking", or undone.
async fn directive_asking(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(b): Json<DirectiveAskingBody>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let Some(scope) = directive_scope(&s, b.boss.as_deref()) else {
        return error(StatusCode::NOT_FOUND, NO_GROUP);
    };
    match s
        .desk
        .store()
        .directive_asking_change(YOU, &scope, b.skipped, b.stop)
        .await
    {
        Ok(()) => directive_view(&s, &scope).await,
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct PrefsQuery {
    token: Option<String>,
    /// Retired ones too.
    #[serde(default)]
    all: bool,
}

/// The person's preferences for every boss, active and set aside (and,
/// with `all`, forgotten): by boss scope, oldest first.
async fn preferences(State(s): S, h: HeaderMap, Query(q): Query<PrefsQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    match s.desk.store().preferences_all(YOU).await {
        Ok(prefs) => Json(
            prefs
                .iter()
                .filter(|p| q.all || p.state != PrefState::Retired)
                .map(preference_json)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => failed(e),
    }
}

const NO_PREFERENCE: &str = "That preference isn’t there any more.";

/// The person's preference `id`, not forgotten.
async fn kept_preference(s: &CrewApi, id: &str) -> Result<Preference, Response> {
    let Ok(id) = id.parse::<uuid::Uuid>() else {
        return Err(error(StatusCode::NOT_FOUND, NO_PREFERENCE));
    };
    match s.desk.store().preference(id).await {
        Ok(Some(p)) if p.owner == YOU && p.state != PrefState::Retired => Ok(p),
        Ok(_) => Err(error(StatusCode::NOT_FOUND, NO_PREFERENCE)),
        Err(e) => Err(failed(e)),
    }
}

/// [`preference_result`] for a change the person made: in the bosses'
/// picture as their standing order, as it changes.
fn preference_changed(s: &CrewApi, verb: &str, r: eyre::Result<Option<Preference>>) -> Response {
    if let Ok(Some(p)) = &r {
        s.desk.picture_note(crate::picture::Note::new(
            crate::picture::What::Order,
            format!(
                "{verb} the preference: when {}, {}",
                p.when_text, p.then_text
            ),
        ));
    }
    preference_result(r)
}

fn preference_result(r: eyre::Result<Option<Preference>>) -> Response {
    match r {
        Ok(Some(p)) => Json(preference_json(&p)).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, NO_PREFERENCE),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrefNew {
    when_text: String,
    then_text: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    from_item: Option<String>,
    #[serde(default)]
    boss_scope: Option<String>,
}

/// The person keeps a preference themselves, or from one of the boss's
/// asks (`fromItem`): the same case and scope gives way to it.
async fn preference_new(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<PrefNew>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let from_item = match body
        .from_item
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        Some(f) => match f.parse::<uuid::Uuid>() {
            Ok(id) => Some(id),
            Err(_) => return error(StatusCode::NOT_FOUND, "That isn’t open any more."),
        },
        None => None,
    };
    match s
        .crew
        .keep_preference(
            &body.when_text,
            &body.then_text,
            body.scope.as_deref().unwrap_or(""),
            from_item,
            body.boss_scope.as_deref(),
        )
        .await
    {
        Ok(p) => (StatusCode::CREATED, Json(preference_json(&p))).into_response(),
        Err(e) => item_result(Err(e)),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrefPatch {
    when_text: Option<String>,
    then_text: Option<String>,
    scope: Option<String>,
}

/// The person rewords preference `id`, or changes what it covers.
async fn preference_patch(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
    Json(body): Json<PrefPatch>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let p = match kept_preference(&s, &id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if p.directive.is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "That one is a directive: change it under Directives.",
        );
    }
    let words = |t: Option<String>| t.map(|t| t.trim().to_string());
    let (when, then) = (words(body.when_text), words(body.then_text));
    if when.as_deref() == Some("") || then.as_deref() == Some("") {
        return error(StatusCode::BAD_REQUEST, "Say the case and what to do then.");
    }
    // A blank scope is no change, as a blank field is anywhere here.
    let scope = match body.scope.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => match PrefScope::parse(text) {
            Ok(scope) => Some(scope),
            Err(why) => return error(StatusCode::BAD_REQUEST, why),
        },
    };
    let change = PrefChange {
        when_text: when.map(|w| plain_when(&w)),
        then_text: then.map(|t| t.trim_end_matches('.').to_string()),
        scope,
    };
    if change.when_text.is_none() && change.then_text.is_none() && change.scope.is_none() {
        return error(StatusCode::BAD_REQUEST, "Say what changes.");
    }
    let reworded = change.when_text.is_some() || change.then_text.is_some();
    let r = s.desk.store().preference_change(p.id, &change).await;
    // The person reworded it as they read it: their words, unless a boss's
    // turn that had read outside content wrote it, which stays said.
    if reworded && matches!(r, Ok(Some(_))) {
        if let Err(e) = s.desk.store().put_written_outside(p.id, None).await {
            tracing::warn!(id = %p.id, error = %e, "the person's reworded preference wasn't kept as theirs");
        }
    }
    preference_changed(&s, "Changed", r)
}

/// The person sets preference `id` aside, resumes it, or forgets it.
async fn preference_state(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((id, to)): Path<(String, String)>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let state = match to.as_str() {
        "pause" => PrefState::Paused,
        "resume" => PrefState::Active,
        "retire" => PrefState::Retired,
        _ => return error(StatusCode::NOT_FOUND, "pause, resume or retire"),
    };
    let p = match kept_preference(&s, &id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let verb = match state {
        PrefState::Paused => "Paused",
        PrefState::Active => "Resumed",
        _ => "Forgot",
    };
    preference_changed(
        &s,
        verb,
        s.desk.store().preference_set_state(p.id, state).await,
    )
}

#[derive(Deserialize, Default)]
struct Always {
    #[serde(default)]
    then: Option<String>,
}

/// "Always": the person's answer to one of the boss's asks becomes one of
/// their preferences, for the case the ask said it settles.
async fn item_always(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
    body: Option<Json<Always>>,
) -> Response {
    let id = match own(&s, &h, q.token.as_deref(), (&id, Card::Item), GONE).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let then = body
        .then
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    item_result(s.crew.always_item(id, then).await)
}

#[derive(Deserialize)]
struct HandledQuery {
    token: Option<String>,
    agent: Option<String>,
    since: Option<String>,
}

/// How much the boss handled itself, by preference, escalated, or the
/// person got to first: since a time (the start of today by default), in
/// all and per day. For the catch-up's "handled 23 of 25 myself" and the
/// Floor.
async fn handled(State(s): S, h: HeaderMap, Query(q): Query<HandledQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    let since = match q.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => match t.parse::<DateTime<Utc>>() {
            Ok(t) => Some(t),
            Err(_) => return error(StatusCode::BAD_REQUEST, "since is an RFC 3339 time."),
        },
        None => None,
    };
    let agent = q.agent.as_deref().map(str::trim).filter(|a| !a.is_empty());
    match s.crew.handled(agent, since).await {
        Some(v) => Json(v).into_response(),
        None => error(StatusCode::NOT_FOUND, "There is no boss by that name here."),
    }
}

#[derive(Deserialize)]
struct Puts {
    puts: Vec<ReadPut>,
}

#[derive(Deserialize)]
struct All {
    scope: AllScope,
}

fn reads(result: Result<Vec<Read>, DeskError>) -> Response {
    match result {
        Ok(reads) => Json(json!({ "reads": reads })).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn unread(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    s.desk.unread(&*s.crew, YOU).await.map(Json).into_response()
}

async fn read_points(State(s): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    reads(s.desk.reads(YOU).await)
}

async fn put_reads(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Puts>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    reads(s.desk.put_reads(YOU, &body.puts).await)
}

async fn all_read(
    State(s): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<All>,
) -> Response {
    if let Err(r) = guard(&s, &h, q.token.as_deref()).await {
        return r;
    }
    reads(s.desk.mark_all(&*s.crew, YOU, body.scope).await)
}

pub(crate) fn crew_router(desk: Desk, auth: Arc<dyn Authorize>, crew: Arc<dyn Crew>) -> Router {
    Router::new()
        .route("/api/desk/activity", get(activity))
        .route("/api/desk/overview", get(overview))
        .route("/api/desk/manager", get(manager))
        .route("/api/desk/suggestions", get(suggestions))
        .route("/api/desk/suggestions/{id}/{answer}", post(answer))
        .route("/api/desk/decisions/{id}/undo", post(undo))
        .route("/api/desk/items/{id}/answer", post(item_answer))
        .route("/api/desk/items/{id}/drop", post(item_drop))
        .route("/api/desk/items/{id}/done", post(item_done))
        .route("/api/desk/items/{id}/always", post(item_always))
        .route("/api/desk/needs-you", get(needs_you))
        .route("/api/desk/needs-you/{id}/{act}", post(needs_you_act))
        .route("/api/desk/needs-you/sources", get(needs_sources))
        .route("/api/desk/needs-you/sources/{from}", put(needs_source_set))
        .route("/api/desk/handled", get(handled))
        .route("/api/desk/dm/{agent}/typing", post(dm_typing))
        .route("/api/desk/updates/{agent}", get(updates_of))
        .route("/api/desk/updates/{agent}/roundup", post(roundup_now))
        .route("/api/desk/presence", post(presence))
        .route(
            "/api/desk/preferences",
            get(preferences).post(preference_new),
        )
        .route("/api/desk/preferences/{id}", patch(preference_patch))
        .route("/api/desk/preferences/{id}/{to}", post(preference_state))
        .route("/api/desk/directives", get(directives))
        .route("/api/desk/directives/answer", post(directive_answer))
        .route("/api/desk/directives/own", post(directive_own))
        .route("/api/desk/directives/asking", post(directive_asking))
        .route("/api/desk/unread", get(unread))
        .route("/api/desk/reads", get(read_points).put(put_reads))
        .route("/api/desk/reads/all", post(all_read))
        .with_state(Arc::new(CrewApi { desk, auth, crew }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use parking_lot::Mutex;
    use serde_json::Value;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::crew::{CrewAgent, Event, Overseer, Party, Suggestion};
    use crate::store::{build_pool, DeskStore};
    use crate::testing::Bearer;

    /// Oversees as Desk, at `suggest`; accepting remembers what it did.
    #[derive(Default)]
    struct Hub(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Crew for Hub {
        fn overseer(&self) -> Option<Overseer> {
            Some(Overseer {
                id: "desk".into(),
                name: "Desk".into(),
                level: "suggest".into(),
                quiet_minutes: 30,
            })
        }
        fn agents(&self) -> Vec<CrewAgent> {
            vec![CrewAgent {
                id: "scout".into(),
                name: "Scout".into(),
                live: None,
            }]
        }
        fn midnight(&self) -> DateTime<Utc> {
            Utc::now() - chrono::Duration::hours(1)
        }
        async fn accept(&self, s: &Suggestion) -> Result<(), String> {
            if s.text == "impossible" {
                return Err("That session isn’t running any more.".into());
            }
            self.0.lock().push(s.id.clone());
            Ok(())
        }
        async fn undo_decision(&self, id: uuid::Uuid) -> Result<String, UndoRefused> {
            match id.as_u128() {
                1 => Ok("let acme-web go".into()),
                2 => Err(UndoRefused::Already),
                3 => Err(UndoRefused::Cant("What ran is fixed forward.".into())),
                _ => Err(UndoRefused::NotFound),
            }
        }
        async fn always_item(
            &self,
            id: uuid::Uuid,
            then: Option<&str>,
        ) -> Result<String, ItemRefused> {
            match id.as_u128() {
                1 => Ok(format!("From now on: {}", then.unwrap_or("your answer"))),
                _ => Err(ItemRefused::NotFound),
            }
        }
        async fn handled(
            &self,
            agent: Option<&str>,
            since: Option<DateTime<Utc>>,
        ) -> Option<Value> {
            (agent.is_none_or(|a| a == "desk"))
                .then(|| json!({ "needs": 25, "yourself": 23, "since": since }))
        }
        async fn is_theirs(&self, card: Card, person: &str) -> bool {
            matches!(card, Card::Item(id) | Card::Decision(id) if id.as_u128() == 1)
                && person == "alice"
        }
        async fn answer_item(&self, id: uuid::Uuid, answer: &str) -> Result<String, ItemRefused> {
            match id.as_u128() {
                1 | 5 => Ok(format!("Sent: {answer}")),
                2 => Err(ItemRefused::Closed),
                3 => Err(ItemRefused::Cant("acme-web went ahead without you.".into())),
                _ => Err(ItemRefused::NotFound),
            }
        }
        async fn drop_item(&self, id: uuid::Uuid) -> Result<String, ItemRefused> {
            match id.as_u128() {
                1 => Ok("Dropped.".into()),
                _ => Err(ItemRefused::NotFound),
            }
        }
        async fn done_item(&self, id: uuid::Uuid) -> Result<String, ItemRefused> {
            match id.as_u128() {
                1 => Ok("Done.".into()),
                2 => Err(ItemRefused::Closed),
                _ => Err(ItemRefused::NotFound),
            }
        }
        async fn needs_listed(&self) -> Result<Vec<crate::needs_you::NeedsItem>, String> {
            Ok(vec![needs_item(1)])
        }
        async fn needs_act(
            &self,
            id: uuid::Uuid,
            act: NeedsAct,
            seen: Option<&str>,
        ) -> Result<crate::needs_you::NeedsItem, ItemRefused> {
            self.0.lock().push(format!("{act:?}"));
            if seen.is_some_and(|seen| seen != needs_item(1).revision) {
                return Err(ItemRefused::Reworded);
            }
            match id.as_u128() {
                1 => Ok(needs_item(1)),
                2 => Err(ItemRefused::Closed),
                _ => Err(ItemRefused::NotFound),
            }
        }
        async fn needs_sources(&self) -> Result<Vec<crate::needs_you::SourceSetting>, String> {
            Ok(crate::needs_you::EVERY_SOURCE
                .into_iter()
                .map(crate::needs_you::default_setting)
                .collect())
        }
        async fn needs_source_set(
            &self,
            from: crate::needs_you::NeedsFrom,
            change: crate::needs_you::SourceChange,
        ) -> Result<crate::needs_you::SourceSetting, ItemRefused> {
            self.0.lock().push(format!("{from:?} {change:?}"));
            crate::needs_you::changed(&crate::needs_you::default_setting(from), change)
                .map_err(ItemRefused::Cant)
        }
        fn dm_typing(&self, agent: &str) -> bool {
            self.0.lock().push(format!("typing {agent}"));
            agent == "desk"
        }
        fn presence(&self, attending: bool, dm: Option<&str>) {
            self.0.lock().push(format!("presence {attending} {dm:?}"));
        }
    }

    fn needs_item(n: u128) -> crate::needs_you::NeedsItem {
        let mut new = crate::open_item::NewItem::ask(
            "desk",
            crate::open_item::OpenKind::Ask,
            None,
            "Which fix?",
        );
        new.needs = Some(crate::needs_you::NeedsKind::Decision);
        let item = crate::open_item::OpenItem {
            id: uuid::Uuid::from_u128(n),
            boss: "desk".into(),
            owner: "you".into(),
            kind: new.kind,
            session: None,
            line_message: None,
            text: new.text,
            holding_up: None,
            recommendation: None,
            options: vec!["Warm runner".into()],
            generalizes: None,
            done_when: None,
            dedupe_key: new.dedupe_key,
            opened_at: Utc::now(),
            last_said_at: None,
            said_count: 1,
            raised_at: None,
            sessions: vec![],
            prefer_scope: None,
            changed_at: Utc::now(),
            state: crate::open_item::OpenState::Open,
            closed_at: None,
            closed_by: None,
            closed_why: None,
            layout: Default::default(),
            cant_decide: None,
            due_at: None,
            chased_at: None,
            delivered_at: None,
            needs: new.needs,
            source: None,
            option_notes: BTreeMap::new(),
            snoozed_until: None,
            anchor: None,
            nudges: 0,
            next_nudge_at: None,
        };
        crate::needs_you::needs_item(&item, false, Utc::now()).unwrap()
    }

    #[tokio::test]
    async fn the_needs_you_sources_are_listed_and_changed_one_at_a_time() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d, Arc::new(Bearer), hub.clone());
            let (status, listed) = call(&app, "GET", "/api/desk/needs-you/sources").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(listed["sources"][0]["from"], "sessions");
            assert_eq!(listed["sources"][0]["loudness"], "right_away");
            assert_eq!(listed["sources"][3]["scope"]["dms"], true);
            let set = |from: &str| format!("/api/desk/needs-you/sources/{from}");
            let (status, slack) = send_json(
                &app,
                "PUT",
                &set("slack"),
                &json!({ "mentions": false, "people": ["Ann"], "loudness": "ask" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(slack["source"]["scope"]["people"], json!(["Ann"]));
            assert_eq!(slack["source"]["loudness"], "ask");
            let (status, why) =
                send_json(&app, "PUT", &set("sessions"), &json!({ "boards": ["x"] })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(why["error"], "Boards are for tickets only.");
            assert_eq!(
                send_json(&app, "PUT", &set("sessions"), &json!({ "volume": 3 }))
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                send_json(&app, "PUT", &set("fax"), &json!({})).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                hub.0.lock().len(),
                2,
                "only what read reached the boss's hub"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_needs_you_routes_list_and_act_on_items() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d, Arc::new(Bearer), hub.clone());
            let (status, listed) = call(&app, "GET", "/api/desk/needs-you").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(listed["items"][0]["kind"], "decision");
            assert_eq!(listed["items"][0]["choices"][0]["label"], "Warm runner");
            let act =
                |n: u128, a: &str| format!("/api/desk/needs-you/{}/{a}", uuid::Uuid::from_u128(n));
            let (status, done) = call_json(
                &app,
                &act(1, "answer"),
                &json!({ "answer": " Warm runner " }),
            )
            .await;
            assert_eq!(
                (status, done["item"]["state"].as_str()),
                (StatusCode::OK, Some("open"))
            );
            assert_eq!(
                call_json(&app, &act(1, "answer"), &json!({ "answer": " " }))
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                call_json(&app, &act(1, "snooze"), &json!({ "until": "tomorrow" }))
                    .await
                    .0,
                StatusCode::OK
            );
            assert_eq!(
                call_json(&app, &act(1, "snooze"), &json!({ "until": "someday" }))
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
            for a in ["wake", "dismiss", "delegate", "done", "undo"] {
                assert_eq!(
                    call(&app, "POST", &act(1, a)).await.0,
                    StatusCode::OK,
                    "{a}"
                );
            }
            assert_eq!(
                call(&app, "POST", &act(1, "shout")).await.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                call(&app, "POST", &act(2, "dismiss")).await.0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                call(&app, "POST", &act(9, "dismiss")).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                hub.0.lock().clone(),
                vec![
                    "Answer(\"Warm runner\")",
                    "Snooze(Tomorrow)",
                    "Wake",
                    "Dismiss",
                    "Delegate",
                    "Done",
                    "Undo",
                    "Dismiss",
                    "Dismiss",
                ]
            );
            let answer =
                |revision: &serde_json::Value| json!({ "answer": "Yes", "revision": revision });
            let read = &listed["items"][0]["revision"];
            assert_eq!(
                call_json(&app, &act(1, "answer"), &answer(read)).await.0,
                StatusCode::OK
            );
            let (status, said) = call_json(&app, &act(1, "answer"), &answer(&json!("older"))).await;
            assert_eq!(
                (status, said["code"].as_str()),
                (StatusCode::CONFLICT, Some("item_reworded"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_undo_route_says_each_outcome_by_its_status() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = crew_router(d, Arc::new(Bearer), Arc::new(Hub::default()));
            let uri = |n: u128| format!("/api/desk/decisions/{}/undo", uuid::Uuid::from_u128(n));
            let (status, body) = call(&app, "POST", &uri(1)).await;
            assert_eq!(
                (status, body["done"].as_str()),
                (StatusCode::OK, Some("let acme-web go"))
            );
            assert_eq!(call(&app, "POST", &uri(2)).await.0, StatusCode::CONFLICT);
            let (status, body) = call(&app, "POST", &uri(3)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "What ran is fixed forward.");
            assert_eq!(call(&app, "POST", &uri(4)).await.0, StatusCode::NOT_FOUND);
            assert_eq!(
                call(&app, "POST", "/api/desk/decisions/nope/undo").await.0,
                StatusCode::NOT_FOUND
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_forms_answers_by_key_are_answered_as_one_line_each_on_both_routes() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let mut form = crate::open_item::NewItem::ask(
                "desk",
                crate::open_item::OpenKind::Ask,
                None,
                "A few details for the export.",
            );
            form.layout.questions = crate::questions::parsed(&json!([
                { "key": "region", "question": "Which region?", "options": ["EU", "US"] },
                { "key": "name", "question": "What is it called?" },
            ]))
            .unwrap();
            let opened = d.store().item_open(&form).await.unwrap().item().id;
            d.store()
                .pool()
                .get()
                .await
                .unwrap()
                .execute(
                    "UPDATE boss_open_items SET id = $1 WHERE id = $2",
                    &[&uuid::Uuid::from_u128(1), &opened],
                )
                .await
                .unwrap();
            let hub = Arc::new(Hub::default());
            let app = crew_router(d, Arc::new(Bearer), hub.clone());
            let id = uuid::Uuid::from_u128(1);
            let answers = json!({ "questions": [
                { "key": "name", "answer": "Nightly\nexport" },
                { "key": "region", "answer": "eu" },
            ] });
            let (status, said) =
                call_json(&app, &format!("/api/desk/items/{id}/answer"), &answers).await;
            assert_eq!(
                (status, said["done"].as_str()),
                (
                    StatusCode::OK,
                    Some("Sent: region: EU\nname: Nightly export")
                )
            );
            let needs = format!("/api/desk/needs-you/{id}/answer");
            assert_eq!(call_json(&app, &needs, &answers).await.0, StatusCode::OK);
            assert_eq!(
                hub.0.lock().clone(),
                vec!["Answer(\"region: EU\\nname: Nightly export\")"]
            );
            for (refused, why) in [
                (
                    json!({ "questions": [{ "key": "colour", "answer": "Red" }] }),
                    "“colour” isn't",
                ),
                (
                    json!({ "questions": [{ "key": "name", "answer": " " }] }),
                    "at least one",
                ),
            ] {
                for uri in [format!("/api/desk/items/{id}/answer"), needs.clone()] {
                    let (status, said) = call_json(&app, &uri, &refused).await;
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                    assert!(said["error"].as_str().unwrap().contains(why), "{said}");
                }
            }
            let gone = uuid::Uuid::from_u128(5);
            assert_eq!(
                call_json(&app, &format!("/api/desk/items/{gone}/answer"), &answers)
                    .await
                    .0,
                StatusCode::NOT_FOUND,
                "a form that isn't kept isn't answered"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_item_routes_say_each_outcome_by_its_status() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = crew_router(d, Arc::new(Bearer), Arc::new(Hub::default()));
            let answer = |n: u128| format!("/api/desk/items/{}/answer", uuid::Uuid::from_u128(n));
            let body = json!({ "answer": " Wait for green " });
            let (status, said) = call_json(&app, &answer(1), &body).await;
            assert_eq!(
                (status, said["done"].as_str()),
                (StatusCode::OK, Some("Sent: Wait for green"))
            );
            assert_eq!(
                call_json(&app, &answer(2), &body).await.0,
                StatusCode::CONFLICT
            );
            let (status, said) = call_json(&app, &answer(3), &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(said["error"], "acme-web went ahead without you.");
            assert_eq!(
                call_json(&app, &answer(4), &body).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                call_json(&app, &answer(1), &json!({ "answer": "  " }))
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
            // "Always" with the answer: answered, and kept or said why not.
            let with_always = json!({ "answer": "Wait for green", "always": true });
            let (status, said) = call_json(&app, &answer(1), &with_always).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(said["done"], "Sent: Wait for green");
            assert_eq!(said["kept"], "From now on: Wait for green");
            let (status, said) = call_json(&app, &answer(5), &with_always).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(said["done"], "Sent: Wait for green");
            assert_eq!(said["notKept"], "That isn’t open any more.");
            assert!(said.get("kept").is_none());
            assert_eq!(
                call_json(&app, &answer(2), &with_always).await.0,
                StatusCode::CONFLICT,
                "not answered: nothing kept"
            );
            let always = |n: u128| format!("/api/desk/items/{}/always", uuid::Uuid::from_u128(n));
            let (status, said) = call_json(&app, &always(1), &json!({ "then": " wait " })).await;
            assert_eq!(
                (status, said["done"].as_str()),
                (StatusCode::OK, Some("From now on: wait"))
            );
            let (status, said) = call(&app, "POST", &always(1)).await;
            assert_eq!(
                (status, said["done"].as_str()),
                (StatusCode::OK, Some("From now on: your answer")),
                "no body: their answer"
            );
            assert_eq!(
                call(&app, "POST", &always(2)).await.0,
                StatusCode::NOT_FOUND
            );
            let (status, h) = call(&app, "GET", "/api/desk/handled").await;
            assert_eq!((status, h["yourself"].as_u64()), (StatusCode::OK, Some(23)));
            let (_, h) = call(&app, "GET", "/api/desk/handled?since=2026-11-12T18:00:00Z").await;
            assert_eq!(h["since"], "2026-11-12T18:00:00Z");
            assert_eq!(
                call(&app, "GET", "/api/desk/handled?since=yesterday")
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                call(&app, "GET", "/api/desk/handled?agent=nobody").await.0,
                StatusCode::NOT_FOUND
            );
            let drop = |n: u128| format!("/api/desk/items/{}/drop", uuid::Uuid::from_u128(n));
            assert_eq!(call(&app, "POST", &drop(1)).await.0, StatusCode::OK);
            assert_eq!(call(&app, "POST", &drop(9)).await.0, StatusCode::NOT_FOUND);
            assert_eq!(
                call(&app, "POST", "/api/desk/items/nope/drop").await.0,
                StatusCode::NOT_FOUND
            );
        })
        .await;
    }

    /// Lets everyone in as the one it was made with.
    struct Signer(Signed);

    #[async_trait::async_trait]
    impl Authorize for Signer {
        async fn authorize(
            &self,
            _: &HeaderMap,
            _: Option<&str>,
        ) -> Result<Option<String>, StatusCode> {
            match &self.0 {
                Signed::Admin => Ok(None),
                Signed::Person(_) | Signed::Phone { .. } => Err(StatusCode::FORBIDDEN),
            }
        }

        async fn authorize_own(
            &self,
            _: &HeaderMap,
            _: Option<&str>,
        ) -> Result<Signed, StatusCode> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_person_settles_their_own_cards_and_no_one_elses() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let as_ = |signed: Signed| {
                crew_router(
                    d.clone(),
                    Arc::new(Signer(signed)),
                    Arc::new(Hub::default()),
                )
            };
            let alice = as_(Signed::Person("alice".into()));
            let bob = as_(Signed::Person("bob".into()));
            let admin = as_(Signed::Admin);
            let card =
                |route: &str| format!("/api/desk/items/{}/{route}", uuid::Uuid::from_u128(1));
            let undo = format!("/api/desk/decisions/{}/undo", uuid::Uuid::from_u128(1));
            let answer = json!({ "answer": "Wait for green" });

            for app in [&alice, &admin] {
                assert_eq!(
                    call_json(app, &card("answer"), &answer).await.0,
                    StatusCode::OK
                );
                for route in ["drop", "done", "always"] {
                    assert_eq!(
                        call(app, "POST", &card(route)).await.0,
                        StatusCode::OK,
                        "{route}"
                    );
                }
                assert_eq!(call(app, "POST", &undo).await.0, StatusCode::OK);
            }

            let (status, said) = call_json(&bob, &card("answer"), &answer).await;
            assert_eq!(
                (status, said["error"].as_str()),
                (StatusCode::NOT_FOUND, Some("That isn’t open any more.")),
                "another person's card isn't there for them"
            );
            for route in ["drop", "done", "always"] {
                assert_eq!(
                    call(&bob, "POST", &card(route)).await.0,
                    StatusCode::NOT_FOUND,
                    "{route}"
                );
            }
            let (status, said) = call(&bob, "POST", &undo).await;
            assert_eq!(
                (status, said["error"].as_str()),
                (StatusCode::NOT_FOUND, Some("That decision isn’t there."))
            );
            let unknown = format!("/api/desk/items/{}/drop", uuid::Uuid::from_u128(9));
            assert_eq!(
                call(&alice, "POST", &unknown).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                call(&alice, "GET", "/api/desk/overview").await.0,
                StatusCode::FORBIDDEN,
                "the rest of the crew's routes stay administrators'"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn typing_and_presence_reach_the_boss() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d.clone(), Arc::new(Bearer), hub.clone());
            assert_eq!(
                call(&app, "POST", "/api/desk/dm/desk/typing").await.0,
                StatusCode::NO_CONTENT
            );
            assert_eq!(
                call(&app, "POST", "/api/desk/dm/nobody/typing").await.0,
                StatusCode::NOT_FOUND
            );
            let on = json!({ "attending": true, "dmOnScreen": "desk" });
            assert_eq!(
                call_json(&app, "/api/desk/presence", &on).await.0,
                StatusCode::NO_CONTENT
            );
            assert!(d.attended_at().is_some(), "Desk is in front of the person");
            let off = json!({ "attending": false, "dmOnScreen": " " });
            assert_eq!(
                call_json(&app, "/api/desk/presence", &off).await.0,
                StatusCode::NO_CONTENT
            );
            assert_eq!(d.attended_at(), None, "and no longer");
            assert_eq!(
                *hub.0.lock(),
                vec![
                    "typing desk".to_string(),
                    "typing nobody".to_string(),
                    "presence true Some(\"desk\")".to_string(),
                    "presence false None".to_string(),
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_preference_routes_list_change_and_set_aside_the_persons_own() {
        with_test_pool(build_pool, |pool| async move {
            use crate::preference::{PrefSource, Preference};
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let store = d.store();
            let red = Preference::new(
                "main",
                "a session wants to merge with CI red",
                "make it wait for green.",
                PrefScope::All,
                PrefSource::Said,
            );
            let key = Preference::new(
                "grp-1",
                "a staging test needs a key",
                "use the staging key",
                PrefScope::parse("repo:acme/web").unwrap(),
                PrefSource::Asked,
            );
            let mut gone = Preference::new(
                "main",
                "a session asks to deploy",
                "ask me",
                PrefScope::All,
                PrefSource::Said,
            );
            gone.state = PrefState::Retired;
            for p in [&red, &key, &gone] {
                store.preference_put(p).await.unwrap();
            }
            let app = crew_router(d.clone(), Arc::new(Bearer), Arc::new(Hub::default()));
            // Keeping one goes to the bosses' hub: with none, it says so.
            let (status, said) = send_json(
                &app,
                "POST",
                "/api/desk/preferences",
                &json!({ "whenText": "x", "thenText": "y" }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(said["error"], "There is no boss here.");
            assert_eq!(
                send_json(
                    &app,
                    "POST",
                    "/api/desk/preferences",
                    &json!({ "whenText": "x", "thenText": "y", "fromItem": "nope" }),
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );

            let (status, list) = call(&app, "GET", "/api/desk/preferences").await;
            assert_eq!(status, StatusCode::OK);
            let ids: Vec<&str> = list
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, [key.id.to_string(), red.id.to_string()]);
            let first = &list[0];
            assert_eq!(first["bossScope"], "grp-1");
            assert_eq!(first["scope"], "repo:acme/web");
            assert_eq!(first["source"], "asked");
            assert_eq!(first["state"], "active");
            assert_eq!(first["appliedCount"], 0);
            assert!(first["lastAppliedAt"].is_null());
            let (_, all) = call(&app, "GET", "/api/desk/preferences?all=true").await;
            assert_eq!(all.as_array().unwrap().len(), 3);

            let one = |id: uuid::Uuid, rest: &str| format!("/api/desk/preferences/{id}{rest}");
            let (status, changed) = send_json(
                &app,
                "PATCH",
                &one(red.id, ""),
                &json!({ "thenText": " hold it until CI is green. ", "scope": "group:grp-1" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{changed}");
            assert_eq!(changed["thenText"], "hold it until CI is green");
            assert_eq!(changed["scope"], "group:grp-1");
            assert_eq!(changed["whenText"], red.when_text);
            // Reworded by the person: theirs; a scope alone vouches nothing.
            let stamped = async |id: uuid::Uuid| store.written_outside(&[id]).await.unwrap();
            assert_eq!(stamped(red.id).await.get(&red.id), Some(&None));
            assert_eq!(
                send_json(
                    &app,
                    "PATCH",
                    &one(key.id, ""),
                    &json!({ "scope": "group:grp-1" })
                )
                .await
                .0,
                StatusCode::OK
            );
            assert!(stamped(key.id).await.is_empty());
            for bad in [
                json!({}),
                json!({ "whenText": "  " }),
                json!({ "scope": "planet:mars" }),
            ] {
                assert_eq!(
                    send_json(&app, "PATCH", &one(red.id, ""), &bad).await.0,
                    StatusCode::BAD_REQUEST,
                    "{bad}"
                );
            }

            let (status, paused) = call(&app, "POST", &one(red.id, "/pause")).await;
            assert_eq!(
                (status, paused["state"].as_str()),
                (StatusCode::OK, Some("paused"))
            );
            let (_, resumed) = call(&app, "POST", &one(red.id, "/resume")).await;
            assert_eq!(resumed["state"], "active");
            let (_, retired) = call(&app, "POST", &one(red.id, "/retire")).await;
            assert_eq!(retired["state"], "retired");
            // Forgotten is gone: it can't be resumed or changed again.
            for (method, rest) in [("POST", "/resume"), ("POST", "/pause")] {
                assert_eq!(
                    call(&app, method, &one(red.id, rest)).await.0,
                    StatusCode::NOT_FOUND
                );
            }
            assert_eq!(
                send_json(
                    &app,
                    "PATCH",
                    &one(gone.id, ""),
                    &json!({ "thenText": "x" })
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                call(&app, "POST", &one(key.id, "/explode")).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                call(&app, "POST", "/api/desk/preferences/nope/pause")
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                store.preference(key.id).await.unwrap().unwrap().state,
                PrefState::Active
            );
        })
        .await;
    }

    async fn call_json(app: &Router, uri: &str, body: &Value) -> (StatusCode, Value) {
        send_json(app, "POST", uri, body).await
    }

    async fn send_json(app: &Router, method: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", "Bearer hub-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn desk(pool: workforce_postgres::PostgresPool, dir: &std::path::Path) -> Desk {
        DeskStore::migrate(&pool).await.unwrap();
        Desk::start(
            DeskStore::from_pool(pool),
            crate::service::Options {
                programs: crate::testing::programs("/bin/false".into(), "/bin/false".into()),
                env: BTreeMap::new(),
                run_dir: dir.join("run"),
                scrollback_bytes: 1024,
                approval_timeout: std::time::Duration::from_secs(30),
                restore: crate::service::RestorePolicy::Off,
                adopt_every: None,
                read_usage_every: None,
                holder: None,
                hub_internal: Default::default(),
                account_keys: None,
                line_reach: crate::line::Reach::Group,
                memory: Default::default(),
                bosses: Default::default(),
                sight: Default::default(),
            },
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    async fn call(app: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", "Bearer hub-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn settle(d: &Desk, n: usize) {
        for _ in 0..100 {
            if d.activity(Filter::All, None, 500)
                .await
                .unwrap()
                .events
                .len()
                >= n
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn activity_overview_manager_and_suggestions_are_served() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d.clone(), Arc::new(Bearer), hub.clone());
            let scout = Party::agent("scout", "Scout");
            d.note(
                Event::new(
                    Kind::Question,
                    scout.clone(),
                    Some(scout.clone()),
                    "asked “main or dev?”",
                )
                .detail(json!({"question": {"text": "main or dev?", "options": ["main", "dev"]}})),
            );
            d.note(Event::new(
                Kind::Nudged,
                Party::manager("desk", "Desk"),
                Some(scout.clone()),
                "asked Scout how it’s going",
            ));
            settle(&d, 2).await;

            let (status, page) = call(&app, "GET", "/api/desk/activity?limit=1&filter=all").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(page["events"][0]["kind"], "nudged");
            assert_eq!(page["events"][0]["actor"]["kind"], "manager");
            assert_eq!(page["more"], true);
            let older = page["events"][0]["id"].as_str().unwrap();
            let (_, page) = call(&app, "GET", &format!("/api/desk/activity?before={older}")).await;
            assert_eq!(page["events"][0]["kind"], "question");
            assert_eq!(page["more"], false);
            let (_, page) = call(&app, "GET", "/api/desk/activity?filter=needs_you").await;
            assert_eq!(page["events"].as_array().unwrap().len(), 1);
            let (_, page) = call(&app, "GET", "/api/desk/activity?filter=manager").await;
            assert_eq!(page["events"][0]["text"], "asked Scout how it’s going");

            let (_, o) = call(&app, "GET", "/api/desk/overview").await;
            assert_eq!(
                o["counts"],
                json!({"working": 0, "needsYou": 1, "doneToday": 0})
            );
            assert_eq!(o["items"][0]["kind"], "agent");
            assert_eq!(o["items"][0]["state"], "needs_you");
            assert_eq!(o["items"][0]["question"]["options"], json!(["main", "dev"]));
            assert_eq!(o["brief"], Value::Null);

            let (_, m) = call(&app, "GET", "/api/desk/manager").await;
            assert_eq!(
                m,
                json!({
                    "agentId": "desk", "level": "suggest", "bosses": [], "sealed": [],
                    "handled": {"own": 0, "preference": 0, "escalated": 0, "personFirst": 0},
                })
            );

            let made = |text: &str| Suggestion {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                text: text.into(),
                action: json!({"tool": "crew.nudge", "input": {"agent": "scout"}}),
                state: SuggestionState::Open,
                subject: Some(scout.clone()),
                agent_id: "desk".into(),
            };
            let (keep, drop, refuse) = (made("Ask Scout"), made("Leave it"), made("impossible"));
            for s in [&keep, &drop, &refuse] {
                d.store().put_suggestion(s).await.unwrap();
            }
            let (_, list) = call(&app, "GET", "/api/desk/suggestions").await;
            assert_eq!(list["suggestions"].as_array().unwrap().len(), 3);
            assert_eq!(list["suggestions"][0]["state"], "open");
            assert_eq!(list["suggestions"][0]["subject"]["id"], "scout");

            let (status, done) = call(
                &app,
                "POST",
                &format!("/api/desk/suggestions/{}/accept", keep.id),
            )
            .await;
            assert_eq!(
                (status, done["state"].as_str()),
                (StatusCode::OK, Some("done"))
            );
            assert_eq!(*hub.0.lock(), vec![keep.id.clone()]);
            let (status, _) = call(
                &app,
                "POST",
                &format!("/api/desk/suggestions/{}/accept", keep.id),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            let (status, body) = call(
                &app,
                "POST",
                &format!("/api/desk/suggestions/{}/accept", refuse.id),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "That session isn’t running any more.");

            let (status, _) = call(
                &app,
                "POST",
                &format!("/api/desk/suggestions/{}/dismiss", drop.id),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            settle(&d, 3).await;
            let (_, page) = call(&app, "GET", "/api/desk/activity").await;
            let dismissed = &page["events"][0];
            assert_eq!(
                (
                    dismissed["kind"].as_str(),
                    dismissed["actor"]["kind"].as_str()
                ),
                (Some("dismissed"), Some("you"))
            );
            assert_eq!(dismissed["suggestionId"], drop.id.as_str());
            assert_eq!(dismissed["text"], "dismissed the suggestion about Scout");
            let (status, _) = call(&app, "POST", "/api/desk/suggestions/nope/dismiss").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        })
        .await;
    }

    /// Signed in, but not the person who holds the hub.
    struct NotHolder;

    #[async_trait::async_trait]
    impl Authorize for NotHolder {
        async fn authorize(
            &self,
            h: &HeaderMap,
            q: Option<&str>,
        ) -> Result<Option<String>, StatusCode> {
            Bearer
                .authorize(h, q)
                .await
                .map(|_| Some("someone-else".into()))
        }
        async fn authorize_holder(
            &self,
            _: &HeaderMap,
            _: Option<&str>,
        ) -> Result<Option<String>, StatusCode> {
            Err(StatusCode::FORBIDDEN)
        }
    }

    /// An overseer's own limits are the holder's alone to change: anyone
    /// else's accept or dismiss of that card is refused and changes
    /// nothing; their answers to other suggestions stand as before.
    #[tokio::test]
    async fn only_the_holder_answers_a_card_that_changes_an_overseers_own_limits() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d.clone(), Arc::new(NotHolder), hub.clone());
            let card = |tool: &str| Suggestion {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                text: "Set Act fully's daily budget to $5,000.00".into(),
                action: json!({"tool": tool, "input": {"agent_id": "desk", "budget_usd_per_day": 5000}}),
                state: SuggestionState::Open,
                subject: None,
                agent_id: "desk".into(),
            };
            let other = card("crew.nudge");
            let holders: Vec<Suggestion> = crate::crew::HOLDERS_TOOLS.map(card).into();
            for s in holders.iter().chain([&other]) {
                d.store().put_suggestion(s).await.unwrap();
            }
            for s in &holders {
                for answer in ["accept", "dismiss"] {
                    let (status, _) = call(
                        &app,
                        "POST",
                        &format!("/api/desk/suggestions/{}/{answer}", s.id),
                    )
                    .await;
                    assert_eq!(status, StatusCode::FORBIDDEN, "{answer} {}", s.action);
                }
                let kept = d.store().suggestion(&s.id).await.unwrap().unwrap();
                assert_eq!(kept.state, SuggestionState::Open);
            }
            assert!(hub.0.lock().is_empty(), "nothing was done");
            let (status, _) = call(
                &app,
                "POST",
                &format!("/api/desk/suggestions/{}/accept", other.id),
            )
            .await;
            assert_eq!(status, StatusCode::OK);

            // The holder accepts it.
            let holder = crew_router(d.clone(), Arc::new(Bearer), hub.clone());
            let (status, done) = call(
                &holder,
                "POST",
                &format!("/api/desk/suggestions/{}/accept", holders[0].id),
            )
            .await;
            assert_eq!((status, done["state"].as_str()), (StatusCode::OK, Some("done")));
        })
        .await;
    }

    /// The yes to a card that warns of a charge is the holder's alone: the
    /// hub's token by itself accepts none, and it stays open.
    #[tokio::test]
    async fn only_the_holder_accepts_a_card_that_warns_of_a_charge() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let token = crate::testing::hub_token_alone();
            let app = crew_router(d.clone(), token, hub.clone());
            let card = |tool: &str, text: &str| Suggestion {
                id: crate::crew::new_id(),
                at: crate::crew::now(),
                text: text.into(),
                action: json!({"tool": tool, "input": {}}),
                state: SuggestionState::Open,
                subject: None,
                agent_id: "desk".into(),
            };
            let plain = "Continue web in Claude Code?";
            let warned = format!("{plain} Next is held for Fable. {}", Desk::MAY_CHARGE);
            let charged = crate::crew::STARTS_TOOLS.map(|tool| card(tool, &warned));
            // A move to another login is as before, whatever its card says.
            let ordinary = [
                card("crew.handoff", plain),
                card("crew.nudge", "Nudge web"),
                card("crew.switch_login", &warned),
            ];
            let dropped = card("crew.handoff", &warned);
            for s in charged.iter().chain(&ordinary).chain([&dropped]) {
                d.store().put_suggestion(s).await.unwrap();
            }
            let to =
                |s: &Suggestion, answer: &str| format!("/api/desk/suggestions/{}/{answer}", s.id);
            for s in &charged {
                let (status, said) = call(&app, "POST", &to(s, "accept")).await;
                assert_eq!(status, StatusCode::CONFLICT, "{}", s.action);
                let why = said["error"].as_str().unwrap();
                for part in ["Only the person", "nothing was started", "update Desk"] {
                    assert!(why.contains(part), "{part}: {why}");
                }
                let kept = d.store().suggestion(&s.id).await.unwrap().unwrap();
                assert_eq!(kept.state, SuggestionState::Open);
            }
            assert!(hub.0.lock().is_empty(), "nothing was started");

            // Every other card, and a no to this one, as before.
            for s in &ordinary {
                let (status, _) = call(&app, "POST", &to(s, "accept")).await;
                assert_eq!(status, StatusCode::OK, "{}", s.action);
            }
            let (status, _) = call(&app, "POST", &to(&dropped, "dismiss")).await;
            assert_eq!(status, StatusCode::OK);

            // Another device of theirs, as a phone, is told where to answer.
            let phone = crew_router(d.clone(), crate::testing::other_device(), hub.clone());
            let (status, said) = call(&phone, "POST", &to(&charged[0], "accept")).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(said["error"], FROM_YOUR_DESK);
            assert!(FROM_YOUR_DESK.contains("Desk on your computer"));
            // Not known who it is: said so, and nothing done.
            let unread = crew_router(d.clone(), crate::testing::not_looked_up(), hub.clone());
            let (status, _) = call(&unread, "POST", &to(&charged[0], "accept")).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            let kept = d.store().suggestion(&charged[0].id).await.unwrap().unwrap();
            assert_eq!(kept.state, SuggestionState::Open);

            // The Desk paired with the holder is no administrator: it accepts
            // the cards that warn of a charge, by their tool and not by their
            // text alone, and answers nothing else.
            let refused = [
                card("crew.nudge", "Nudge web"),
                card("crew.nudge", &warned),
                card("crew.handoff", plain),
                card("crew.switch_login", plain),
            ];
            let moved = card("crew.switch_login", &warned);
            for s in refused.iter().chain([&moved]) {
                d.store().put_suggestion(s).await.unwrap();
            }
            let paired = crew_router(d.clone(), crate::testing::paired_desk(), hub.clone());
            for s in &refused {
                let (status, _) = call(&paired, "POST", &to(s, "accept")).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{}", s.action);
            }
            let (status, _) = call(&paired, "POST", &to(&charged[0], "dismiss")).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            for s in charged.iter().chain([&moved]) {
                let (status, _) = call(&paired, "POST", &to(s, "accept")).await;
                assert_eq!(status, StatusCode::OK, "{}", s.action);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_manager_route_says_each_groups_boss_and_the_main_overseer_apart() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = crew_router(d.clone(), Arc::new(Bearer), Arc::new(Hub::default()));
            d.set_bosses(vec![
                crate::Boss {
                    agent: "desk".into(),
                    name: "Desk".into(),
                    scope: crate::scope::Scope::Ungrouped,
                    level: "suggest".into(),
                    takes_questions: true,
                },
                crate::Boss {
                    agent: "sarah".into(),
                    name: "Sarah".into(),
                    scope: crate::scope::Scope::Group("g-acme".into()),
                    level: "act".into(),
                    takes_questions: true,
                },
            ]);
            // Globex is named for a boss that oversees nothing now: sealed.
            d.change_layout(|l| {
                l.create("g-acme", "Acme", &[], None)?
                    .create("g-globex", "Globex", &[], None)
            })
            .await
            .unwrap();
            d.bound_groups(["g-acme".to_string(), "g-globex".to_string()])
                .await;
            use crate::decision::{BossDecision, How, Need};
            for (boss, need, how) in [
                ("desk", Need::Approval, How::Own),
                ("desk", Need::Question, How::Preference),
                ("desk", Need::Choice, How::Own),
                ("sarah", Need::Stall, How::Escalated),
            ] {
                d.store()
                    .decision_put(&BossDecision::new(boss, need, "did it", "because", how))
                    .await
                    .unwrap();
            }
            let (status, m) = call(&app, "GET", "/api/desk/manager").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(m["agentId"], "desk");
            assert_eq!(m["sealed"], json!(["g-globex"]));
            // Today's counts on each boss's row: needs only, not choices.
            assert_eq!(
                m["handled"],
                json!({"own": 1, "preference": 1, "escalated": 0, "personFirst": 0})
            );
            assert_eq!(
                m["bosses"],
                json!([{
                    "agentId": "sarah", "name": "Sarah", "group": "g-acme", "level": "act",
                    "handled": {"own": 0, "preference": 0, "escalated": 1, "personFirst": 0},
                }])
            );
        })
        .await;
    }

    async fn send(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", "Bearer hub-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn the_summary_route_answers_each_room_and_reads_move_through_their_routes() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let hub = Arc::new(Hub::default());
            let app = crew_router(d.clone(), Arc::new(Bearer), hub.clone());
            let room = d
                .create_room(crate::rooms::NewRoom {
                    name: "Atlas launch".into(),
                    members: vec![],
                    default_member: None,
                    ..Default::default()
                })
                .await
                .unwrap();
            let (status, summary) = call(&app, "GET", "/api/desk/unread").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(summary["rooms"][0]["roomId"], json!(room.id));
            assert_eq!(summary["rooms"][0]["main"]["count"], json!(0));
            assert_eq!(summary["activity"], json!({ "count": 0, "lastAt": null }));
            assert!(summary["floor"].is_string());

            let place = format!("room:{}", room.id);
            let put = json!({ "puts": [{ "place": place, "point": { "at": "2026-10-30T10:00:00Z", "message": null }, "mark": "advance" }] });
            let (status, changed) = send(&app, "PUT", "/api/desk/reads", put.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(changed, json!({ "reads": [{ "place": place, "at": "2026-10-30T10:00:00Z", "message": null }] }));
            let (_, again) = send(&app, "PUT", "/api/desk/reads", put).await;
            assert_eq!(again, json!({ "reads": [] }), "no point moved");
            let (_, reads) = call(&app, "GET", "/api/desk/reads").await;
            assert!(reads["reads"].as_array().unwrap().iter().any(|r| r["place"] == json!(place)));
            let (status, _) = send(&app, "PUT", "/api/desk/reads", json!({ "puts": [{ "place": "floor", "point": { "at": "2026-10-30T10:00:00Z" }, "mark": "set" }] })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "the floor is Desk's own");
            let (status, all) = send(&app, "POST", "/api/desk/reads/all", json!({ "scope": { "room": room.id } })).await;
            assert_eq!((status, all), (StatusCode::OK, json!({ "reads": [] })));
            let (status, _) = send(&app, "POST", "/api/desk/reads/all", json!({ "scope": "everything" })).await;
            assert_eq!(status, StatusCode::OK);
        })
        .await;
    }

    #[tokio::test]
    async fn the_directive_routes_answer_add_and_stop_asking() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let app = crew_router(d.clone(), Arc::new(Bearer), Arc::new(Hub::default()));
            let (status, v) = call(&app, "GET", "/api/desk/directives").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(v["bossScope"], "main");
            assert_eq!(v["questions"][0]["key"], "merge");
            assert!(v["questions"][0]["answer"].is_null());
            let (status, v) = send_json(
                &app,
                "POST",
                "/api/desk/directives/answer",
                &json!({ "key": "merge", "answer": "checks" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(v["questions"][0]["answer"], "checks");
            let (status, _) = send_json(
                &app,
                "POST",
                "/api/desk/directives/answer",
                &json!({ "key": "merge", "answer": "maybe" }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, v) = send_json(
                &app,
                "POST",
                "/api/desk/directives/own",
                &json!({ "text": "Never touch billing" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(v["own"][0]["text"], "Never touch billing");
            let (_, v) = send_json(
                &app,
                "POST",
                "/api/desk/directives/asking",
                &json!({ "stop": true }),
            )
            .await;
            assert_eq!(v["stopAsking"], true);
            // A group that isn't there.
            let (status, _) = call(&app, "GET", "/api/desk/directives?boss=nope").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            // The preferences list says which are directives.
            let (_, list) = call(&app, "GET", "/api/desk/preferences").await;
            assert!(list
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["directive"] == "merge" && p["directiveAnswer"] == "checks"));
        })
        .await;
    }
}
