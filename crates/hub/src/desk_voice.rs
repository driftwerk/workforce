//! `voice.speed`: an agent speaks to the person faster or slower in Desk
//! when they ask it to ("slower", "fala mais devagar", "normal speed").
//!
//! How fast an agent speaks is the person's Desk setting, kept for that
//! agent's voice and shown with it in Settings. The hub carries the call to
//! their Desk ([`crate::desk_jobs`], at `/api/me/desk-voice-jobs`), which
//! sets it and answers with the speed before and now. Desk reads the speed
//! as it says each part of a reply, so what the agent says after the call
//! is already heard at the new speed.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use serde_json::{json, Value};
use workforce_agent::tools::{Tool, ToolResult};

use crate::desk_jobs::{Errand, Jobs};
use crate::gateway::GatewayState;

pub const NAME: &str = "voice.speed";

/// The slowest and fastest Desk speaks an agent's replies, as multiples of
/// the voice's own pace.
const SLOWEST: f64 = 0.5;
const FASTEST: f64 = 1.5;

pub static ERRAND: Errand = Errand {
    path: "/api/me/desk-voice-jobs",
    what: "voice",
    no_person: "How fast you speak is set for a person, from their conversation with you.",
    taken: "Desk took this but didn't answer in time; it may have changed your speed.",
};

static JOBS: OnceLock<Arc<Jobs>> = OnceLock::new();

/// The hub's one queue of voice calls.
pub fn jobs() -> Arc<Jobs> {
    Arc::clone(JOBS.get_or_init(|| Arc::new(Jobs::new(&ERRAND))))
}

/// The routes the person's Desk takes and answers voice calls on.
pub fn router(state: Arc<GatewayState>) -> Router {
    crate::desk_jobs::router(state, jobs())
}

const DESCRIPTION: &str = "Change how fast you speak to the person in Desk, when they ask you to \
speak slower or faster, or at your normal speed, in any language (\"slower\", \"fala mais \
devagar\", \"normal speed\"). Give `change`, slower or faster, for a step from how fast you speak \
now, or `speed`, from 0.5 to 1.5 (1 is your voice's normal pace). Desk keeps it for your voice \
until it is changed again, shows it in their settings, and answers with your speed before and \
now. What you say after it is already heard at the new speed: tell them in a few words.";

/// What a call asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Asked {
    Speed(f64),
    Change(Step),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Slower,
    Faster,
}

impl Asked {
    /// What `input` asks for, or what is wrong with it.
    fn parse(input: &Value) -> Result<Self, String> {
        let given = |key| input.get(key).filter(|v| !v.is_null());
        match (given("speed"), given("change")) {
            (Some(speed), None) => speed
                .as_f64()
                .filter(|s| (SLOWEST..=FASTEST).contains(s))
                .map(Self::Speed)
                .ok_or_else(|| format!("speed must be a number from {SLOWEST} to {FASTEST}.")),
            (None, Some(change)) => match change.as_str().map(str::trim) {
                Some("slower") => Ok(Self::Change(Step::Slower)),
                Some("faster") => Ok(Self::Change(Step::Faster)),
                _ => Err("change must be slower or faster.".into()),
            },
            (Some(_), Some(_)) => Err("Give speed or change, not both.".into()),
            (None, None) => Err("Give speed, or change: slower or faster.".into()),
        }
    }

    /// The call as Desk is handed it.
    fn input(self) -> Value {
        match self {
            Self::Speed(speed) => json!({ "speed": speed }),
            Self::Change(Step::Slower) => json!({ "change": "slower" }),
            Self::Change(Step::Faster) => json!({ "change": "faster" }),
        }
    }
}

/// `voice.speed`, for one agent.
pub struct SpeedTool {
    agent: String,
}

/// Registers `voice.speed` for `service`, on every hub: a hub agent's voice
/// is set in the person's Desk as a local one's is.
pub fn register(service: &crate::serve::AgentService) {
    if !service.tools.has(NAME) {
        service.tools.register(Arc::new(SpeedTool {
            agent: service.agent_id.as_str().to_string(),
        }));
    }
}

#[async_trait]
impl Tool for SpeedTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "change": {
                    "type": "string",
                    "enum": ["slower", "faster"],
                    "description": "A step slower or faster than you speak now"
                },
                "speed": {
                    "type": "number",
                    "minimum": SLOWEST,
                    "maximum": FASTEST,
                    "description": "How fast to speak: 1 is your voice's normal pace"
                }
            }
        })
    }

    /// Nothing on this computer changes: Desk keeps the person's setting.
    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    fn soft_deadline(&self) -> Option<Duration> {
        Some(crate::desk_jobs::SOFT_DEADLINE)
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        Ok(match Asked::parse(&input) {
            Ok(asked) => jobs().call(&self.agent, "speed", asked.input()).await,
            Err(e) => ToolResult::failure(e, 0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk_jobs::Answer;
    use workforce_agent::runner::{CURRENT_SESSION_ID, CURRENT_USER_ID};

    fn tool() -> SpeedTool {
        SpeedTool {
            agent: "sarah".into(),
        }
    }

    #[test]
    fn a_call_asks_for_a_speed_or_a_step_and_nothing_else() {
        let parse = |v: Value| Asked::parse(&v);
        assert_eq!(parse(json!({ "speed": 0.75 })), Ok(Asked::Speed(0.75)));
        assert_eq!(parse(json!({ "speed": 1 })), Ok(Asked::Speed(1.0)));
        assert_eq!(
            parse(json!({ "change": " slower " })),
            Ok(Asked::Change(Step::Slower))
        );
        assert_eq!(
            parse(json!({ "change": "faster", "speed": null })),
            Ok(Asked::Change(Step::Faster))
        );
        for wrong in [
            json!({}),
            json!({ "speed": 0.4 }),
            json!({ "speed": 1.6 }),
            json!({ "speed": "slow" }),
            json!({ "change": "normal" }),
            json!({ "change": 1 }),
            json!({ "speed": 1, "change": "slower" }),
        ] {
            assert!(parse(wrong.clone()).is_err(), "{wrong}");
        }
        assert_eq!(Asked::Speed(0.8).input(), json!({ "speed": 0.8 }));
        assert_eq!(
            Asked::Change(Step::Slower).input(),
            json!({ "change": "slower" })
        );
    }

    #[tokio::test]
    async fn a_wrong_call_is_refused_before_desk_is_asked() {
        const PERSON: &str = "0b9d7d8e-1c2f-4a3b-9e4d-5f6a7b8c9d0e";
        let r = CURRENT_USER_ID
            .scope(PERSON.into(), tool().execute(json!({ "speed": 3 })))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(r.error.unwrap().contains("0.5 to 1.5"));
        assert!(jobs().take(PERSON).is_empty());
    }

    #[tokio::test]
    async fn the_persons_desk_is_asked_and_its_answer_is_the_result() {
        const PERSON: &str = "4a5b6c7d-8e9f-4a0b-8c1d-2e3f4a5b6c7d";
        let calling = tokio::spawn(CURRENT_USER_ID.scope(
            PERSON.into(),
            CURRENT_SESSION_ID.scope("dm-1".into(), async {
                tool().execute(json!({ "change": "slower" })).await
            }),
        ));
        let handed = jobs().next(PERSON, Duration::from_secs(5)).await;
        assert_eq!(handed.len(), 1);
        let job = &handed[0];
        assert_eq!(
            (
                job.kind.as_str(),
                job.agent.as_str(),
                job.session.as_deref()
            ),
            ("speed", "sarah", Some("dm-1"))
        );
        assert_eq!(job.input, json!({ "change": "slower" }));
        assert!(jobs().answer(
            PERSON,
            job.id,
            Answer {
                ok: true,
                body: json!({ "speed": 0.85, "was": 1 })
            }
        ));
        let r = calling.await.unwrap().unwrap();
        assert!(r.success);
        assert_eq!(r.output, json!({ "speed": 0.85, "was": 1 }));
    }

    #[tokio::test]
    async fn the_hub_hands_a_persons_desk_its_voice_calls() {
        use crate::remote_mcp::testing::{fixture_with_devices, pair_device};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;
        use workforce_identity::store::IdentityStore;
        use workforce_identity::types::{Identity, IdentityRole};
        let (fx, devices) = fixture_with_devices(false);
        let mut ann = Identity::new("Ann", IdentityRole::Member);
        fx.identities.create(&ann).unwrap();
        let (_, desk) = pair_device(&fx, &devices, &mut ann, "Ann's Mac");
        let ask = Request::get(format!("{}?wait=0", ERRAND.path))
            .header("authorization", format!("Bearer {desk}"))
            .body(Body::empty())
            .unwrap();
        let response = crate::gateway::router(Arc::clone(&fx.state))
            .oneshot(ask)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn the_tool_changes_nothing_on_this_computer() {
        assert_eq!(
            tool().effect(&json!({})),
            workforce_core::computer::Effect::None
        );
    }
}
