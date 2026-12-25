//! Where a person's private connectors (their bank:
//! [`PERSONAL`](workforce_common::connector_binding::PERSONAL)) may be read:
//! in the person's own Desk conversation only (their DM with the agent, or a
//! call), never a room, and on work nobody is there to watch (a job, a
//! workflow it set up, a heartbeat, the overseer's relayed turns) only where
//! that work names their tools in its `tools`. Everywhere else (Slack, a
//! monitor, a channel) their tools are hidden, and a call to one is refused.
//!
//! Where sealed memory's scopes may be read (DW-965) follows: a private
//! connector's scope exactly where the connector may be read, and
//! [`PRIVATE`] in the person's private place ([`private_refusal`]).

use workforce_agent::tools::access::{ToolAccess, ToolAccessSnapshot};
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
use workforce_common::channels::ConversationVisibility;
use workforce_common::connector_binding::{names_personal, PERSONAL};
use workforce_common::seal::{Scopes, PRIVATE};

const OFF_DESK: &str =
    "The person's bank is read only in a Desk conversation with them. Ask them there.";
const IN_ROOM: &str = "The person's bank is read only in their own Desk conversation with you, never in a room others share.";
const UNNAMED: &str = "Work nobody is watching reads the person's bank only when it names the bank tools in its `tools` and answers in Desk.";
const NOT_PRIVATE: &str = "What is sealed private to the person comes back only in their own conversation with you: their Desk DM or call, or their Slack DM with you.";
const PRIVATE_UNNAMED: &str = "Work nobody is watching recalls what is sealed private to the person only when its `tools` name `memory` and nothing else, and it answers in their Desk DM.";
const UNATTENDED: &str = "Everything sealed to the person is forgotten only with them there: in their Desk DM or call, or their Slack DM with you.";
const IN_BOSS: &str =
    "Nothing sealed to the person is kept or recalled in an overseer's conversation.";

const SKILL_IN_BOSS: &str = "A skill never reads the person's bank in an overseer's conversation.";
const SKILL_RELAYED: &str = "A skill reads the person's bank only on a turn they started themselves, never one relayed to you.";
const SKILL_UNNAMED: &str = "Work nobody is watching runs a skill that reads the person's bank only when its `tools` name that skill, with nothing beside it but the bank's own tools and `memory`, and it answers in their Desk DM.";

/// What a turn on the person's words from their phone is told in place of
/// why it isn't theirs.
const FROM_PHONE: &str = "What is private to the person isn't read or forgotten from their phone yet: tell them to ask for it in Desk on the computer.";

/// What a job that reads the person's bank is told when it wouldn't answer
/// in their own Desk conversation.
pub const JOB_OFF_DESK: &str =
    "A job that reads the person's bank answers only in their own Desk conversation with you, never a room or a channel: make it from there.";

/// What work that reads the person's bank is told when it holds more than
/// its reads and memory beside it.
pub const ONLY_BANK: &str =
    "Work nobody is watching that reads the person's bank names nothing beside the bank's own tools but `memory`: even a read of another service sends what it asks to that service, where others can see it.";

/// Whether `place` is the person's alone: their DM with the agent (or a
/// thread on it), or a call.
pub fn is_private(place: &DeskPlace) -> bool {
    matches!(place, DeskPlace::Dm { .. } | DeskPlace::Call)
}

/// Why `tool`, a personal connector's, can't be called now; `None` when it
/// can, or isn't one.
pub fn refusal(tool: &str) -> Option<&'static str> {
    if !workforce_common::connector_binding::is_personal(tool) {
        return None;
    }
    why_not(|entry| crate::turn_loop::tools::names_tool(entry, tool))
}

/// Why the run in hand may not read the person's bank at all, in words.
pub fn read_refusal() -> Option<&'static str> {
    why_not(names_personal)
}

/// Why the run in hand may not read the person's bank (what `names` picks
/// out of a run's `tools`). Only in their own DM or call; and work nobody
/// watches (a job, a heartbeat, a workflow, a monitor, the overseer's
/// relayed turn) only where its `tools` name it and hold nothing else but
/// reads, so nothing could carry it on.
fn why_not(names: impl Fn(&str) -> bool) -> Option<&'static str> {
    let Some(desk) = workforce_agent::runner::current_desk() else {
        return Some(OFF_DESK);
    };
    if !is_private(&desk.target.place) {
        return Some(IN_ROOM);
    }
    if watched(&desk) {
        return None;
    }
    let Some(whitelist) = workforce_agent::runner::tool_whitelist() else {
        return Some(said_of(&desk, UNNAMED));
    };
    match whitelist.tools.iter().any(|entry| names(entry)) {
        false => Some(said_of(&desk, UNNAMED)),
        true => beside_the_bank(&whitelist.tools).then_some(ONLY_BANK),
    }
}

/// Why `skill`, one the person let read their bank, can't read it in the
/// run in hand; `None` when it can. As [`why_not`] for the bank's own tools,
/// with the skill standing for them in a run's `tools`, and stricter: never
/// in an overseer's conversation nor on a turn relayed to the agent, as
/// what the skill hands back is the person's alone.
pub fn skill_refusal(skill: &str) -> Option<&'static str> {
    if crate::memory_fence::in_boss_conversation() {
        return Some(SKILL_IN_BOSS);
    }
    let Some(desk) = workforce_agent::runner::current_desk() else {
        return Some(OFF_DESK);
    };
    if !is_private(&desk.target.place) {
        return Some(IN_ROOM);
    }
    if desk.relayed {
        return Some(said_of(&desk, SKILL_RELAYED));
    }
    if watched(&desk) {
        return None;
    }
    let names_skill = |entry: &str| crate::turn_loop::tools::names_tool(skill, entry);
    match workforce_agent::runner::tool_whitelist() {
        Some(whitelist)
            if whitelist.tools.iter().any(|entry| names_skill(entry))
                && whitelist
                    .tools
                    .iter()
                    .all(|t| names_skill(t) || names_personal(t) || names_memory(t)) =>
        {
            None
        }
        _ => Some(SKILL_UNNAMED),
    }
}

/// What the run in hand has read of the person's private connectors that a
/// skill it calls must keep: all of it in work nobody watches, where the
/// skill is the one thing that could carry it on; none where the person
/// watches, as there the agent's own tools are theirs to direct.
pub fn kept_from_skills() -> Scopes {
    match workforce_agent::runner::current_desk().is_some_and(|desk| watched(&desk)) {
        true => Scopes::new(),
        false => workforce_agent::personal::scopes(),
    }
}

/// Whether the person is there to watch the Desk conversation `desk`: a
/// turn they started, not the overseer's relay of one, nor work descending
/// from automation.
fn watched(desk: &DeskScope) -> bool {
    desk.attended && !desk.relayed && crate::hub_core::origins::automated_origin().is_none()
}

/// `why` the turn in `desk` is refused, unless it is on the person's words
/// from their phone.
fn said_of(desk: &DeskScope, why: &'static str) -> &'static str {
    match desk.from_phone() {
        true => FROM_PHONE,
        false => why,
    }
}

/// Whether `tools` holds anything but the bank's own tools and memory.
/// Nothing else may sit beside it: a search of Datadog, Jira or Metabase,
/// or a web or MCP call, carries its query to a service whose admins see
/// it. Memory carries nothing off the hub, and what a run that read the
/// bank keeps in it is sealed.
fn beside_the_bank(tools: &[String]) -> bool {
    tools.iter().any(|t| !names_personal(t) && !names_memory(t))
}

/// Whether `entry` of a run's `tools` names memory: all of it, or one of
/// its actions.
fn names_memory(entry: &str) -> bool {
    crate::turn_loop::tools::names_tool(crate::memory_tool::MEMORY_TOOL, entry)
}

/// Why `seal`, every scope of it, can't be read in the run in hand; `None`
/// when it can. What is sealed is kept and recalled only where it may be
/// read, and never in an overseer's conversation.
pub fn seal_refusal(seal: &Scopes) -> Option<&'static str> {
    if crate::memory_fence::in_boss_conversation() {
        return Some(IN_BOSS);
    }
    seal.iter().find_map(|scope| scope_refusal(scope))
}

/// Every scope the run in hand may read: what a sealed item's seal must
/// fall within to be recalled here.
pub fn readable_scopes() -> Scopes {
    PERSONAL
        .iter()
        .copied()
        .chain([PRIVATE])
        .map(str::to_string)
        .filter(|scope| seal_refusal(&Scopes::from([scope.clone()])).is_none())
        .collect()
}

/// Why the person isn't there, in their private place, to ask for what
/// can't be undone (forgetting everything sealed): their own Desk DM or
/// call, watched, or their Slack DM; never work nobody watches.
pub fn attended_refusal() -> Option<&'static str> {
    if crate::memory_fence::in_boss_conversation() {
        return Some(IN_BOSS);
    }
    match workforce_agent::runner::current_desk() {
        None => (!in_slack_dm()).then_some(UNATTENDED),
        Some(desk) => {
            let there = is_private(&desk.target.place) && watched(&desk);
            (!there).then(|| said_of(&desk, UNATTENDED))
        }
    }
}

/// Why `scope` can't be read in the run in hand: a private connector's
/// where the connector itself can't, [`PRIVATE`] outside the person's
/// private place.
fn scope_refusal(scope: &str) -> Option<&'static str> {
    match scope {
        PRIVATE => private_refusal(),
        connector => why_not(|entry| crate::turn_loop::tools::names_tool(connector, entry)),
    }
}

/// Why the run in hand isn't in the person's private place: their own Desk
/// DM (or a thread on it) or call, watched; their Slack DM with the agent,
/// a turn their message started; or work nobody watches answering in that
/// Desk DM whose `tools` name memory and nothing else, so nothing could
/// carry what it recalls on. Nowhere else: no room, channel, monitor,
/// MCP client or surface not named here.
fn private_refusal() -> Option<&'static str> {
    match workforce_agent::runner::current_desk() {
        None => (!in_slack_dm()).then_some(NOT_PRIVATE),
        Some(desk) if !is_private(&desk.target.place) => Some(NOT_PRIVATE),
        Some(desk) if watched(&desk) => None,
        Some(desk) => match workforce_agent::runner::tool_whitelist() {
            Some(w) if !w.tools.is_empty() && w.tools.iter().all(|t| names_memory(t)) => None,
            _ => Some(said_of(&desk, PRIVATE_UNNAMED)),
        },
    }
}

/// Whether the run in hand is a turn the person's own message started in
/// their Slack DM with the agent: an IM channel, which Slack gives only a
/// one-to-one conversation, of a message Slack delivered to the agent (a
/// slash command, typed in anyone's DM, carries no workspace and answers
/// where others see it), never spoken on a satellite in a room, nor
/// descending from automation.
fn in_slack_dm() -> bool {
    let set = |key: &'static tokio::task::LocalKey<String>| {
        key.try_with(|v| (!v.is_empty()).then(|| v.clone()))
            .ok()
            .flatten()
    };
    let im = set(&workforce_agent::runner::CURRENT_CHANNEL_ID)
        .is_some_and(|c| ConversationVisibility::from_slack_channel_id(&c).is_private());
    im && set(&workforce_agent::runner::CURRENT_WORKSPACE_ID).is_some()
        && set(&workforce_agent::runner::CURRENT_VOICE_CHANNEL).is_none()
        && workforce_agent::runner::chat_origin()
        && crate::hub_core::origins::automated_origin().is_none()
}

/// Why a job given `tools`, answering at `desk`, may not read the person's
/// bank; `None` when it may, or doesn't name it. It answers in their own
/// Desk conversation (never a room, nor a channel it names), and names
/// nothing but the bank's own tools. Checked when a job is made or changed,
/// by any path; [`refusal`] holds it again as it runs.
pub fn job_refusal(tools: &[String], desk: Option<&DeskTarget>) -> Option<&'static str> {
    if !tools.iter().any(|t| names_personal(t)) {
        return None;
    }
    if !desk.is_some_and(|t| is_private(&t.place)) {
        return Some(JOB_OFF_DESK);
    }
    beside_the_bank(tools).then_some(ONLY_BANK)
}

/// Hides every personal connector's tools from a run that may not read them.
pub struct PersonalDataAccess;

impl ToolAccess for PersonalDataAccess {
    fn snapshot(&self) -> ToolAccessSnapshot {
        ToolAccessSnapshot::new(
            PERSONAL
                .iter()
                .flat_map(|c| crate::skill_loader::static_skill_tool_names(c))
                .filter_map(|tool| refusal(tool).map(|why| (tool.to_string(), why.to_string())))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_agent::runner::{with_desk, with_tool_whitelist, ToolWhitelist};
    use workforce_common::channels::desk::{DeskScope, DeskTarget, Relayer};

    fn desk_at(place: DeskPlace, attended: bool, relayed: bool) -> Option<DeskScope> {
        Some(DeskScope {
            target: DeskTarget::of_turn(&place, "desk", None, false),
            owner: "ann".into(),
            attended,
            relayed,
            relayed_by: None,
        })
    }

    fn desk(attended: bool) -> Option<DeskScope> {
        desk_at(DeskPlace::Dm { thread: None }, attended, false)
    }

    fn naming_bank<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
        with_tool_whitelist(
            Some(ToolWhitelist::for_own_session(&["bank".to_string()])),
            f,
        )
    }

    fn blocked() -> Vec<String> {
        let snap = PersonalDataAccess.snapshot();
        let mut names: Vec<String> = snap.blocked_names().map(str::to_string).collect();
        names.sort();
        names
    }

    /// A skill called by unattended work that read the bank starts sealed
    /// to it; one the person watches, or a run that read nothing, doesn't.
    #[tokio::test]
    async fn a_skill_keeps_what_unattended_work_read() {
        let bank = Scopes::from([PERSONAL[0].to_string()]);
        let read = |desk: Option<DeskScope>| {
            workforce_agent::personal::scoped(true, with_desk(desk, async { kept_from_skills() }))
        };
        assert_eq!(read(desk(false)).await, bank);
        assert_eq!(read(None).await, bank, "a workflow step or a feed");
        assert_eq!(read(desk(true)).await, Scopes::new());
        assert_eq!(
            with_desk(desk(false), async { kept_from_skills() }).await,
            Scopes::new()
        );
    }

    #[tokio::test]
    async fn off_desk_every_bank_tool_is_hidden_and_nothing_else() {
        let names = blocked();
        assert_eq!(names.len(), 4);
        assert!(names.iter().all(|n| n.starts_with("bank.")));
        assert_eq!(refusal("bank.transactions"), Some(OFF_DESK));
        assert_eq!(refusal("linear.issue_get"), None);
    }

    #[tokio::test]
    async fn the_person_s_own_desk_conversation_reads_it() {
        assert!(with_desk(desk(true), async { blocked() }).await.is_empty());
    }

    #[tokio::test]
    async fn a_job_in_desk_reads_only_the_bank_tools_it_names() {
        let named = with_desk(
            desk(false),
            with_tool_whitelist(
                Some(ToolWhitelist::for_own_session(&[
                    "bank.accounts".to_string(),
                    "bank.workspaces".to_string(),
                ])),
                async { blocked() },
            ),
        )
        .await;
        assert_eq!(named, ["bank.balances", "bank.transactions"]);

        let whole = with_desk(
            desk(false),
            with_tool_whitelist(
                Some(ToolWhitelist::for_own_session(&["bank".to_string()])),
                async { blocked() },
            ),
        )
        .await;
        assert!(whole.is_empty());

        let unnamed = with_desk(desk(false), async { blocked() }).await;
        assert_eq!(unnamed.len(), 4);
        assert_eq!(
            with_desk(desk(false), async { refusal("bank.accounts") }).await,
            Some(UNNAMED)
        );
    }

    #[tokio::test]
    async fn the_overseer_s_relayed_turn_never_reads_it_unless_it_names_the_bank() {
        let relayed = desk_at(DeskPlace::Dm { thread: None }, true, true);
        assert_eq!(
            with_desk(relayed.clone(), async { refusal("bank.balances") }).await,
            Some(UNNAMED)
        );
        assert_eq!(
            with_desk(relayed, naming_bank(async { refusal("bank.balances") })).await,
            None
        );
    }

    /// A phone's turn is refused what any relayed one is, as something for
    /// the computer: the person did ask for it.
    #[tokio::test]
    async fn a_phone_s_turn_is_told_to_ask_on_the_computer() {
        let phoned = desk_at(DeskPlace::Dm { thread: None }, true, true).map(|desk| DeskScope {
            relayed_by: Some(Relayer::Phone),
            ..desk
        });
        let refused = with_desk(phoned, async {
            [
                refusal("bank.balances"),
                skill_refusal("expenses"),
                seal_refusal(&Scopes::from([PRIVATE.to_string()])),
                attended_refusal(),
            ]
        });
        assert_eq!(refused.await, [Some(FROM_PHONE); 4]);
    }

    #[tokio::test]
    async fn work_descending_from_automation_needs_the_bank_named() {
        let automated = crate::hub_core::origins::descending_from(
            Some("heartbeat".into()),
            with_desk(desk(true), async { refusal("bank.accounts") }),
        )
        .await;
        assert_eq!(automated, Some(UNNAMED));
    }

    #[tokio::test]
    async fn a_room_never_reads_it_even_named_and_a_dm_thread_or_call_does() {
        let room = desk_at(
            DeskPlace::Room {
                room: uuid::Uuid::nil(),
                name: "family".into(),
                thread: None,
            },
            true,
            false,
        );
        assert_eq!(
            with_desk(room, naming_bank(async { refusal("bank.accounts") })).await,
            Some(IN_ROOM)
        );
        let legacy = desk_at(DeskPlace::LegacyRoom { slug: "old".into() }, true, false);
        assert_eq!(
            with_desk(legacy, async { refusal("bank.accounts") }).await,
            Some(IN_ROOM)
        );
        for place in [
            DeskPlace::Dm {
                thread: Some("m1".into()),
            },
            DeskPlace::Call,
        ] {
            assert_eq!(
                with_desk(desk_at(place, true, false), async {
                    refusal("bank.accounts")
                })
                .await,
                None
            );
        }
    }

    /// A heartbeat (or any unwatched run) that holds anything beside the
    /// bank's own tools never reads it: what it read could leave with it,
    /// even in a read's query.
    #[tokio::test]
    async fn unwatched_work_holding_anything_beside_the_bank_never_reads_it() {
        let holding = |tools: &[&str]| {
            Some(ToolWhitelist::for_turn(
                &tools.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            ))
        };
        let heartbeat = |tools: Option<ToolWhitelist>| {
            crate::hub_core::origins::descending_from(
                Some("heartbeat".into()),
                with_desk(
                    desk(false),
                    with_tool_whitelist(tools, async {
                        (refusal("bank.transactions"), read_refusal().is_none())
                    }),
                ),
            )
        };
        assert_eq!(
            heartbeat(holding(&["bank", "slack.post_message"])).await,
            (Some(ONLY_BANK), false)
        );
        assert_eq!(
            heartbeat(holding(&["bank", "messaging.send"])).await,
            (Some(ONLY_BANK), false)
        );
        assert_eq!(
            heartbeat(holding(&["bank", "bank.transactions"])).await,
            (None, true)
        );
        for beside in [
            "linear.issue_get",
            "datadog.logs_search",
            "web.search",
            "acme_mcp.get_x",
        ] {
            assert_eq!(
                heartbeat(holding(&["bank", beside])).await,
                (Some(ONLY_BANK), false),
                "{beside}"
            );
        }
        assert_eq!(
            heartbeat(holding(&["linear.issue_get"])).await,
            (Some(UNNAMED), false)
        );
        assert!(with_desk(desk(true), async { read_refusal().is_none() }).await);
        assert!(read_refusal().is_some(), "never off Desk");
    }

    #[tokio::test]
    async fn a_skill_reads_the_bank_only_where_the_person_is_or_work_names_it_alone() {
        let named = |tools: &[&str]| {
            Some(ToolWhitelist::for_turn(
                &tools.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            ))
        };
        let unwatched = |tools: Option<ToolWhitelist>| {
            crate::hub_core::origins::descending_from(
                Some("heartbeat".into()),
                with_desk(
                    desk(false),
                    with_tool_whitelist(tools, async { skill_refusal("expenses") }),
                ),
            )
        };
        assert_eq!(skill_refusal("expenses"), Some(OFF_DESK));
        assert_eq!(
            with_desk(desk(true), async { skill_refusal("expenses") }).await,
            None
        );
        let room = desk_at(
            DeskPlace::Room {
                room: uuid::Uuid::nil(),
                name: "family".into(),
                thread: None,
            },
            true,
            false,
        );
        assert_eq!(
            with_desk(room, async { skill_refusal("expenses") }).await,
            Some(IN_ROOM)
        );
        let relayed = desk_at(DeskPlace::Dm { thread: None }, true, true);
        assert_eq!(
            with_desk(
                relayed,
                with_tool_whitelist(named(&["expenses"]), async { skill_refusal("expenses") })
            )
            .await,
            Some(SKILL_RELAYED)
        );
        assert_eq!(unwatched(None).await, Some(SKILL_UNNAMED));
        assert_eq!(unwatched(named(&["expenses"])).await, None);
        assert_eq!(
            unwatched(named(&["expenses.run", "bank", "memory"])).await,
            None
        );
        assert_eq!(unwatched(named(&["bank"])).await, Some(SKILL_UNNAMED));
        assert_eq!(
            unwatched(named(&["expenses-other"])).await,
            Some(SKILL_UNNAMED)
        );
        for beside in [
            "slack.post_message",
            "linear.issue_get",
            "web.fetch",
            "other",
        ] {
            assert_eq!(
                unwatched(named(&["expenses", beside])).await,
                Some(SKILL_UNNAMED),
                "{beside}"
            );
        }
        let in_boss = workforce_agent::runner::CURRENT_MEMORY_FENCE
            .scope(
                format!(
                    "agent\t{}g1",
                    workforce_memory::group_tagged::LINK_BOSS_TAG_PREFIX
                ),
                with_desk(desk(true), async { skill_refusal("expenses") }),
            )
            .await;
        assert_eq!(in_boss, Some(SKILL_IN_BOSS));
    }

    #[test]
    fn a_job_reads_the_bank_only_answering_in_the_person_s_dm_with_nothing_beside_it() {
        let at = |place: DeskPlace| DeskTarget::of_turn(&place, "desk", None, false);
        let tools = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let dm = at(DeskPlace::Dm { thread: None });
        assert_eq!(job_refusal(&tools(&["linear"]), None), None);
        assert_eq!(job_refusal(&tools(&["bank"]), Some(&dm)), None);
        assert_eq!(job_refusal(&tools(&["bank"]), None), Some(JOB_OFF_DESK));
        assert_eq!(
            job_refusal(&tools(&["bank", "messaging.send"]), Some(&dm)),
            Some(ONLY_BANK)
        );
        assert_eq!(
            job_refusal(&tools(&["bank", "bank.balances"]), Some(&dm)),
            None
        );
        assert_eq!(
            job_refusal(&tools(&["bank", "memory"]), Some(&dm)),
            None,
            "memory beside the bank: what it keeps is sealed, and nothing leaves the hub"
        );
        // Beside the bank, nothing: an org service's read carries its query
        // to that service's admins, and a name says nothing of a web, http
        // or MCP tool.
        for beside in [
            "linear.issue_get",
            "datadog.logs_search",
            "jira.search",
            "metabase.card_query",
            "web.search",
            "web.fetch",
            "http.get",
            "acme_mcp.get_x",
            "linear.get_x",
            "linear",
        ] {
            assert_eq!(
                job_refusal(&tools(&["bank", beside]), Some(&dm)),
                Some(ONLY_BANK),
                "{beside}"
            );
        }
    }
}
