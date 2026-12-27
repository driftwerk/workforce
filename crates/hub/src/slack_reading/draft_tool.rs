//! `slack.draft`: an agent asks to post in Slack for its person, as them or
//! as itself. The call keeps a draft in Desk and puts its card before the
//! person, who sends, edits or discards it; it posts at once only where
//! the person's rule for that place says so and no outside content steered
//! the turn. So the gates have nothing to ask about it: the card is the
//! one ask.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use workforce_agent::tools::{Reach, SurfaceEffect, Tool, ToolResult};
use workforce_common::channels::desk::{
    DeliveryKind, DeskPlace, DeskTarget, DESK_CHANNEL, DESK_PLATFORM,
};

use super::bots::HubBots;
use super::installed;
use super::post::{after, Asked};
use super::sending::{Draft, DraftState, Voice};
use crate::desk_surface::{deliver, Delivery, Stamp};
use crate::gateway::GatewayState;

pub const NAME: &str = "slack.draft";

pub struct DraftTool {
    agent: String,
}

/// Gives `service`'s agent `slack.draft`.
pub(super) fn register(service: &crate::serve::AgentService) {
    if !service.tools.has(NAME) {
        service.tools.register(Arc::new(DraftTool {
            agent: service.agent_id.as_str().to_string(),
        }));
    }
}

#[derive(Deserialize)]
struct Input {
    #[serde(default = "person")]
    voice: Voice,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    thread_ts: Option<String>,
    text: String,
}

fn person() -> Voice {
    Voice::Person
}

/// What asking to post does to a surface: it keeps a draft in Desk, so no
/// gate asks before it and its card is the one ask.
pub(super) fn kept_in_desk() -> SurfaceEffect {
    SurfaceEffect::Writes {
        platform: DESK_PLATFORM.to_string(),
        destination: String::new(),
    }
}

/// Whether the turn running here has a guard that no outside content armed.
fn clean_turn() -> bool {
    workforce_agent::runner::caller_content_guard().is_some_and(|guard| guard.armed().is_none())
}

/// The line in the agent's Desk DM that carries `draft`'s card.
fn line(draft: &Draft) -> String {
    let voice = match draft.voice {
        Voice::Person => "as you".to_string(),
        Voice::Agent => format!("as {}", draft.agent),
    };
    match draft.state {
        DraftState::Sent => format!(
            "Posted to {} in {}, {voice}: you let Desk post there without asking.",
            draft.spoken_place(),
            draft.workspace
        ),
        _ => format!(
            "A message to {} in {}, {voice}, waits for your OK.",
            draft.spoken_place(),
            draft.workspace
        ),
    }
}

/// What the agent is told of `draft`.
fn told(draft: &Draft) -> Value {
    match draft.state {
        DraftState::Sent => json!({
            "state": "sent",
            "to": draft.spoken_place(),
            "workspace": draft.workspace,
            "permalink": draft.permalink,
        }),
        DraftState::Unsure => json!({
            "state": "unsure",
            "why": draft.why,
            "next": "Don't post it again: the person checks Slack.",
        }),
        _ => json!({
            "state": "held",
            "draft": draft.id,
            "to": draft.spoken_place(),
            "workspace": draft.workspace,
            "why": draft.why,
            "next": "It waits on its card in Desk, where the person sends, edits or discards it. Tell them it's there; don't post it another way or draft it again.",
        }),
    }
}

/// Puts `draft`'s card in its agent's Desk DM with its person: quiet while
/// it waits and the person's Needs you list carries it, its item's popup
/// being the one alert.
async fn card(state: &GatewayState, draft: &Draft) {
    let Some(agent) = state.registry.get(&draft.agent) else {
        return;
    };
    let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
    let delivery = Delivery::draft(DeliveryKind::Notice, line(draft), draft.id);
    let delivery = match draft.state == DraftState::Held && crate::desk_crew::carried(&agent).await
    {
        true => delivery.stamped(Stamp::QUIET),
        false => delivery,
    };
    if let Err(e) = deliver(&agent, &draft.person, &dm, delivery).await {
        tracing::warn!(draft = %draft.id, error = %e, "a Slack draft's card wasn't put in Desk");
    }
}

/// The boss conversation the turn running here is, when it is one.
async fn boss_turn(state: &GatewayState) -> Option<uuid::Uuid> {
    let bosses = state.boss.as_ref()?;
    crate::boss::this_turns(bosses.store.as_ref())
        .await
        .ok()
        .flatten()
        .map(|c| c.id)
}

/// `agent` asks to post `asked` for the person its turn runs for: kept as
/// a draft on its card, or posted at once where their rule lets it. What
/// the agent is told, timed from `started`.
pub(super) async fn ask_to_post(agent: &str, asked: Asked, started: Instant) -> ToolResult {
    let ms = || started.elapsed().as_millis() as u64;
    let Some(person) = crate::desk_jobs::current_person() else {
        return ToolResult::failure(
            "Slack is posted to for the person you work for, in their conversation or job.",
            ms(),
        );
    };
    let (Some(reader), Some(state)) = (installed(), crate::boss_links::tools::hub()) else {
        return ToolResult::failure("Posting to Slack needs Desk and this hub's Postgres.", ms());
    };
    let all = crate::desk_connections::installed()
        .map(|c| c.slack_workspaces(&person, Some(agent)))
        .unwrap_or_default();
    let bots = HubBots(state.slack.get().cloned());
    let name = crate::desk_surface::person_name(state.identity_store.as_ref(), &person);
    let asked = Asked {
        boss: boss_turn(&state).await,
        ..asked
    };
    match reader
        .drafted(
            &bots,
            &person,
            agent,
            all,
            asked,
            clean_turn(),
            name.as_deref(),
        )
        .await
    {
        Ok(draft) => {
            card(&state, &draft).await;
            after(&state, &draft).await;
            ToolResult::success(told(&draft), ms())
        }
        Err(why) => ToolResult::failure(why, ms()),
    }
}

#[async_trait]
impl Tool for DraftTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Post a message in Slack for the person. voice \"person\" (the default) posts as them with their own sign-in, marked \"Desk, on <their name>'s behalf\"; voice \"agent\" posts as you with your own Slack bot. Give `channel` (a conversation's id from slack.search, or a chosen channel's #name) or `to` (a person's Slack user id), and `thread_ts` to reply in a thread. The message waits on a card in Desk where the person sends, edits or discards it, unless they let you post to that place without asking. Never put another person's words in it as if they were the person's own."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "voice": { "type": "string", "enum": ["person", "agent"], "description": "Who it is from: the person (default) or you, with your own Slack bot" },
                "workspace": { "type": "string", "description": "The workspace's name or team id (slack.workspaces), or your bot's workspace" },
                "channel": { "type": "string", "description": "A conversation's id, or a chosen channel's #name" },
                "to": { "type": "string", "description": "A person's Slack user id, for a direct message" },
                "thread_ts": { "type": "string", "description": "The thread's first message's ts, to reply in it" },
                "text": { "type": "string", "description": "The message, in Slack's markup" }
            },
            "required": ["text"]
        })
    }

    fn soft_deadline(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }

    fn surface_effect(&self, _input: &Value) -> Option<SurfaceEffect> {
        Some(kept_in_desk())
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        Some(Reach::Stays)
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let input: Input = match serde_json::from_value(input) {
            Ok(input) => input,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("invalid arguments: {e}"),
                    started.elapsed().as_millis() as u64,
                ))
            }
        };
        let asked = Asked {
            voice: input.voice,
            workspace: input.workspace,
            channel: input.channel,
            to: input.to,
            thread_ts: input.thread_ts,
            text: input.text,
            boss: None,
        };
        Ok(ask_to_post(&self.agent, asked, started).await)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn draft(state: DraftState) -> Draft {
        let at = chrono::Utc::now();
        Draft {
            id: uuid::Uuid::nil(),
            person: "ann".into(),
            agent: "lattice".into(),
            voice: Voice::Person,
            team: "T1".into(),
            workspace: "Acme".into(),
            bot: None,
            boss: None,
            channel: Some("C0OPS".into()),
            target: "C0OPS".into(),
            target_name: "#ops".into(),
            direct: false,
            thread_ts: None,
            quote: None,
            text: "hi".into(),
            state,
            why: None,
            sent_ts: None,
            permalink: None,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn the_card_line_and_the_agents_answer_say_what_came_of_it() {
        assert_eq!(
            line(&draft(DraftState::Held)),
            "A message to #ops in Acme, as you, waits for your OK."
        );
        assert!(line(&draft(DraftState::Sent)).starts_with("Posted to #ops in Acme, as you"));
        let agent = Draft {
            voice: Voice::Agent,
            ..draft(DraftState::Held)
        };
        assert!(line(&agent).contains("as lattice"));
        assert_eq!(told(&draft(DraftState::Held))["state"], "held");
        assert_eq!(told(&draft(DraftState::Sent))["state"], "sent");
        assert_eq!(told(&draft(DraftState::Unsure))["state"], "unsure");
    }

    #[test]
    fn a_draft_is_kept_in_desk_so_no_gate_asks_before_it() {
        let tool = DraftTool {
            agent: "lattice".into(),
        };
        let input = json!({ "channel": "C0OPS", "text": "hi" });
        let effect = tool.surface_effect(&input).unwrap();
        assert_eq!(effect.destination(), None);
        assert!(matches!(
            effect,
            SurfaceEffect::Writes { ref platform, .. } if platform == DESK_PLATFORM
        ));
        assert_eq!(tool.reach(&input), Some(Reach::Stays));
        assert!(!workforce_core::connector::writes(NAME, None));
        assert!(!clean_turn(), "no guard is no clean turn");
    }

    /// A skill's Slack post in the person's own conversation is kept as a
    /// draft, even where they let the agent post at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skills_post_is_kept_as_a_draft() {
        use crate::slack_reading::sending::{posts_now, Rule};
        use workforce_wasm_runtime::types::SkillToolInvoker;
        struct Posts;
        #[async_trait]
        impl Tool for Posts {
            fn name(&self) -> &str {
                NAME
            }
            fn description(&self) -> &str {
                ""
            }
            fn input_schema(&self) -> Value {
                json!({ "type": "object" })
            }
            fn surface_effect(&self, _: &Value) -> Option<SurfaceEffect> {
                Some(kept_in_desk())
            }
            async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
                let sent = posts_now(Rule::Send, clean_turn(), "#ops", "Acme").unwrap();
                Ok(ToolResult::success(json!({ "sent": sent }), 0))
            }
        }
        let tools = Arc::new(workforce_agent::tools::registry::ToolRegistry::new());
        tools.register(Arc::new(Posts));
        let invoker = crate::wasm_tool_invoker::tests::invoker_with(tools);
        let posted = crate::wasm_tool_invoker::tests::in_a_skill_of("desk", move || {
            invoker.invoke(
                &crate::wasm_tool_invoker::tests::ctx(),
                &crate::wasm_tool_invoker::tests::permission(NAME, &[]),
                &json!({ "channel": "C0OPS", "text": "hi" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(posted["output"], json!({ "sent": false }), "{posted}");
    }

    #[test]
    fn neither_gate_asks_before_a_draft_even_once_slack_was_read() {
        let tool = DraftTool {
            agent: "lattice".into(),
        };
        asks_nothing_before(&tool, &json!({ "channel": "C0OPS", "text": "ship it" }));
    }

    /// Neither the content guard, in a Desk turn Slack was read in, nor the
    /// surface gate asks before `tool` is called with `input`: its card, in
    /// the conversation the turn is in, is the one ask.
    pub(crate) fn asks_nothing_before(tool: &dyn Tool, input: &Value) {
        use workforce_agent::security::monitor::{Call, ContentGuard, ContentScope};
        use workforce_agent::tools::dispatch::{apply_surface_gate, Kept};
        use workforce_common::channels::desk::DeskScope;
        use workforce_core::policy::{PolicyDecision, PolicyResponse};

        let effect = tool.surface_effect(input);
        let guard = ContentGuard::new(ContentScope::delivering_to(Some("D0DESK")));
        guard.on_untrusted_content("slack.history");
        assert!(guard.armed().is_some());
        for (fully, own) in [(false, false), (true, false), (false, true)] {
            let call = Call {
                here: Some("D0DESK"),
                ..Call::new(tool.name(), input, effect.as_ref())
            }
            .told_by(tool)
            .acting_fully(fully)
            .acting_on_its_own(own);
            assert_eq!(guard.check_call(&call), None, "fully {fully}, own {own}");
        }
        let allowed = || PolicyResponse {
            decision: PolicyDecision::Allow,
            matched_rule: None,
            evaluation_time_us: 0,
        };
        let desk = |attended| DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
            owner: "ann".into(),
            attended,
            relayed: false,
            relayed_by: None,
        };
        for scope in [Some(desk(true)), Some(desk(false)), None] {
            for asks_nothing in [false, true] {
                let gated = apply_surface_gate(
                    allowed(),
                    effect.as_ref(),
                    scope.as_ref(),
                    input,
                    asks_nothing,
                    || Kept::NotYet,
                );
                assert!(
                    matches!(gated.decision, PolicyDecision::Allow),
                    "{scope:?} {asks_nothing}"
                );
            }
        }
    }
}
