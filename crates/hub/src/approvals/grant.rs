//! A person letting a WASM skill call the platform tools it declares, with
//! one Allow (DW-1057). The ask is a routed approval of that person alone,
//! raised by an agent's `wasm_skill.ask_grant` or by the person's own Allow
//! on a feed waiting for it, and asked where its other approvals are: a card
//! in the conversation, the Floor, and an item of their Needs you list.
//!
//! - What the card shows is the hub's, read from the installed skill when it
//!   is asked: its declared tools, whether each only reads, the hosts it may
//!   reach and who can use it. Only the skill's name comes from the agent.
//! - Allow does exactly what `cmd: skill grant <skill> tools` does, as the
//!   person deciding it ([`Surface::Approval`]); an admin's Allow for
//!   everyone what `… tools shared` does. Both only while the skill's
//!   consent contract is still the one the card showed.
//! - The grant is made before the decision is claimed, so a decision recorded
//!   as allowed always granted; one that couldn't grant records nothing.
//! - No run resumes from it, nothing trusts it for the day, and Slack never
//!   carries it.

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::PendingApprovalCore;
use workforce_agent::tools::view::{ActionWords, ApprovalView, FieldKind, Undo, ViewField};
use workforce_common::channels::desk::DeskScope;
use workforce_core::policy::PermissionChoice;

use super::decide::DecideError;
use super::place::Place;
use super::store::{PendingApproval, PendingApprovalStore};
use crate::serve::AgentService;
use crate::skill_consent::{Consent, Refusal, Surface, ToolsAsk};

/// The name a grant ask is kept under: no tool's, so no call an agent makes,
/// held for approval, is ever taken for one.
pub const TOOL: &str = "approvals.skill_grant";

/// How long a grant ask stays answerable.
const LIVES: TimeDelta = TimeDelta::days(7);

/// The answers a grant ask offers.
pub const ALLOW: &str = "Allow";
pub const NO: &str = "No";
pub const EVERYONE: &str = "Allow for everyone";

/// One declared tool, as the card says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedTool {
    pub tool: String,
    pub does: String,
    pub reads: bool,
}

/// What a grant ask asks, as the hub read it from the installed skill: kept
/// as the routed approval's input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub skill: String,
    pub contract: String,
    pub description: String,
    pub tools: Vec<AskedTool>,
    pub hosts: Vec<String>,
    pub reach: String,
}

impl Ask {
    /// `asked` in the card's terms, `reads` saying whether a tool only reads.
    pub fn of(asked: &ToolsAsk, reads: impl Fn(&str) -> bool) -> Self {
        Self {
            skill: asked.skill.clone(),
            contract: asked.contract.clone(),
            description: asked.description.clone(),
            tools: asked
                .permissions
                .iter()
                .map(|p| AskedTool {
                    tool: p.tool.clone(),
                    does: p.description.clone(),
                    reads: reads(&p.tool),
                })
                .collect(),
            hosts: asked.hosts.clone(),
            reach: asked.reach.clone(),
        }
    }

    /// The ask `row` keeps, when it is a grant ask.
    pub fn of_row(row: &PendingApproval) -> Option<Self> {
        (row.tool_name == TOOL)
            .then(|| serde_json::from_value(row.tool_input.clone()).ok())
            .flatten()
    }

    /// Whether everything it may do only reads.
    pub fn reads_only(&self) -> bool {
        self.hosts.is_empty() && self.tools.iter().all(|t| t.reads)
    }

    /// Its question, as `agent` made the skill: "Desk made a helper,
    /// pr-board, that reads pull requests from GitHub. Allow it?"
    pub fn question(&self, agent: &str) -> String {
        match that_clause(&self.description) {
            Some(that) => format!(
                "{agent} made a helper, {}, that {that}. Allow it?",
                self.skill
            ),
            None => format!("{agent} made a helper, {}. Allow it?", self.skill),
        }
    }

    /// Its question in one sentence, as a list of asks heads it: "Allow
    /// Desk's helper pr-board to use its tools?"
    pub fn headline(&self, agent: &str) -> String {
        format!("Allow {agent}’s helper {} to use its tools?", self.skill)
    }

    /// What it may do and who can use it, a line each.
    pub fn lines(&self) -> Vec<String> {
        let tools = self.tools.iter().map(|t| {
            let does = t.does.trim().trim_end_matches('.');
            let how = match t.reads {
                true => "only reads",
                false => "can change things",
            };
            match does.is_empty() {
                true => format!("• {} ({how})", t.tool),
                false => format!("• {} — {does} ({how})", t.tool),
            }
        });
        let reach = match self.hosts.is_empty() {
            true => None,
            false => Some(format!("It can also reach {}.", self.hosts.join(", "))),
        };
        std::iter::once("It may use:".to_string())
            .chain(tools)
            .chain(std::iter::once(
                match self.reads_only() {
                    true => "It only reads.",
                    false => "It can change things.",
                }
                .to_string(),
            ))
            .chain(reach)
            .chain(std::iter::once(format!("Who can use it: {}.", self.reach)))
            .collect()
    }

    /// The card's view of it.
    pub fn view(&self) -> ApprovalView {
        ApprovalView {
            action: ActionWords::new(
                format!("let the helper {} use its tools", self.skill),
                "let {n} helpers use their tools",
                "",
            ),
            connection: None,
            fields: vec![
                ViewField::new("Helper", &self.skill, FieldKind::Mono),
                ViewField::new(
                    "Tools",
                    &self
                        .tools
                        .iter()
                        .map(|t| t.tool.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    FieldKind::Full,
                ),
                ViewField::new(
                    "Only reads",
                    match self.reads_only() {
                        true => "Yes",
                        false => "No",
                    },
                    FieldKind::Tag,
                ),
                ViewField::new("Who can use it", &self.reach, FieldKind::Text),
            ],
            undo: Undo::Undoable,
        }
    }
}

/// `description` as the rest of "a helper that …": its first letter lower
/// unless its first word is a name with capitals of its own ("GitHub",
/// "PRs"), its last full stop gone.
fn that_clause(description: &str) -> Option<String> {
    let said = description.trim().trim_end_matches('.').trim();
    let mut chars = said.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let named = rest
        .split(char::is_whitespace)
        .next()
        .is_some_and(|word| word.chars().any(char::is_uppercase));
    Some(match named {
        true => said.to_string(),
        false => format!("{}{rest}", first.to_lowercase()),
    })
}

/// How a grant ask was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Raised {
    /// Asked, or already waiting on them, as this request.
    Asked(String),
    /// The skill may already call its tools for them.
    Held,
}

/// Where a grant ask is asked.
pub enum Asking<'a> {
    /// Where the turn running now, answering to `desk`, asks its approvals.
    Turn(Option<&'a DeskScope>),
    /// On the Floor and in Needs you alone: the person is answering it now.
    Floor,
}

/// The pending grant ask of `person` for `skill` under `contract`, if one
/// waits on them.
fn waiting(
    store: &dyn PendingApprovalStore,
    person: &str,
    skill: &str,
    contract: &str,
) -> eyre::Result<Option<PendingApproval>> {
    Ok(store
        .pending_for(person, Utc::now())?
        .into_iter()
        .find(|row| {
            Ask::of_row(row).is_some_and(|ask| ask.skill == skill && ask.contract == contract)
        }))
}

/// Asks `person` whether `skill` may call the tools it declares, as `svc`'s
/// agent, `asking` where: none when it already may, the request waiting on
/// them when one does for the same contract, else a new one.
pub async fn raise(
    svc: &Arc<AgentService>,
    person: &str,
    skill: &str,
    asking: Asking<'_>,
) -> Result<Raised, Refusal> {
    let store =
        svc.pending_approval_store.read().clone().ok_or_else(|| {
            Refusal::Denied("This hub keeps no approvals, so it can't ask.".into())
        })?;
    let asked = Consent::for_service(svc, person, Surface::Approval).tools_ask(skill)?;
    if asked.standing.held() {
        return Ok(Raised::Held);
    }
    let unkept = |e: eyre::Report| Refusal::Denied(format!("The ask couldn't be kept: {e:#}"));
    if let Some(row) = waiting(store.as_ref(), person, skill, &asked.contract).map_err(unkept)? {
        return Ok(Raised::Asked(row.request_id));
    }
    let ask = Ask::of(&asked, |tool| {
        crate::library::feed::reads_only(
            &svc.tools,
            &crate::library::feed::installed_skill,
            tool,
            &json!({}),
        )
    });
    let agent = crate::desk_crew::name_of(svc);
    let core = PendingApprovalCore {
        request_id: Uuid::new_v4().to_string(),
        agent_id: svc.agent_id.as_str().to_string(),
        session_key: String::new(),
        channel_id: String::new(),
        requester_user_id: person.to_string(),
        tool_name: TOOL.to_string(),
        tool_input: serde_json::to_value(&ask).map_err(|e| Refusal::Denied(e.to_string()))?,
        reason: std::iter::once(ask.question(&agent))
            .chain(ask.lines())
            .collect::<Vec<_>>()
            .join("\n"),
        allow_self_approval: true,
        approver_user_ids: vec![person.to_string()],
        ttl: LIVES.to_std().unwrap_or_default(),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
    };
    store
        .insert_core(&core, None, None, Utc::now() + LIVES)
        .map_err(unkept)?;
    let row = store
        .get(&core.request_id)
        .map_err(unkept)?
        .ok_or_else(|| Refusal::Denied("The ask couldn't be kept.".into()))?;
    let place = match asking {
        Asking::Turn(desk) => super::place::placed(svc, &row, person, desk).await,
        Asking::Floor => Place::Floor,
    };
    super::card::ask(svc, &store, &row, Some(person), place).await;
    #[cfg(feature = "postgres")]
    if let Some((crew, _)) = crate::desk_crew::for_agent(svc) {
        crew.grant_asked(svc, person, &row, &ask, asked.everyone)
            .await;
    }
    Ok(Raised::Asked(row.request_id))
}

/// Whether the person's `choice` grants, and for everyone: none for No.
fn granting(choice: PermissionChoice) -> Result<Option<bool>, DecideError> {
    match choice {
        PermissionChoice::AllowOnce => Ok(Some(false)),
        PermissionChoice::AllowAlways => Ok(Some(true)),
        PermissionChoice::DenyOnce => Ok(None),
        _ => Err(DecideError::NotOffered("That isn't one of its answers.")),
    }
}

/// The grant `person`'s `choice` on `row`, a grant ask they approve, makes,
/// before anything is recorded: none for No; refused when it isn't one of
/// its answers, isn't theirs to give, or the skill changed since it was
/// asked.
pub(crate) fn grant(
    svc: &Arc<AgentService>,
    row: &PendingApproval,
    person: &str,
    choice: PermissionChoice,
) -> Result<(), DecideError> {
    let Some(shared) = granting(choice)? else {
        return Ok(());
    };
    let ask = Ask::of_row(row)
        .ok_or_else(|| DecideError::Failed(eyre::eyre!("a grant ask without its skill")))?;
    Consent::for_service(svc, person, Surface::Approval)
        .grant_tools_pinned(&ask.skill, shared, &ask.contract)
        .map(drop)
        .map_err(|refusal| match refusal {
            Refusal::AdminOnly(_) => {
                DecideError::NotOffered("Only an admin can allow it for everyone.")
            }
            Refusal::Changed(_) => DecideError::NotOffered(
                "The helper changed since you were asked, so it has to ask again.",
            ),
            Refusal::NoStore | Refusal::VaultUnavailable => {
                DecideError::Failed(eyre::eyre!("{refusal}"))
            }
            refusal => {
                tracing::info!(request = %row.request_id, skill = %ask.skill, %refusal, "a grant ask's Allow granted nothing");
                DecideError::NotOffered("This helper can't be allowed for you now.")
            }
        })
}

/// The answers `person` is offered on a grant ask, as the card shows them.
pub(crate) fn offered(svc: &AgentService, person: &str) -> Value {
    json!({ "everyone": crate::authz::is_admin(svc, person) })
}

/// What follows `row`, a grant ask, decided `choice` or run out (none): its
/// Needs you item closes, saying which. The grant itself wakes the feeds
/// that waited for it ([`Consent::grant_tools_pinned`]).
pub(crate) async fn settled(
    svc: &Arc<AgentService>,
    row: &PendingApproval,
    choice: Option<PermissionChoice>,
) {
    #[cfg(feature = "postgres")]
    if let Some((crew, _)) = crate::desk_crew::for_agent(svc) {
        crew.grant_settled(&row.request_id, choice.is_some(), settled_why(choice))
            .await;
    }
    #[cfg(not(feature = "postgres"))]
    let _ = (svc, row, choice);
}

/// What came of a grant ask, as its Needs you item says it closed.
#[cfg(feature = "postgres")]
fn settled_why(choice: Option<PermissionChoice>) -> &'static str {
    match choice.map(granting) {
        Some(Ok(Some(true))) => "Allowed for everyone.",
        Some(Ok(Some(false))) => "Allowed.",
        Some(_) => "Not allowed.",
        None => "Nobody answered it in time.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_consent::{GrantStatus, GrantedPermission, ToolsStatus};

    fn asked() -> ToolsAsk {
        ToolsAsk {
            skill: "pr-board".into(),
            description: "Reads pull requests from GitHub.".into(),
            contract: "c1".into(),
            permissions: vec![
                GrantedPermission {
                    tool: "github.pulls_list".into(),
                    description: "List open pull requests.".into(),
                    allowed_hosts: vec![],
                },
                GrantedPermission {
                    tool: "github.pull_get".into(),
                    description: String::new(),
                    allowed_hosts: vec![],
                },
            ],
            hosts: vec![],
            standing: ToolsStatus {
                declared: 2,
                own: GrantStatus::Missing,
                shared: GrantStatus::Missing,
            },
            reach: "yours, visible to private".into(),
            everyone: false,
        }
    }

    #[test]
    fn the_card_says_what_the_helper_may_do_in_words() {
        let ask = Ask::of(&asked(), |_| true);
        assert_eq!(
            ask.question("Desk"),
            "Desk made a helper, pr-board, that reads pull requests from GitHub. Allow it?"
        );
        assert_eq!(
            ask.lines(),
            [
                "It may use:",
                "• github.pulls_list — List open pull requests (only reads)",
                "• github.pull_get (only reads)",
                "It only reads.",
                "Who can use it: yours, visible to private.",
            ]
        );
        assert_eq!(
            ask.view().action.sentence(1),
            "let the helper pr-board use its tools"
        );
        assert_eq!(
            ask.headline("Desk"),
            "Allow Desk’s helper pr-board to use its tools?"
        );
    }

    #[test]
    fn a_tool_that_writes_or_a_host_it_reaches_is_said() {
        let writes = Ask::of(&asked(), |tool| tool != "github.pull_get");
        assert!(!writes.reads_only());
        assert!(writes
            .lines()
            .contains(&"• github.pull_get (can change things)".to_string()));
        let reaches = Ask {
            hosts: vec!["api.github.com".into()],
            ..Ask::of(&asked(), |_| true)
        };
        assert!(!reaches.reads_only());
        assert!(reaches
            .lines()
            .contains(&"It can also reach api.github.com.".to_string()));
    }

    #[test]
    fn a_description_reads_on_from_that() {
        assert_eq!(that_clause("Reads PRs."), Some("reads PRs".into()));
        assert_eq!(that_clause("GitHub pulls"), Some("GitHub pulls".into()));
        assert_eq!(that_clause("PRs to review"), Some("PRs to review".into()));
        assert_eq!(that_clause("A board of PRs"), Some("a board of PRs".into()));
        assert_eq!(that_clause("  "), None);
        let none = Ask {
            description: String::new(),
            ..Ask::of(&asked(), |_| true)
        };
        assert_eq!(
            none.question("Desk"),
            "Desk made a helper, pr-board. Allow it?"
        );
    }

    #[test]
    fn only_allow_no_and_allow_for_everyone_are_its_answers() {
        assert_eq!(granting(PermissionChoice::AllowOnce).unwrap(), Some(false));
        assert_eq!(granting(PermissionChoice::AllowAlways).unwrap(), Some(true));
        assert_eq!(granting(PermissionChoice::DenyOnce).unwrap(), None);
        for other in [
            PermissionChoice::DenyAlways,
            PermissionChoice::AllowSession,
            PermissionChoice::AllowInFolder,
        ] {
            assert!(matches!(granting(other), Err(DecideError::NotOffered(_))));
        }
    }

    #[test]
    fn a_row_is_a_grant_ask_only_under_its_tool() {
        let ask = Ask::of(&asked(), |_| true);
        let mut row = super::super::store::pending_fixture("r1");
        row.tool_input = serde_json::to_value(&ask).unwrap();
        assert_eq!(Ask::of_row(&row), None);
        row.tool_name = TOOL.into();
        assert_eq!(Ask::of_row(&row), Some(ask));
    }
}
