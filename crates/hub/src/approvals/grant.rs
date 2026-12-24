//! A person letting a WASM skill call the platform tools it declares, with
//! one Allow (DW-1057). The ask is a routed approval of that person alone,
//! raised by an agent's `wasm_skill.ask_grant` or by the person's own Allow
//! on a feed waiting for it, and asked where its other approvals are: a card
//! in the conversation, its item in their Needs you list offering the same
//! answers, and the Floor. One raised by their Allow in the Library is
//! answered there and then, so it has no card and no item.
//!
//! - What the card shows is the hub's, read from the installed skill when it
//!   is asked: its declared tools, whether each only reads whatever it is
//!   asked, the hosts it may reach and who can use it. Only the skill's name
//!   comes from the agent.
//! - Allow does exactly what `cmd: skill grant <skill> tools` does, as the
//!   person deciding it ([`Surface::Approval`]); an admin's Allow for
//!   everyone what `… tools shared` does. Both only while what the card
//!   says is still what the hub reads of the skill, so a held call kept
//!   under the same name, or a skill changed since, grants nothing.
//! - Every refusal is checked before the decision is claimed and the grant
//!   is made only by the decision that won it, so the first decision wins
//!   across replicas and a decided or lapsed ask never grants. A grant that
//!   fails after winning (its vault unreachable, the skill changed in that
//!   instant) grants nothing and says so; the agent asks again.
//! - A newer ask for the same skill lapses the ones it replaces.
//! - No run resumes from it, nothing trusts it for the day, and Slack never
//!   carries it.
//! - A skill that reads the person's bank (DW-1084) is allowed only on its
//!   card in their Desk, ticking the accounts it may read
//!   ([`super::bank`]): every other answer but No refuses, and it is never
//!   allowed for everyone.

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
use super::store::{ApprovalOutcome, PendingApproval, PendingApprovalStore};
use crate::serve::AgentService;
use crate::skill_consent::{Consent, Refusal, Surface, ToolsAsk};

/// The name a grant ask is kept under: no tool's, and no skill's tool's (a
/// skill's name has no `_`), so no call an agent makes, held for approval,
/// is ever taken for one.
pub const TOOL: &str = "skill_grant.ask";

/// What any Allow of a bank skill's ask but its card's says.
pub const TICK_ON_CARD: &str = "Tick the accounts it may read on its card in Desk, then Allow.";

/// How long a grant ask stays answerable.
const LIVES: TimeDelta = TimeDelta::days(7);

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
    /// The build a bank ask is of: only that build, binary and manifest,
    /// reads the person's bank once they allow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    pub description: String,
    pub tools: Vec<AskedTool>,
    pub hosts: Vec<String>,
    pub reach: String,
}

impl Ask {
    /// `asked` in the card's terms, `reads` saying whether a tool only reads.
    pub fn of(asked: &ToolsAsk, reads: impl Fn(&str) -> bool) -> Self {
        let ask = Self {
            skill: asked.skill.clone(),
            contract: asked.contract.clone(),
            build: None,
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
        };
        Self {
            build: ask.reads_bank().then(|| asked.build.clone()).flatten(),
            ..ask
        }
    }

    /// What the hub reads of `asked` for its card.
    pub fn read(asked: &ToolsAsk) -> Self {
        Self::of(asked, |tool| {
            crate::library::feed::reads_whatever_asked(&crate::library::feed::installed_skill, tool)
        })
    }

    /// The ask `row` keeps, when it is a grant ask.
    pub fn of_row(row: &PendingApproval) -> Option<Self> {
        (row.tool_name == TOOL)
            .then(|| serde_json::from_value(row.tool_input.clone()).ok())
            .flatten()
    }

    /// Whether it asks to read the person's bank.
    pub fn reads_bank(&self) -> bool {
        self.tools
            .iter()
            .any(|t| workforce_common::connector_binding::is_personal(&t.tool))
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

    /// Its question, then what it may do, a line each: what its card says,
    /// as `agent` made the skill.
    pub fn reason(&self, agent: &str) -> String {
        std::iter::once(self.question(agent))
            .chain(self.lines())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What it may do and who can use it, a line each.
    pub fn lines(&self) -> Vec<String> {
        let tools = self.tools.iter().map(|t| {
            let does = t.does.trim().trim_end_matches('.');
            let how = match (
                workforce_common::connector_binding::is_personal(&t.tool),
                t.reads,
            ) {
                (true, _) => "reads your bank: only the accounts you tick",
                (false, true) => "only reads",
                (false, false) => "can change things",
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
        let bank = self.reads_bank().then(|| {
            "It reads only the bank accounts you tick, and what it reads stays between you and it."
                .to_string()
        });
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
            .chain(bank)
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
            ]
            .into_iter()
            .chain(self.reads_bank().then(|| {
                ViewField::new("Your bank", "Only the accounts you tick", FieldKind::Text)
            }))
            .collect(),
            undo: Undo::Undoable,
        }
    }
}

/// `description` as the rest of "a helper that …": its first letter lower
/// unless its first word keeps its capitals ("GitHub", "PRs", "I"), its last
/// full stop gone.
fn that_clause(description: &str) -> Option<String> {
    let said = description.trim().trim_end_matches('.').trim();
    let mut chars = said.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let word = said.split(char::is_whitespace).next().unwrap_or_default();
    let kept =
        word == "I" || word.starts_with("I'") || word.chars().skip(1).any(char::is_uppercase);
    Some(match kept {
        true => said.to_string(),
        false => format!("{}{rest}", first.to_lowercase()),
    })
}

/// How a grant ask was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Raised {
    /// Asked, or already waiting on them, as `request_id`: `shown` when its
    /// card is in the asking agent's chat with them now.
    Asked { request_id: String, shown: bool },
    /// The skill may already call its tools for them.
    Held,
}

/// Where a grant ask is asked.
pub enum Asking<'a> {
    /// Where the turn running now, answering to `desk`, asks its approvals.
    Turn(Option<&'a DeskScope>),
    /// On the Floor alone: the person is answering it now.
    Floor,
}

/// Whether `row` asks exactly `ask`, saying `reason`.
fn asks_so(row: &PendingApproval, ask: &Ask, reason: &str) -> bool {
    Ask::of_row(row).as_ref() == Some(ask) && row.reason == reason
}

/// The pending grant ask of `person` that asks `ask` saying `reason`, if one
/// waits on them; any other of theirs for the same skill lapses.
fn waiting(
    store: &dyn PendingApprovalStore,
    person: &str,
    ask: &Ask,
    reason: &str,
) -> eyre::Result<Option<PendingApproval>> {
    let (same, replaced): (Vec<_>, Vec<_>) = store
        .pending_for(person, Utc::now())?
        .into_iter()
        .filter(|row| Ask::of_row(row).is_some_and(|kept| kept.skill == ask.skill))
        .partition(|row| asks_so(row, ask, reason));
    replaced.iter().try_for_each(|row| {
        store
            .claim(&row.request_id, ApprovalOutcome::Expired, "")
            .map(drop)
    })?;
    if !replaced.is_empty() {
        super::approvers_changed([person]);
    }
    Ok(same.into_iter().next())
}

/// Keeps a new grant ask of `person`'s, `ask` saying `reason`, as `svc`'s
/// agent.
pub(crate) fn kept(
    svc: &AgentService,
    store: &dyn PendingApprovalStore,
    person: &str,
    ask: &Ask,
    reason: String,
) -> eyre::Result<PendingApproval> {
    let core = PendingApprovalCore {
        request_id: Uuid::new_v4().to_string(),
        agent_id: svc.agent_id.as_str().to_string(),
        session_key: String::new(),
        channel_id: String::new(),
        requester_user_id: person.to_string(),
        tool_name: TOOL.to_string(),
        tool_input: serde_json::to_value(ask)?,
        reason,
        allow_self_approval: true,
        approver_user_ids: vec![person.to_string()],
        ttl: LIVES.to_std().unwrap_or_default(),
        chat: false,
        origin: None,
        content_scope: None,
        source: None,
    };
    store.insert_core(&core, None, None, Utc::now() + LIVES)?;
    store
        .get(&core.request_id)?
        .ok_or_else(|| eyre::eyre!("the ask wasn't kept"))
}

/// The channel of `svc`'s own chat with the person that `place` asks in.
fn own_chat<'a>(svc: &AgentService, place: &'a Place) -> Option<&'a str> {
    match place {
        Place::Conversation(target) => Some(target.channel.as_str()),
        Place::Chat { outbox, target, .. } if outbox.agent_id.as_str() == svc.agent_id.as_str() => {
            Some(target.channel.as_str())
        }
        Place::Chat { .. } | Place::Floor => None,
    }
}

/// Asks `person` whether `skill` may call the tools it declares, as `svc`'s
/// agent, `asking` where: none when it already may, the request waiting on
/// them when one asks the same, placed when it has no card yet, else a new
/// one.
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
    let ask = Ask::read(&asked);
    if ask.reads_bank() {
        bank_standing(person, skill)?;
    }
    let bank_held = match ask.build.as_deref() {
        Some(build) => crate::skill_bank::held_now(person, skill, build).await,
        None => !ask.reads_bank(),
    };
    if asked.standing.held() && bank_held {
        return Ok(Raised::Held);
    }
    let reason = ask.reason(&crate::desk_crew::name_of(svc));
    let unkept = |e: eyre::Report| Refusal::Denied(format!("The ask couldn't be kept: {e:#}"));
    let row = match waiting(store.as_ref(), person, &ask, &reason).map_err(unkept)? {
        Some(row) => row,
        None => kept(svc, store.as_ref(), person, &ask, reason).map_err(unkept)?,
    };
    let place = match asking {
        Asking::Turn(desk) => super::place::placed(svc, &row, person, desk).await,
        Asking::Floor => Place::Floor,
    };
    let chat = own_chat(svc, &place).map(str::to_string);
    let shown = match &row.card {
        Some(card) => chat
            .is_some_and(|channel| card.agent == svc.agent_id.as_str() && card.channel == channel),
        None => super::card::ask(svc, &store, &row, Some(person), place).await && chat.is_some(),
    };
    Ok(Raised::Asked {
        request_id: row.request_id,
        shown,
    })
}

/// Why `person` can't let `skill` read their bank, if they can't: this hub
/// keeps no bank grants, or the skill doesn't stand to hold one.
pub(crate) fn bank_standing(person: &str, skill: &str) -> Result<(), Refusal> {
    if crate::skill_bank::installed().is_none() {
        return Err(Refusal::Denied(crate::skill_bank::NO_STORE.into()));
    }
    let installed = crate::wasm_skill_tools::global_skill_store()
        .and_then(|store| store.get_installed(skill))
        .ok_or_else(|| Refusal::Denied(format!("No skill named `{skill}` is installed.")))?;
    if installed.sha256.is_empty() {
        return Err(Refusal::Denied(format!(
            "`{skill}` predates build fingerprinting, so it can't read the person's bank: rebuild it once, then ask again."
        )));
    }
    crate::skill_bank::standing(&installed, person)
        .map_err(|unfit| Refusal::Denied(unfit.words(skill)))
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

/// The grant a decision that won a grant ask makes.
pub(crate) struct Granting {
    consent: Consent,
    request_id: String,
    skill: String,
    contract: String,
    shared: bool,
}

impl Granting {
    /// Grants it, as the decision that won its ask.
    pub(crate) fn make(&self) -> Result<(), DecideError> {
        self.consent
            .grant_tools_pinned(&self.skill, self.shared, &self.contract)
            .map(drop)
            .map_err(|refusal| {
                tracing::warn!(request = %self.request_id, skill = %self.skill, %refusal, "a grant ask's Allow won but granted nothing");
                refused(&self.request_id, &self.skill, refusal)
            })
    }
}

/// The grant `person`'s `choice` on `row`, a grant ask they approve, would
/// make, checked before anything is recorded: none for No; refused when it
/// isn't one of its answers, isn't theirs to give, or the card no longer
/// says what the hub reads of the skill.
pub(crate) fn check(
    svc: &Arc<AgentService>,
    row: &PendingApproval,
    person: &str,
    choice: PermissionChoice,
) -> Result<Option<Granting>, DecideError> {
    off_card(row, granting(choice)?)?
        .map(|shared| {
            checked(
                Consent::for_service(svc, person, Surface::Approval),
                row,
                shared,
                &crate::desk_crew::name_of(svc),
            )
        })
        .transpose()
}

/// `shared`, what an answer to `row` grants, unless it allows a bank
/// skill: only its card allows that, the accounts it may read ticked.
fn off_card(row: &PendingApproval, shared: Option<bool>) -> Result<Option<bool>, DecideError> {
    match shared.is_some() && Ask::of_row(row).is_some_and(|ask| ask.reads_bank()) {
        true => Err(DecideError::NotOffered(TICK_ON_CARD)),
        false => Ok(shared),
    }
}

/// [`check`] of an Allow, for everyone when `shared`, by the person
/// `consent` is of, on `row`, raised by `agent`.
pub(super) fn checked(
    consent: Consent,
    row: &PendingApproval,
    shared: bool,
    agent: &str,
) -> Result<Granting, DecideError> {
    let ask = Ask::of_row(row)
        .ok_or_else(|| DecideError::Failed(eyre::eyre!("a grant ask without its skill")))?;
    let fresh = consent
        .tools_ask(&ask.skill)
        .map(|asked| Ask::read(&asked))
        .map_err(|refusal| refused(&row.request_id, &ask.skill, refusal))?;
    if !asks_so(row, &fresh, &fresh.reason(agent)) {
        return Err(refused(
            &row.request_id,
            &ask.skill,
            Refusal::Changed(ask.skill.clone()),
        ));
    }
    consent
        .check_tools_grant(&ask.skill, shared, Some(&ask.contract))
        .map_err(|refusal| refused(&row.request_id, &ask.skill, refusal))?;
    Ok(Granting {
        consent,
        request_id: row.request_id.clone(),
        skill: ask.skill,
        contract: ask.contract,
        shared,
    })
}

/// How a grant ask's Allow refused by `refusal` is said to the person.
fn refused(request_id: &str, skill: &str, refusal: Refusal) -> DecideError {
    match refusal {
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
            tracing::info!(request = %request_id, %skill, %refusal, "a grant ask's Allow can't grant");
            DecideError::NotOffered("This helper can't be allowed for you now.")
        }
    }
}

/// What keeps `row` on a card of its own: a bank ask, answered by ticking
/// accounts, never shares one with other asks.
pub(crate) fn apart(row: &PendingApproval) -> Option<&str> {
    Ask::of_row(row)
        .is_some_and(|ask| ask.reads_bank())
        .then_some(row.request_id.as_str())
}

/// The answers `person` is offered on `row`, a grant ask, as the card shows
/// them: a bank skill's is answered with the accounts ticked, never for
/// everyone.
pub(crate) fn offered(svc: &AgentService, person: &str, row: &PendingApproval) -> Value {
    let bank = Ask::of_row(row).is_some_and(|ask| ask.reads_bank());
    json!({
        "everyone": !bank && crate::authz::is_admin(svc, person),
        "bank": bank,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_consent::tests::Harness;
    use crate::skill_consent::{GrantStatus, GrantedPermission, ToolsStatus};

    fn asked() -> ToolsAsk {
        ToolsAsk {
            skill: "pr-board".into(),
            description: "Reads pull requests from GitHub.".into(),
            contract: "c1".into(),
            build: Some("b1".into()),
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
        assert_eq!(that_clause("I fetch PRs."), Some("I fetch PRs".into()));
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

    /// The grant ask Alice is asked of the harness's skill, as Desk.
    fn kept_ask(h: &Harness) -> PendingApproval {
        let ask = Ask::read(&h.consent("alice", false).tools_ask("enabler").unwrap());
        let mut row = super::super::store::pending_fixture("r1");
        row.tool_name = TOOL.into();
        row.reason = ask.reason("Desk");
        row.tool_input = serde_json::to_value(&ask).unwrap();
        row
    }

    /// `row` asking `ask` instead, its card saying so.
    fn asking(row: &PendingApproval, ask: &Ask) -> PendingApproval {
        PendingApproval {
            tool_input: serde_json::to_value(ask).unwrap(),
            reason: ask.reason("Desk"),
            ..row.clone()
        }
    }

    #[test]
    fn an_allow_grants_only_what_its_card_truthfully_says() {
        let h = Harness::new();
        let row = kept_ask(&h);
        let ask = Ask::of_row(&row).unwrap();
        let held_call = PendingApproval {
            reason: "Desk made a helper, enabler, that only reads. Allow it?".into(),
            ..row.clone()
        };
        let reads = asking(
            &row,
            &Ask {
                tools: ask
                    .tools
                    .iter()
                    .map(|t| AskedTool {
                        reads: true,
                        ..t.clone()
                    })
                    .collect(),
                ..ask.clone()
            },
        );
        let stale = asking(
            &row,
            &Ask {
                contract: "an older contract".into(),
                ..ask.clone()
            },
        );
        for forged in [held_call, reads, stale] {
            assert!(
                matches!(
                    checked(h.consent("alice", false), &forged, false, "Desk"),
                    Err(DecideError::NotOffered(_))
                ),
                "{}",
                forged.reason
            );
        }
        assert!(
            matches!(
                checked(h.consent("alice", false), &row, true, "Desk"),
                Err(DecideError::NotOffered(_))
            ),
            "only an admin allows it for everyone"
        );
        let held = || {
            h.consent("alice", false)
                .tools_ask("enabler")
                .unwrap()
                .standing
                .held()
        };
        let granting = checked(h.consent("alice", false), &row, false, "Desk").unwrap();
        assert!(!held(), "checking grants nothing");
        granting.make().unwrap();
        assert!(held());
        assert!(checked(h.consent("alice", true), &row, true, "Desk").is_ok());
    }

    fn bank_ask() -> Ask {
        let mut asked = asked();
        asked.permissions[1].tool = "bank.transactions".into();
        Ask::of(&asked, |_| true)
    }

    #[test]
    fn a_bank_skills_card_says_it_reads_only_the_ticked_accounts() {
        let ask = bank_ask();
        assert!(ask.reads_bank());
        assert_eq!(
            ask.build.as_deref(),
            Some("b1"),
            "a bank ask pins its build"
        );
        let tools_only = Ask::of(&asked(), |_| true);
        assert!(!tools_only.reads_bank());
        assert_eq!(tools_only.build, None);
        assert!(serde_json::to_value(&tools_only)
            .unwrap()
            .get("build")
            .is_none());
        let lines = ask.lines();
        assert!(lines.contains(
            &"• bank.transactions (reads your bank: only the accounts you tick)".to_string()
        ));
        assert!(lines.contains(
            &"It reads only the bank accounts you tick, and what it reads stays between you and it."
                .to_string()
        ));
        assert!(ask
            .view()
            .fields
            .iter()
            .any(|f| f.value == "Only the accounts you tick"));
    }

    /// Every answer but its card's that allows a bank skill is refused, the
    /// Needs you item's, Approve all's, Slack's and an admin's for everyone
    /// alike; No stays possible.
    #[test]
    fn a_bank_skill_is_allowed_only_on_its_card() {
        let mut row = super::super::store::pending_fixture("r1");
        row.tool_name = TOOL.into();
        row.tool_input = serde_json::to_value(bank_ask()).unwrap();
        for shared in [Some(false), Some(true)] {
            assert!(matches!(
                off_card(&row, shared),
                Err(DecideError::NotOffered(TICK_ON_CARD))
            ));
        }
        assert_eq!(off_card(&row, None).unwrap(), None);
        row.tool_input = serde_json::to_value(Ask::of(&asked(), |_| true)).unwrap();
        assert_eq!(off_card(&row, Some(true)).unwrap(), Some(true));
    }

    #[test]
    fn a_bank_ask_keeps_a_card_of_its_own() {
        let mut row = super::super::store::pending_fixture("r1");
        row.tool_name = TOOL.into();
        row.tool_input = serde_json::to_value(bank_ask()).unwrap();
        assert_eq!(apart(&row), Some("r1"));
        row.tool_input = serde_json::to_value(Ask::of(&asked(), |_| true)).unwrap();
        assert_eq!(apart(&row), None);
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
