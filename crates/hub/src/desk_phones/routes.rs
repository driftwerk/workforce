//! What a phone may ask of this hub, by route: every route of Desk's, each
//! marked, and nothing that isn't marked. Matched on parsed path segments as
//! the router matches them, never on prefixes. What a phone may send inside a
//! socket it opens is said where that socket's frames are read
//! ([`workforce_desk::phone::Needs`]).

use axum::http::Method;

/// Whether a phone may ask for a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum May {
    Always,
    /// Always, for words read aloud and nothing else: a phone that can't be
    /// read in time goes by its last reading
    /// ([`workforce_desk::voices::lets_hear`]).
    Hears,
    /// Only while it may run things (`may_run`).
    MayRun,
    Never,
}

/// One segment of a route, ordered as the router prefers them: a literal,
/// any one segment, or (last only) one or more segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Tail,
    One,
    Lit(&'static str),
}

#[derive(Clone, Copy)]
struct Route {
    method: &'static str,
    /// As the router is given it.
    pattern: &'static str,
    may: May,
}

const fn always(method: &'static str, pattern: &'static str) -> Route {
    Route {
        method,
        pattern,
        may: May::Always,
    }
}

const fn hears(method: &'static str, pattern: &'static str) -> Route {
    Route {
        method,
        pattern,
        may: May::Hears,
    }
}

const fn may_run(method: &'static str, pattern: &'static str) -> Route {
    Route {
        method,
        pattern,
        may: May::MayRun,
    }
}

const fn never(method: &'static str, pattern: &'static str) -> Route {
    Route {
        method,
        pattern,
        may: May::Never,
    }
}

/// Every route of Desk's. One missing is refused, and fails this module's
/// test.
const ROUTES: &[Route] = &[
    // Read sessions, conversations, agents and Needs you; send sessions messages; answer;
    // stop a turn; watch a terminal; talk.
    always("GET", "/api/agents"),
    always("GET", "/api/desk/appearance"),
    always("GET", "/api/desk/conversations"),
    always("GET", "/api/desk/conversations/{agent}"),
    always("PUT", "/api/desk/conversations/{agent}/read"),
    always("GET", "/api/desk/conversations/{agent}/search"),
    always("GET", "/api/desk/conversations/{agent}/threads"),
    always("GET", "/api/desk/dm/{agent}/listen"),
    always("POST", "/api/desk/dm/{agent}/say"),
    always("POST", "/api/desk/dm/{agent}/stop"),
    always("POST", "/api/desk/dm/{agent}/stop/{message}"),
    always("GET", "/api/desk/events"),
    always("GET", "/api/desk/features"),
    always("GET", "/api/desk/floor"),
    always("GET", "/api/desk/layout"),
    always("DELETE", "/api/desk/line/{id}"),
    always("PATCH", "/api/desk/line/{id}"),
    always("POST", "/api/desk/line/{id}/answer"),
    always("POST", "/api/desk/line/{id}/dismiss"),
    always("POST", "/api/desk/line/{id}/now"),
    always("GET", "/api/desk/needs-you"),
    always("POST", "/api/desk/needs-you/{id}/{act}"),
    always("POST", "/api/desk/needs/decide"),
    always("GET", "/api/desk/sessions"),
    always("GET", "/api/desk/sessions/closed"),
    always("POST", "/api/desk/sessions/{id}/approvals/{approval}"),
    always("POST", "/api/desk/sessions/{id}/asked/allow"),
    always("POST", "/api/desk/sessions/{id}/asked/dismiss"),
    always("GET", "/api/desk/sessions/{id}/conversation"),
    always("POST", "/api/desk/sessions/{id}/interrupt"),
    always("GET", "/api/desk/sessions/{id}/line"),
    always("POST", "/api/desk/sessions/{id}/line"),
    always("GET", "/api/desk/sessions/{id}/lineage"),
    always("GET", "/api/desk/sessions/{id}/pty"),
    always("GET", "/api/desk/terminals"),
    always("GET", "/api/desk/terminals/{id}/pty"),
    always("GET", "/api/desk/threads/search"),
    always("GET", "/api/desk/voice/relay"),
    always("POST", "/api/desk/voice/session"),
    always("GET", "/api/desk/voices"),
    always("PUT", "/api/desk/voices/agent"),
    always("POST", "/api/desk/voices/custom"),
    always("POST", "/api/desk/voices/custom/remove"),
    always("PUT", "/api/desk/voices/default"),
    always("POST", "/api/desk/voices/hear"),
    always("POST", "/api/desk/voices/key"),
    always("POST", "/api/desk/voices/lookup"),
    always("POST", "/api/desk/voices/sample"),
    hears("POST", "/api/desk/voices/say"),
    always("GET", "/ws/desk"),
    // Start, resume and close sessions.
    may_run("GET", "/api/desk/engines"),
    may_run("GET", "/api/desk/folders"),
    may_run("POST", "/api/desk/sessions"),
    may_run("GET", "/api/desk/sessions/{id}/closing"),
    may_run("POST", "/api/desk/sessions/{id}/end"),
    may_run("POST", "/api/desk/sessions/{id}/restart"),
    may_run("POST", "/api/desk/sessions/{id}/resume"),
    may_run("POST", "/api/desk/sessions/{id}/stop"),
    // Desk's own controls, and what a phone's app has no page for.
    never("GET", "/api/desk/accounts"),
    never("POST", "/api/desk/accounts"),
    never("PUT", "/api/desk/accounts/auto-switch"),
    never("POST", "/api/desk/accounts/needs/{id}/put-off"),
    never("PUT", "/api/desk/accounts/own-sign-in"),
    never("POST", "/api/desk/accounts/problems/{id}/dismiss"),
    never("DELETE", "/api/desk/accounts/sign-ins/{id}"),
    never("POST", "/api/desk/accounts/sign-ins/{id}/code"),
    never("GET", "/api/desk/accounts/sign-ins/{id}/direct"),
    never("PUT", "/api/desk/accounts/standing"),
    never("POST", "/api/desk/accounts/switch-all"),
    never("DELETE", "/api/desk/accounts/{id}"),
    never("PATCH", "/api/desk/accounts/{id}"),
    never("POST", "/api/desk/accounts/{id}/hand-over"),
    never("POST", "/api/desk/accounts/{id}/sign-in"),
    never("GET", "/api/desk/activity"),
    never("GET", "/api/desk/agent-grants"),
    never("DELETE", "/api/desk/agent-grants/{id}"),
    never("POST", "/api/desk/agent-grants/{id}/restore"),
    never("GET", "/api/desk/agent-talks"),
    never("GET", "/api/desk/agent-talks/settings"),
    never("PUT", "/api/desk/agent-talks/settings"),
    never("GET", "/api/desk/agent-talks/{id}"),
    never("POST", "/api/desk/agent-talks/{id}/decide"),
    never("POST", "/api/desk/agent-talks/{id}/resume"),
    never("POST", "/api/desk/agent-talks/{id}/say"),
    never("POST", "/api/desk/agent-talks/{id}/stop"),
    never("GET", "/api/desk/agents/{agent}/connections"),
    never("PUT", "/api/desk/agents/{agent}/connections"),
    never("GET", "/api/desk/agents/{agent}/documents"),
    never("GET", "/api/desk/agents/{agent}/notice-prefs"),
    never("PUT", "/api/desk/agents/{agent}/notice-prefs"),
    never("DELETE", "/api/desk/agents/{agent}/sealed"),
    never("GET", "/api/desk/agents/{agent}/sealed"),
    never("DELETE", "/api/desk/agents/{agent}/sealed/{id}"),
    never("POST", "/api/desk/agents/{agent}/speech"),
    never("GET", "/api/desk/allows"),
    never("DELETE", "/api/desk/allows/{id}"),
    never("PUT", "/api/desk/appearance"),
    never("GET", "/api/desk/assignments"),
    never("POST", "/api/desk/assignments/{id}/close"),
    never("POST", "/api/desk/assignments/{id}/release"),
    never("GET", "/api/desk/bank/skills"),
    never("DELETE", "/api/desk/bank/skills/{skill}"),
    never("GET", "/api/desk/boards"),
    never("POST", "/api/desk/boards"),
    never("POST", "/api/desk/boards/link/check"),
    never("POST", "/api/desk/boards/link/me"),
    never("POST", "/api/desk/boards/link/members"),
    never("DELETE", "/api/desk/boards/{id}"),
    never("PATCH", "/api/desk/boards/{id}"),
    never("DELETE", "/api/desk/boards/{id}/link"),
    never("PUT", "/api/desk/boards/{id}/link"),
    never("POST", "/api/desk/boards/{id}/me"),
    never("POST", "/api/desk/boards/{id}/pause"),
    never("POST", "/api/desk/boards/{id}/sync"),
    never("GET", "/api/desk/boards/{id}/tickets"),
    never("GET", "/api/desk/boss-links"),
    never("PUT", "/api/desk/boss-links/{group}"),
    never("DELETE", "/api/desk/boss-links/{group}/{link}"),
    never("GET", "/api/desk/boss/stop"),
    never("PUT", "/api/desk/boss/stop"),
    never("POST", "/api/desk/boss/{agent}/resume"),
    never("GET", "/api/desk/boss/{agent}/state"),
    never("GET", "/api/desk/boss/{agent}/updates"),
    never("PUT", "/api/desk/boss/{agent}/updates"),
    never("POST", "/api/desk/boss/{agent}/updates/roundup"),
    never("GET", "/api/desk/boss/{agent}/work"),
    never("GET", "/api/desk/bosses"),
    never("DELETE", "/api/desk/bosses/paused"),
    never("POST", "/api/desk/bosses/stop"),
    never("PUT", "/api/desk/breaker/plan"),
    never("PUT", "/api/desk/breaker/rules"),
    never("POST", "/api/desk/breakers/continue"),
    never("POST", "/api/desk/breakers/keep"),
    never("GET", "/api/desk/browser"),
    never("DELETE", "/api/desk/browser/chrome/{id}"),
    never("POST", "/api/desk/browser/chrome/{id}/{what}"),
    never("GET", "/api/desk/browser/settings"),
    never("PUT", "/api/desk/browser/settings"),
    never("GET", "/api/desk/browser/shots/{file}"),
    never("POST", "/api/desk/browser/show"),
    never("POST", "/api/desk/browser/stop"),
    never("GET", "/api/desk/budgets"),
    never("POST", "/api/desk/budgets"),
    never("DELETE", "/api/desk/budgets/{id}"),
    never("PATCH", "/api/desk/budgets/{id}"),
    never("GET", "/api/desk/calendars"),
    never("POST", "/api/desk/calendars"),
    never("POST", "/api/desk/calendars/act"),
    never("GET", "/api/desk/calendars/acts/{id}"),
    never("POST", "/api/desk/calendars/acts/{id}/undo"),
    never("GET", "/api/desk/calendars/events"),
    never("POST", "/api/desk/calendars/free"),
    never("GET", "/api/desk/calendars/google"),
    never("DELETE", "/api/desk/calendars/icloud"),
    never("GET", "/api/desk/calendars/icloud"),
    never("POST", "/api/desk/calendars/icloud"),
    never("GET", "/api/desk/calendars/mac"),
    never("POST", "/api/desk/calendars/mac/changed"),
    never("GET", "/api/desk/calendars/mac/relay"),
    never("POST", "/api/desk/calendars/mac/relay/{id}"),
    never("POST", "/api/desk/calendars/views"),
    never("DELETE", "/api/desk/calendars/views/{id}"),
    never("PATCH", "/api/desk/calendars/views/{id}"),
    never("DELETE", "/api/desk/calendars/{id}"),
    never("PATCH", "/api/desk/calendars/{id}"),
    never("POST", "/api/desk/calendars/{id}/events"),
    never("DELETE", "/api/desk/calendars/{id}/events/{event}"),
    never("PATCH", "/api/desk/calendars/{id}/events/{event}"),
    never("POST", "/api/desk/calendars/{id}/events/{event}/restore"),
    never("GET", "/api/desk/charges"),
    never("GET", "/api/desk/computer/access"),
    never("PUT", "/api/desk/computer/access"),
    never("GET", "/api/desk/computer/activity"),
    never("GET", "/api/desk/computer/disk-access"),
    never("GET", "/api/desk/computer/grants"),
    never("DELETE", "/api/desk/computer/grants/{id}"),
    never("GET", "/api/desk/computer/on-its-own"),
    never("PUT", "/api/desk/computer/on-its-own"),
    never("POST", "/api/desk/computer/on-its-own/ask-again"),
    never("POST", "/api/desk/computer/sessions/{session_id}/forget"),
    never("DELETE", "/api/desk/connection-flows/{flow}"),
    never("GET", "/api/desk/connection-flows/{flow}"),
    never("GET", "/api/desk/connections"),
    never("DELETE", "/api/desk/connections/{connector}"),
    never("POST", "/api/desk/connections/{connector}"),
    never("POST", "/api/desk/connections/{connector}/app"),
    never("POST", "/api/desk/connections/{connector}/oauth/start"),
    never("POST", "/api/desk/connections/{connector}/test"),
    never("DELETE", "/api/desk/connections/{connector}/{connection}"),
    never("PATCH", "/api/desk/connections/{connector}/{connection}"),
    never("POST", "/api/desk/connections/{connector}/{connection}"),
    never(
        "POST",
        "/api/desk/connections/{connector}/{connection}/approve",
    ),
    never(
        "GET",
        "/api/desk/connections/{connector}/{connection}/models",
    ),
    never(
        "PUT",
        "/api/desk/connections/{connector}/{connection}/models",
    ),
    never(
        "POST",
        "/api/desk/connections/{connector}/{connection}/test",
    ),
    never("GET", "/api/desk/conversations/{agent}/channels"),
    never("POST", "/api/desk/conversations/{agent}/channels"),
    never(
        "POST",
        "/api/desk/conversations/{agent}/channels/{conversation}/move",
    ),
    never(
        "POST",
        "/api/desk/conversations/{agent}/channels/{conversation}/resume",
    ),
    never(
        "POST",
        "/api/desk/conversations/{agent}/channels/{conversation}/state",
    ),
    never(
        "POST",
        "/api/desk/conversations/{agent}/channels/{conversation}/stop",
    ),
    never("POST", "/api/desk/conversations/{agent}/close"),
    never(
        "POST",
        "/api/desk/conversations/{agent}/helpers/{conversation}/resume",
    ),
    never(
        "POST",
        "/api/desk/conversations/{agent}/helpers/{conversation}/stop",
    ),
    never("POST", "/api/desk/conversations/{agent}/messages"),
    never(
        "DELETE",
        "/api/desk/conversations/{agent}/messages/{message}",
    ),
    never(
        "GET",
        "/api/desk/conversations/{agent}/messages/{message}/memories",
    ),
    never("GET", "/api/desk/crew/relay"),
    never("POST", "/api/desk/crew/relay/{id}"),
    never("POST", "/api/desk/crew/served"),
    never("GET", "/api/desk/dashboards"),
    never("POST", "/api/desk/dashboards"),
    never("DELETE", "/api/desk/dashboards/{id}"),
    never("GET", "/api/desk/dashboards/{id}"),
    never("PUT", "/api/desk/dashboards/{id}"),
    never("POST", "/api/desk/decisions/{id}/undo"),
    never("GET", "/api/desk/directives"),
    never("POST", "/api/desk/directives/answer"),
    never("POST", "/api/desk/directives/asking"),
    never("POST", "/api/desk/directives/own"),
    never("POST", "/api/desk/dm/{agent}/typing"),
    never("GET", "/api/desk/engine-key"),
    never("POST", "/api/desk/engines/read"),
    never("POST", "/api/desk/engines/sign-ins"),
    never("DELETE", "/api/desk/engines/sign-ins/{id}"),
    never("GET", "/api/desk/engines/sign-ins/{id}"),
    never("POST", "/api/desk/engines/sign-ins/{id}/token"),
    never("POST", "/api/desk/folders"),
    never("GET", "/api/desk/grants"),
    never("DELETE", "/api/desk/grants/{group}"),
    never("GET", "/api/desk/grants/{group}"),
    never("PUT", "/api/desk/grants/{group}"),
    never("GET", "/api/desk/groups"),
    never("POST", "/api/desk/groups"),
    never("PUT", "/api/desk/groups/ungrouped/order"),
    never("DELETE", "/api/desk/groups/{id}"),
    never("PATCH", "/api/desk/groups/{id}"),
    never("DELETE", "/api/desk/groups/{id}/items/{*item}"),
    never("PUT", "/api/desk/groups/{id}/items/{*item}"),
    never("POST", "/api/desk/groups/{id}/move"),
    never("GET", "/api/desk/handled"),
    never("GET", "/api/desk/handovers/{id}"),
    never("GET", "/api/desk/history"),
    never("GET", "/api/desk/issues/relay"),
    never("POST", "/api/desk/issues/relay/{id}"),
    never("POST", "/api/desk/issues/served"),
    never("POST", "/api/desk/items/{id}/always"),
    never("POST", "/api/desk/items/{id}/answer"),
    never("POST", "/api/desk/items/{id}/done"),
    never("POST", "/api/desk/items/{id}/drop"),
    never("GET", "/api/desk/knows"),
    never("DELETE", "/api/desk/knows-links"),
    never("DELETE", "/api/desk/knows-links/{hub}"),
    never("DELETE", "/api/desk/knows-links/{hub}/{agent}"),
    never("PUT", "/api/desk/knows-links/{hub}/{agent}"),
    never("GET", "/api/desk/knows/{hub}/{agent}"),
    never("PUT", "/api/desk/knows/{hub}/{agent}"),
    never("PUT", "/api/desk/knows/{hub}/{agent}/hand"),
    never("POST", "/api/desk/knows/{hub}/{agent}/held"),
    never("GET", "/api/desk/knows/{hub}/{agent}/log"),
    never("GET", "/api/desk/knows/{hub}/{agent}/machines"),
    never("GET", "/api/desk/knows/{hub}/{agent}/requests"),
    never("PUT", "/api/desk/layout"),
    never("POST", "/api/desk/layout/import"),
    never("GET", "/api/desk/ledger"),
    never("GET", "/api/desk/library"),
    never("POST", "/api/desk/library/apps/{id}/act"),
    never("POST", "/api/desk/library/copy"),
    never("POST", "/api/desk/library/feeds/read"),
    never("POST", "/api/desk/library/undo/{action}"),
    never("DELETE", "/api/desk/library/{id}"),
    never("GET", "/api/desk/library/{id}"),
    never("POST", "/api/desk/library/{id}/allow"),
    never("POST", "/api/desk/library/{id}/publish"),
    never("GET", "/api/desk/machine-grants"),
    never("GET", "/api/desk/machines/{machine}/sessions/{id}/handoff"),
    never("POST", "/api/desk/machines/{machine}/sessions/{id}/handoff"),
    never("GET", "/api/desk/manager"),
    never("PATCH", "/api/desk/memory/groups/{id}"),
    never("GET", "/api/desk/memory/index"),
    never("POST", "/api/desk/memory/index/rebuild"),
    never("PATCH", "/api/desk/memory/items/{id}"),
    never("GET", "/api/desk/memory/keep"),
    never("POST", "/api/desk/memory/keep/{id}"),
    never("POST", "/api/desk/memory/kept"),
    never("GET", "/api/desk/memory/relay"),
    never("POST", "/api/desk/memory/relay/{id}"),
    never("GET", "/api/desk/memory/retain-preview"),
    never("GET", "/api/desk/memory/search"),
    never("POST", "/api/desk/memory/served"),
    never("GET", "/api/desk/memory/settings"),
    never("PATCH", "/api/desk/memory/settings"),
    never("POST", "/api/desk/moves"),
    never("POST", "/api/desk/moves/preview"),
    never("GET", "/api/desk/mutes"),
    never("PUT", "/api/desk/mutes"),
    never("GET", "/api/desk/needs-you/sources"),
    never("PUT", "/api/desk/needs-you/sources/{from}"),
    never("GET", "/api/desk/notices"),
    never("POST", "/api/desk/notices/clear"),
    never("POST", "/api/desk/notices/seen"),
    never("POST", "/api/desk/notices/state"),
    never("DELETE", "/api/desk/notices/{id}"),
    never("POST", "/api/desk/notices/{id}/act"),
    never("GET", "/api/desk/overview"),
    never("GET", "/api/desk/phones"),
    never("GET", "/api/desk/phones/relay"),
    never("PUT", "/api/desk/phones/relay"),
    never("GET", "/api/desk/phones/offers"),
    never("POST", "/api/desk/phones/offers"),
    never("GET", "/api/desk/phones/offers/{id}"),
    never("POST", "/api/desk/phones/offers/{id}/allow"),
    never("POST", "/api/desk/phones/offers/{id}/decline"),
    never("PUT", "/api/desk/phones/may-run"),
    never("DELETE", "/api/desk/phones/{id}"),
    never("PATCH", "/api/desk/phones/{id}"),
    never("GET", "/api/desk/plans"),
    never("GET", "/api/desk/plans/{id}"),
    never("PATCH", "/api/desk/plans/{id}"),
    never("POST", "/api/desk/plans/{id}/drop"),
    never("POST", "/api/desk/plans/{id}/end"),
    never("POST", "/api/desk/plans/{id}/group"),
    never("POST", "/api/desk/plans/{id}/pause"),
    never("POST", "/api/desk/plans/{id}/remove"),
    never("POST", "/api/desk/plans/{id}/resume"),
    never("GET", "/api/desk/preferences"),
    never("POST", "/api/desk/preferences"),
    never("PATCH", "/api/desk/preferences/{id}"),
    never("POST", "/api/desk/preferences/{id}/{to}"),
    never("POST", "/api/desk/presence"),
    never("GET", "/api/desk/promises"),
    never("POST", "/api/desk/promises/{id}/cancel"),
    never("GET", "/api/desk/providers"),
    never("DELETE", "/api/desk/providers/{id}"),
    never("POST", "/api/desk/providers/{id}/connect"),
    never("GET", "/api/desk/reads"),
    never("PUT", "/api/desk/reads"),
    never("POST", "/api/desk/reads/all"),
    never("GET", "/api/desk/repos"),
    never("POST", "/api/desk/repos/checkout"),
    never("POST", "/api/desk/restore"),
    never("POST", "/api/desk/restore/dismiss"),
    never("GET", "/api/desk/rooms"),
    never("POST", "/api/desk/rooms"),
    never("GET", "/api/desk/rooms/search"),
    never("DELETE", "/api/desk/rooms/{id}"),
    never("PATCH", "/api/desk/rooms/{id}"),
    never("GET", "/api/desk/rooms/{id}/messages"),
    never("POST", "/api/desk/rooms/{id}/messages"),
    never("GET", "/api/desk/rooms/{id}/messages/{message}"),
    never("POST", "/api/desk/rooms/{id}/messages/{message}/copy"),
    never("POST", "/api/desk/run"),
    never("POST", "/api/desk/sessions/clear"),
    never("GET", "/api/desk/sessions/hidden"),
    never("DELETE", "/api/desk/sessions/hidden/{engine}/{cli}"),
    never("DELETE", "/api/desk/sessions/{id}"),
    never("PATCH", "/api/desk/sessions/{id}"),
    never("POST", "/api/desk/sessions/{id}/account"),
    never("DELETE", "/api/desk/sessions/{id}/charge"),
    never("PATCH", "/api/desk/sessions/{id}/charge"),
    never("POST", "/api/desk/sessions/{id}/charge"),
    never("POST", "/api/desk/sessions/{id}/draft"),
    never("GET", "/api/desk/sessions/{id}/handoff"),
    never("POST", "/api/desk/sessions/{id}/handoff"),
    never("POST", "/api/desk/sessions/{id}/handoff/started"),
    never("DELETE", "/api/desk/sessions/{id}/memory"),
    never("GET", "/api/desk/sessions/{id}/memory"),
    never("PATCH", "/api/desk/sessions/{id}/memory"),
    never("POST", "/api/desk/sessions/{id}/memory/derive"),
    never("PUT", "/api/desk/sessions/{id}/name"),
    never("POST", "/api/desk/sessions/{id}/remove"),
    never("POST", "/api/desk/sessions/{id}/typing"),
    never("GET", "/api/desk/slack"),
    never("GET", "/api/desk/slack/bots"),
    never("GET", "/api/desk/slack/drafts/{id}"),
    never("POST", "/api/desk/slack/drafts/{id}/discard"),
    never("POST", "/api/desk/slack/drafts/{id}/restore"),
    never("POST", "/api/desk/slack/drafts/{id}/send"),
    never("GET", "/api/desk/slack/quotes/{id}"),
    never("GET", "/api/desk/slack/sending"),
    never("PUT", "/api/desk/slack/sending"),
    never("GET", "/api/desk/slack/workspaces/{team}/channels"),
    never("PUT", "/api/desk/slack/workspaces/{team}/reading"),
    never("GET", "/api/desk/spend"),
    never("GET", "/api/desk/state"),
    never("DELETE", "/api/desk/state/{*key}"),
    never("GET", "/api/desk/state/{*key}"),
    never("PUT", "/api/desk/state/{*key}"),
    never("GET", "/api/desk/suggestions"),
    never("POST", "/api/desk/suggestions/{id}/{answer}"),
    never("GET", "/api/desk/sync-hubs"),
    never("DELETE", "/api/desk/sync-hubs/{hub}"),
    never("PUT", "/api/desk/sync-hubs/{hub}"),
    never("PUT", "/api/desk/terminal/colors"),
    never("POST", "/api/desk/terminals"),
    never("DELETE", "/api/desk/terminals/{id}"),
    never("PATCH", "/api/desk/terminals/{id}"),
    never("GET", "/api/desk/terminals/{id}/programs"),
    never("POST", "/api/desk/terminals/{id}/reopen"),
    never("POST", "/api/desk/tickets"),
    never("GET", "/api/desk/tickets/search"),
    never("DELETE", "/api/desk/tickets/{id}"),
    never("GET", "/api/desk/tickets/{id}"),
    never("PATCH", "/api/desk/tickets/{id}"),
    never("POST", "/api/desk/tickets/{id}/assign"),
    never("GET", "/api/desk/tickets/{id}/comments"),
    never("POST", "/api/desk/tickets/{id}/comments"),
    never("POST", "/api/desk/tickets/{id}/files"),
    never("DELETE", "/api/desk/tickets/{id}/files/{file}"),
    never("GET", "/api/desk/tickets/{id}/files/{file}"),
    never("GET", "/api/desk/tickets/{id}/history"),
    never("POST", "/api/desk/tickets/{id}/left-filter"),
    never("POST", "/api/desk/tickets/{id}/move"),
    never("DELETE", "/api/desk/tickets/{id}/needs/{other}"),
    never("PUT", "/api/desk/tickets/{id}/needs/{other}"),
    never("POST", "/api/desk/tickets/{id}/read"),
    never("GET", "/api/desk/tickets/{id}/start-text"),
    never("POST", "/api/desk/tickets/{id}/take"),
    never("GET", "/api/desk/unread"),
    never("GET", "/api/desk/updates/{agent}"),
    never("POST", "/api/desk/updates/{agent}/roundup"),
    never("GET", "/api/desk/usage"),
    never("POST", "/api/desk/usage/check"),
    never("GET", "/api/desk/usage/work"),
    never("POST", "/api/desk/voice/keys/{provider}"),
    never("POST", "/api/desk/voice/speak"),
    never("GET", "/ws/desk-boss"),
    never("GET", "/ws/desk/chrome"),
];

/// Whether a phone may ask for `method path`: as the route the router would
/// give it to is marked, and never when that is none, or `path` could be
/// read as another.
pub fn may(method: &Method, path: &str) -> May {
    may_by(ROUTES, method, path)
}

/// [`may`], by `routes`.
fn may_by(routes: &[Route], method: &Method, path: &str) -> May {
    let Some(segments) = segments(path) else {
        return May::Never;
    };
    // The router takes the path to its most exact route first, whichever
    // methods that has.
    let Some(pattern) = routes
        .iter()
        .map(|r| r.pattern)
        .filter(|p| matches(p, &segments))
        .max_by_key(|p| parts(p).collect::<Vec<_>>())
    else {
        return May::Never;
    };
    routes
        .iter()
        .find(|r| r.pattern == pattern && r.method == method.as_str())
        .map_or(May::Never, |r| r.may)
}

/// The characters a path segment may carry as written: what
/// `encodeURIComponent` leaves, and `%`-escapes.
fn segment_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-._~!*'()%".contains(c)
}

/// `path`'s segments, when it is an absolute path whose every segment is
/// non-empty and written with safe characters and well-formed escapes.
/// Decoded, none holds a slash of either kind or a control character, or is
/// a `.` or `..` step, whatever reads it as a path later.
fn segments(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    parts
        .iter()
        .all(|p| {
            !p.is_empty()
                && p.chars().all(segment_char)
                && decoded(p).is_some_and(|d| {
                    d != "."
                        && d != ".."
                        && !d.chars().any(|c| matches!(c, '/' | '\\') || c.is_control())
                })
        })
        .then_some(parts)
}

/// `segment` with its escapes read; none when one is malformed or it isn't
/// UTF-8.
fn decoded(segment: &str) -> Option<String> {
    let mut pieces = segment.split('%');
    let mut bytes = pieces.next()?.as_bytes().to_vec();
    for piece in pieces {
        let hex = piece
            .get(..2)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
        bytes.push(u8::from_str_radix(hex, 16).ok()?);
        bytes.extend_from_slice(&piece.as_bytes()[2..]);
    }
    String::from_utf8(bytes).ok()
}

fn parts(pattern: &'static str) -> impl Iterator<Item = Part> {
    pattern[1..].split('/').map(|p| match p {
        p if p.starts_with("{*") => Part::Tail,
        p if p.starts_with('{') => Part::One,
        lit => Part::Lit(lit),
    })
}

fn matches(pattern: &'static str, segments: &[&str]) -> bool {
    let mut left = segments.iter();
    for part in parts(pattern) {
        match (part, left.next()) {
            (_, None) => return false,
            (Part::Tail, Some(_)) => return true,
            (Part::One, Some(_)) => {}
            (Part::Lit(lit), Some(s)) if lit == *s => {}
            (Part::Lit(_), Some(_)) => return false,
        }
    }
    left.next().is_none()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    use regex::Regex;

    use super::*;

    /// The sockets a phone may open. What each takes from one is said by the
    /// `needs` of the frames it reads (`workforce_desk::phone::Needs`):
    /// `Control` and `TYPED` for a terminal, `LinkRequest` for the hub link;
    /// the events take nothing, a DM listened to only a ping, and a call's
    /// sound needs nothing.
    const SOCKETS: [&str; 6] = [
        "/api/desk/dm/{agent}/listen",
        "/api/desk/events",
        "/api/desk/sessions/{id}/pty",
        "/api/desk/terminals/{id}/pty",
        "/api/desk/voice/relay",
        "/ws/desk",
    ];

    /// A route as the source declares it.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct Declared {
        method: String,
        path: String,
        /// The function that answers it, as it is named there.
        handler: String,
        file: PathBuf,
    }

    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() && name != "tests" {
                sources(&path, found);
            } else if name.ends_with(".rs") && !name.ends_with("tests.rs") && name != "testing.rs" {
                found.push(path);
            }
        }
    }

    /// `file` without its test module, which this tree keeps last.
    fn shipped(file: &Path) -> String {
        let text = std::fs::read_to_string(file).unwrap();
        let tests = Regex::new(r"(?m)^#\[cfg\(test\)\]\n(pub(\(\w+\))? )?mod \w+ \{").unwrap();
        match tests.find(&text) {
            Some(at) => text[..at.start()].to_string(),
            None => text,
        }
    }

    /// The source up to the bracket that closes the one already open.
    fn enclosed(text: &str) -> &str {
        let mut depth = 1;
        let end = text.char_indices().find(|(_, c)| {
            depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            depth == 0
        });
        end.map_or(text, |(at, _)| &text[..at])
    }

    /// Where routes a phone could be asked for are declared: this crate and
    /// Desk's.
    fn crates() -> [PathBuf; 2] {
        let hub = Path::new(env!("CARGO_MANIFEST_DIR"));
        [hub.join("src"), hub.join("../desk/src")]
    }

    /// Each shipped file of [`crates`], and what it says.
    fn shipped_files() -> Vec<(PathBuf, String)> {
        let mut files = Vec::new();
        crates().iter().for_each(|dir| sources(dir, &mut files));
        files
            .into_iter()
            .map(|f| {
                let text = shipped(&f);
                (f, text)
            })
            .collect()
    }

    /// Each string constant these files name: where, its name and its value.
    fn constants(files: &[(PathBuf, String)]) -> Vec<(&Path, String, String)> {
        let constant =
            Regex::new(r#"\b(?:const|static) (\w+): &(?:'static )?str\s*=\s*"([^"]*)""#).unwrap();
        files
            .iter()
            .flat_map(|(file, text)| {
                constant
                    .captures_iter(text)
                    .map(|c| (file.as_path(), c[1].to_string(), c[2].to_string()))
            })
            .collect()
    }

    /// Whether routes at `path`, or under it, are Desk's.
    fn desks(path: &str) -> bool {
        path == "/api/desk" || path.starts_with("/api/desk/") || path.starts_with("/ws/desk")
    }

    /// Every route of Desk's, and every one the phones' own router adds.
    fn declared(files: &[(PathBuf, String)]) -> BTreeSet<Declared> {
        let route = Regex::new(r"\.(route|route_service|nest|nest_service)\(\s*").unwrap();
        let literal = Regex::new(r#"^"([^"]+)"\s*,"#).unwrap();
        let named = Regex::new(r"^(?:\w+::)*([A-Z][A-Z0-9_]*)\s*,").unwrap();
        let constants = constants(files);
        // Its own file's, before another's of the same name.
        let valued = |file: &Path, name: &str| -> BTreeSet<String> {
            let of = |own: bool| -> BTreeSet<String> {
                constants
                    .iter()
                    .filter(|(at, named, _)| named == name && (!own || *at == file))
                    .map(|(_, _, value)| value.clone())
                    .collect()
            };
            Some(of(true))
                .filter(|own| !own.is_empty())
                .unwrap_or_else(|| of(false))
        };
        let method =
            Regex::new(r"\b(get|post|put|patch|delete|any|on|head|options)\(\s*([\w:]+)").unwrap();
        let mut found = BTreeSet::new();
        for (file, text) in files {
            let phones = file.parent().unwrap().ends_with("desk_phones");
            for at in route.captures_iter(text) {
                let (whole, how) = (at.get(0).unwrap(), &at[1]);
                let args = enclosed(&text[whole.end()..]);
                let paths: BTreeSet<String> = match (literal.captures(args), named.captures(args)) {
                    (Some(c), _) => BTreeSet::from([c[1].to_string()]),
                    (None, Some(c)) => valued(file, &c[1]),
                    (None, None) => BTreeSet::new(),
                };
                let unread = paths.is_empty()
                    && (phones || args.contains("/api/desk") || args.contains("/ws/desk"));
                let whole_tree = how != "route" && (phones || paths.iter().any(|p| desks(p)));
                assert!(
                    !unread && !whole_tree,
                    "{}: add this to its router with .route(\"/api/desk/...\", get(...)) and its \
                     path as a plain string, so this test can check whether a phone may ask for \
                     it: .{how}({args})",
                    file.display()
                );
                let Some(path) = paths.into_iter().find(|p| phones || desks(p)) else {
                    continue;
                };
                let methods: Vec<_> = method.captures_iter(args).collect();
                assert!(
                    !methods.is_empty(),
                    "{}: this test can't read which methods {path} answers: write them as \
                     get(...), post(...), put(...), patch(...) or delete(...)",
                    file.display()
                );
                for m in methods {
                    assert!(
                        !matches!(&m[1], "any" | "on"),
                        "{}: {path} answers with {}(...): name each method, so each can be \
                         marked for phones",
                        file.display(),
                        &m[1]
                    );
                    found.insert(Declared {
                        method: m[1].to_uppercase(),
                        path: path.clone(),
                        handler: m[2].to_string(),
                        file: file.clone(),
                    });
                }
            }
        }
        found
    }

    #[test]
    fn every_route_of_desks_says_whether_a_phone_may_ask_for_it() {
        let declared = declared(&shipped_files());
        let marked: BTreeSet<(&str, &str)> = ROUTES.iter().map(|r| (r.method, r.pattern)).collect();
        assert_eq!(marked.len(), ROUTES.len(), "a route is marked twice");
        for (method, path) in [
            ("GET", "/api/desk/sessions"),
            ("POST", "/api/desk/needs/decide"),
            ("PATCH", "/api/desk/phones/{id}"),
            ("GET", "/ws/desk"),
            ("GET", "/api/agents"),
        ] {
            assert!(
                declared
                    .iter()
                    .any(|d| d.method == method && d.path == path),
                "this test no longer finds {method} {path} in the source, so it would miss \
                 others: mend how it reads routes"
            );
        }

        let new: Vec<String> = declared
            .iter()
            .filter(|d| !marked.contains(&(d.method.as_str(), d.path.as_str())))
            .map(|d| {
                format!(
                    "    never(\"{}\", \"{}\"), // in {}",
                    d.method,
                    d.path,
                    d.file.display()
                )
            })
            .collect();
        assert!(
            new.is_empty(),
            "\n\nThese routes don't say whether a paired phone may ask for them. Until they do, a \
             phone is refused them.\nAdd each line below to ROUTES in \
             crates/hub/src/desk_phones/routes.rs. `never` is right unless the phone app needs the \
             route; otherwise use `always`, or `may_run` when it starts, resumes or closes work or \
             types in a terminal.\n\n{}\n",
            new.join("\n")
        );

        let gone: Vec<String> = marked
            .iter()
            .filter(|(m, p)| !declared.iter().any(|d| d.method == *m && d.path == *p))
            .map(|(m, p)| format!("    {m} {p}"))
            .collect();
        assert!(
            gone.is_empty(),
            "\n\nThese are marked in ROUTES in crates/hub/src/desk_phones/routes.rs, but no route \
             is declared so any more: remove them, or mark them as they are now.\n\n{}\n",
            gone.join("\n")
        );
    }

    #[test]
    fn every_socket_a_phone_may_open_says_what_it_may_send() {
        let files = shipped_files();
        let handler = Regex::new(r"async fn (\w+)(?:<[^>]*>)?\(").unwrap();
        let sockets: BTreeMap<String, BTreeSet<&Path>> = files
            .iter()
            .flat_map(|(file, text)| {
                handler.captures_iter(text).filter_map(move |c| {
                    enclosed(&text[c.get(0).unwrap().end()..])
                        .contains("WebSocketUpgrade")
                        .then(|| (c[1].to_string(), file.as_path()))
                })
            })
            .fold(BTreeMap::new(), |mut all, (name, file)| {
                all.entry(name).or_default().insert(file);
                all
            });
        let opened: BTreeSet<String> = declared(&files)
            .into_iter()
            .filter(|d| {
                let (qualified, name) = match d.handler.rsplit_once("::") {
                    Some((_, name)) => (true, name),
                    None => (false, d.handler.as_str()),
                };
                sockets
                    .get(name)
                    .is_some_and(|at| qualified || at.contains(d.file.as_path()))
            })
            .filter(|d| {
                ROUTES
                    .iter()
                    .any(|r| r.pattern == d.path && r.method == d.method && r.may != May::Never)
            })
            .map(|d| d.path)
            .collect();
        assert_eq!(
            opened,
            BTreeSet::from(SOCKETS.map(str::to_string)),
            "a phone may now open another socket (left), or no longer one of SOCKETS in \
             crates/hub/src/desk_phones/routes.rs (right). Where a new one's frames are read, \
             say what a phone needs to send each, as `Control::needs` in crates/desk/src/api.rs \
             does, and drop those it lacks; then add it to SOCKETS"
        );
    }

    #[test]
    fn a_route_is_found_however_its_path_is_written() {
        let file = |text: &str| vec![(PathBuf::from("src/x.rs"), text.to_string())];
        let paths = |text: &str| -> Vec<String> {
            declared(&file(text)).into_iter().map(|d| d.path).collect()
        };
        assert_eq!(
            paths(".route(\n  \"/api/desk/a\",\n get(a))"),
            ["/api/desk/a"]
        );
        assert_eq!(
            paths("const A: &str = \"/api/desk/a\";\n.route(own::A, get(a))"),
            ["/api/desk/a"]
        );
        assert!(paths(".nest(\"/api/games\", games)").is_empty());
        for refused in [
            ".nest(\"/api/desk\", more)",
            ".nest_service(\"/api/desk/files\", files)",
            ".route_service(\"/ws/desk/x\", x)",
            ".route(&format!(\"/api/desk/{x}\"), get(a))",
        ] {
            assert!(
                std::panic::catch_unwind(|| paths(refused)).is_err(),
                "{refused}"
            );
        }
    }

    /// A path the route `pattern` alone would be given.
    fn asked(pattern: &str) -> String {
        pattern
            .split('/')
            .map(|p| match p {
                p if p.starts_with("{*") => "one/two",
                p if p.starts_with('{') => "0b7e",
                p => p,
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// A hub that knows no stop of one message refuses it, rather than read
    /// it as the stop of whatever runs.
    #[test]
    fn a_stop_of_one_message_is_refused_where_it_isnt_listed() {
        let stop = "/api/desk/dm/scout/stop";
        let one = format!("{stop}/8c1f2f0e-5a57-4d0b-9f0e-0c6b0d0f5a11");
        let without: Vec<Route> = ROUTES
            .iter()
            .copied()
            .filter(|r| r.pattern != "/api/desk/dm/{agent}/stop/{message}")
            .collect();
        assert_eq!(without.len() + 1, ROUTES.len());
        assert_eq!(may(&Method::POST, &one), May::Always);
        assert_eq!(may_by(&without, &Method::POST, &one), May::Never);
        assert_eq!(may_by(&without, &Method::POST, stop), May::Always);
    }

    #[test]
    fn each_route_is_matched_as_the_router_matches_it() {
        for r in ROUTES {
            let method = Method::from_bytes(r.method.as_bytes()).unwrap();
            assert_eq!(
                may(&method, &asked(r.pattern)),
                r.may,
                "{} {}",
                r.method,
                r.pattern
            );
        }
        // The router gives this to `/sessions/closed`, which has no PATCH.
        assert_eq!(may(&Method::GET, "/api/desk/sessions/closed"), May::Always);
        assert_eq!(may(&Method::PATCH, "/api/desk/sessions/closed"), May::Never);
    }

    #[test]
    fn what_isnt_marked_or_could_be_read_as_another_path_is_refused() {
        for path in [
            "",
            "/",
            "api/desk/sessions",
            "/api/desk",
            "/api/desk/sessions/",
            "//api/desk/sessions",
            "/api//desk/sessions",
            "/api/desk/sessions//line",
            "/api/desk/./sessions",
            "/api/desk/memory/../sessions",
            "/api/desk/%2e%2e/sessions",
            "/api/desk/%2E/sessions",
            "/api/desk/%73essions",
            "/api/desk%2Fsessions",
            "/api/desk/sessions/a%2Fb/line",
            "/api/desk/sessions/a%5Cb/line",
            "/api/desk/sessions/a%00/line",
            "/api/desk/sessions/a%0a/line",
            "/api/desk/sessions/%/line",
            "/api/desk/sessions/%2/line",
            "/api/desk/sessions/%zz/line",
            "/api/desk/sessions/%+1/line",
            "/api/desk/sessions/%ff/line",
            "/api/desk/sessions/a;b/line",
            "/api/desk/sessions/é/line",
            "/API/desk/sessions",
            "/api/desk/sessions-all",
            "/api/desk/sessionsx",
            "/api/config",
            "/api/chat",
            "/ws",
            "/ws/desk-boss",
            "/ws/desk/chrome",
            "/hook/a/b",
            "/mcp/a/b",
        ] {
            assert_eq!(may(&Method::GET, path), May::Never, "{path:?}");
        }
        assert_eq!(
            may(&Method::GET, "/api/desk/sessions/a%20b/line"),
            May::Always
        );
        for method in [Method::HEAD, Method::OPTIONS, Method::PUT, Method::TRACE] {
            assert_eq!(may(&method, "/api/desk/sessions"), May::Never, "{method}");
        }
    }

    /// Accounts, keys, budgets, machines, memory and phones are never a
    /// phone's, whatever it may run.
    #[test]
    fn desks_own_controls_are_never_a_phones() {
        let never = [
            "accounts",
            "providers",
            "budgets",
            "breaker",
            "breakers",
            "machines",
            "memory",
            "grants",
            "bosses",
            "boss-links",
            "connections",
            "computer",
            "browser",
            "state",
            "run",
            "phones",
            "moves",
            "knows",
            "preferences",
            "directives",
            "allows",
            "agent-grants",
            "library",
            "slack",
            "calendars",
            "plans",
            "boards",
        ];
        for r in ROUTES {
            let family = r.pattern.trim_start_matches("/api/desk/").split('/').next();
            if family.is_some_and(|f| never.contains(&f)) {
                assert_eq!(r.may, May::Never, "{} {}", r.method, r.pattern);
            }
        }
    }

    /// A phone is let in there as it was last read, which nothing that runs,
    /// changes or shows something may go by.
    #[test]
    fn nothing_but_a_sentence_goes_by_the_last_reading() {
        let hears: Vec<_> = ROUTES
            .iter()
            .filter(|r| r.may == May::Hears)
            .map(|r| (r.method, r.pattern))
            .collect();
        assert_eq!(hears, [("POST", "/api/desk/voices/say")]);
    }
}
