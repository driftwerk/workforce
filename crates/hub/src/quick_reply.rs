//! A quick reply to what the person writes while an agent works (DW-1098).
//! Their words never stop the turn: they join it, to be taken in at its next
//! step and answered between its calls. When the turn can't take them soon,
//! busy in a long tool or model call, the agent's light model answers them
//! from the conversation so far, delivered as a quick reply, and the turn
//! still takes them in. Watched on the replica running the turn, for as long
//! as it runs; what the person wrote is kept with the turn as any follow-up.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use workforce_agent::llm::provider::with_reasoning_suppressed;
use workforce_agent::llm::types::LlmMessage;
use workforce_agent::runner::with_served_log;
use workforce_common::channels::desk::{DeliveryKind, DeskTarget};
use workforce_common::cost::{CostEntry, TokenCounts};
use workforce_common::session::{MessageRole, SessionMessage};
use workforce_common::subscription::Origin;

use crate::desk_surface::Delivery;
use crate::hub_core::live_turns::{Heard, Untaken};
use crate::serve::{AgentService, Route};

/// How long the person's words may wait untaken on a turn before they are
/// answered quickly.
const QUICK_AFTER: Duration = Duration::from_secs(15);
/// How often a turn's untaken words are looked at.
const LOOK: Duration = Duration::from_secs(3);
/// How much of the conversation so far a quick reply reads: its end.
const CONVERSATION_CHARS: usize = 16_000;
/// The longest quick reply.
const REPLY_TOKENS: u32 = 400;

const SYSTEM: &str = "You are an assistant in the middle of a longer piece of work for the \
person in this conversation. That work carries on without you, and it will take in what they \
just wrote. Reply to them now, in one to three sentences, from the conversation so far: answer \
what it already answers, and where the answer needs the work still under way, say so plainly. \
Never claim anything was done that the conversation doesn't show done, never promise to stop, \
and ask nothing back.";

/// What of a follow-up the person wrote, if anything.
pub(crate) type PersonWords = Arc<dyn Fn(&Heard) -> Option<String> + Send + Sync>;

/// Where a turn's quick replies go: the person it answers and their
/// conversation, as it stands when a reply is due, and what of each
/// follow-up handed to the turn they wrote.
#[derive(Clone)]
pub(crate) struct QuickTo {
    pub(crate) service: Arc<AgentService>,
    pub(crate) person: String,
    pub(crate) target: Arc<dyn Fn() -> DeskTarget + Send + Sync>,
    pub(crate) words: PersonWords,
}

impl QuickTo {
    /// Quick replies to `person` in the Desk conversation `target` names,
    /// each follow-up being their words.
    pub(crate) fn at(service: Arc<AgentService>, person: &str, target: DeskTarget) -> Self {
        Self {
            service,
            person: person.to_string(),
            target: Arc::new(move || target.clone()),
            words: Arc::new(|heard| Some(heard.text.clone())),
        }
    }

    /// Of what waits on the turn, the person's words, oldest first.
    fn waiting(&self, untaken: &Untaken) -> Vec<Heard> {
        untaken
            .waiting()
            .into_iter()
            .filter_map(|heard| (self.words)(&heard).map(|text| Heard { text, ..heard }))
            .collect()
    }
}

/// Of `waiting`, what is owed a quick reply at `now`: everything not yet
/// `replied` to, once the oldest of it has waited [`QUICK_AFTER`].
fn owed(waiting: &[Heard], replied: &[Heard], now: DateTime<Utc>) -> Vec<Heard> {
    let unreplied: Vec<Heard> = waiting
        .iter()
        .filter(|h| !replied.contains(h))
        .cloned()
        .collect();
    let due = unreplied.first().is_some_and(|oldest| {
        (now - oldest.at)
            .to_std()
            .is_ok_and(|waited| waited >= QUICK_AFTER)
    });
    match due {
        true => unreplied,
        false => Vec::new(),
    }
}

/// Watches what `untaken` says waits on the turn of `session_id` until
/// dropped, and replies quickly through `to` to what has waited too long,
/// once.
pub(crate) fn watch(
    to: QuickTo,
    session_id: String,
    untaken: Untaken,
) -> tokio_util::task::AbortOnDropHandle<()> {
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut tick = tokio::time::interval(LOOK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut replied = Vec::new();
        loop {
            tick.tick().await;
            let words = owed(&to.waiting(&untaken), &replied, Utc::now());
            if words.is_empty() {
                continue;
            }
            replied.extend(words.iter().cloned());
            reply(&to, &session_id, &words).await;
        }
    }))
}

/// Replies quickly through `to` to `words`, waiting on the turn of
/// `session_id`.
async fn reply(to: &QuickTo, session_id: &str, words: &[Heard]) {
    let service = &to.service;
    let conversation = match service.sessions.get(session_id) {
        Ok(session) => session.map(|s| s.messages).unwrap_or_default(),
        Err(e) => {
            tracing::warn!(session_id, error = %format!("{e:#}"), "a quick reply couldn't read its conversation");
            return;
        }
    };
    let Some(text) = answer(service, &to.person, &conversation, words).await else {
        return;
    };
    let delivered = crate::desk_surface::deliver(
        service.as_ref(),
        &to.person,
        &(to.target)(),
        Delivery::text(DeliveryKind::QuickReply, &text),
    )
    .await;
    if let Err(e) = delivered {
        tracing::warn!(session_id, error = %format!("{e:#}"), "a quick reply couldn't be delivered");
    }
}

/// What the person is asked: the end of the conversation so far, and their
/// words waiting on the turn.
fn asked(conversation: &[SessionMessage], words: &[Heard]) -> String {
    let said: Vec<String> = conversation
        .iter()
        .filter(|m| !m.content.trim().is_empty())
        .filter_map(|m| match m.role {
            MessageRole::User => Some(format!("Person: {}", m.content.trim())),
            MessageRole::Assistant => Some(format!("You: {}", m.content.trim())),
            _ => None,
        })
        .collect();
    let so_far = said.join("\n\n");
    let skip = so_far.chars().count().saturating_sub(CONVERSATION_CHARS);
    let tail: String = so_far.chars().skip(skip).collect();
    let new = words
        .iter()
        .map(|h| h.text.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "[The conversation so far]\n{tail}\n\n[What the person just wrote, while you work]\n{new}"
    )
}

/// `service`'s quick reply to `person`'s `words` from `conversation`, on its
/// light model and their plan: none without a route or an answer.
async fn answer(
    service: &AgentService,
    person: &str,
    conversation: &[SessionMessage],
    words: &[Heard],
) -> Option<String> {
    let model = crate::turn_loop::cheap_model(service);
    let messages = [LlmMessage::user(asked(conversation, words))];
    let call = with_served_log(with_reasoning_suppressed(service.llm.create_message(
        Some(SYSTEM),
        &messages,
        &[],
        Some(&model),
        Some(REPLY_TOKENS),
        true,
    )));
    let principal = crate::desk_calls::principal(service, Some(person));
    let (response, served) = service
        .in_background(&principal, Route::Model(Some(&model)), call)
        .await?;
    let response = response
        .inspect_err(|e| tracing::info!(agent = %service.agent_id, error = %format!("{e:#}"), "a quick reply failed"))
        .ok()?;
    service.cost_tracker.record(CostEntry {
        task_type: Some("quick_reply"),
        identity_id: Some(person),
        description: Some("desk:quick_reply"),
        served,
        ..CostEntry::new(
            service.agent_id.as_str(),
            &response.model,
            TokenCounts::from(&response.usage),
            Origin::Interactive,
        )
    });
    response
        .all_text()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(text: &str, at: DateTime<Utc>) -> Heard {
        Heard {
            text: text.into(),
            user: "u1".into(),
            external_id: None,
            at,
        }
    }

    fn secs(n: i64) -> chrono::TimeDelta {
        chrono::TimeDelta::seconds(n)
    }

    #[test]
    fn words_are_owed_a_quick_reply_once_the_oldest_has_waited_long_enough() {
        let t0 = Utc::now();
        let quick = i64::try_from(QUICK_AFTER.as_secs()).unwrap();
        let waiting = [
            heard("how's it going?", t0),
            heard("and the tests?", t0 + secs(5)),
        ];
        assert!(owed(&waiting, &[], t0 + secs(quick - 1)).is_empty());
        assert_eq!(owed(&waiting, &[], t0 + secs(quick)), waiting);
    }

    #[test]
    fn words_replied_to_are_owed_nothing_more_and_newer_ones_wait_their_own_time() {
        let t0 = Utc::now();
        let quick = i64::try_from(QUICK_AFTER.as_secs()).unwrap();
        let first = heard("how's it going?", t0);
        let later = heard("and the tests?", t0 + secs(30));
        let waiting = [first.clone(), later.clone()];
        let replied = [first];
        assert!(owed(&waiting, &replied, t0 + secs(30 + quick - 1)).is_empty());
        assert_eq!(owed(&waiting, &replied, t0 + secs(30 + quick)), [later]);
        assert!(owed(&[], &replied, t0 + secs(1000)).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn words_waiting_on_a_busy_turn_are_replied_to_quickly_in_their_conversation() {
        use workforce_common::channels::desk::DeskPlace;
        use workforce_common::channels::DESK_CHANNEL;
        let dir = tempfile::tempdir().unwrap();
        let (service, _llm) = crate::serve::testing::service_on_mock_llm(dir.path()).await;
        let person = uuid::Uuid::new_v4().to_string();
        let dm = DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false);
        let session = service
            .sessions
            .get_or_create(DESK_CHANNEL, &person, service.agent_id.as_str())
            .unwrap();
        let to = QuickTo::at(Arc::clone(&service), &person, dm);
        reply(&to, &session.id, &[heard("is it out yet?", Utc::now())]).await;

        let kept = service.sessions.get(&session.id).unwrap().unwrap();
        let quick: Vec<&SessionMessage> = kept
            .messages
            .iter()
            .filter(|m| m.desk.as_ref().and_then(|d| d.delivery) == Some(DeliveryKind::QuickReply))
            .collect();
        let [reply] = quick.as_slice() else {
            panic!("{:?}", kept.messages);
        };
        assert_eq!(
            (&reply.role, reply.content.as_str()),
            (&MessageRole::Assistant, "done")
        );
    }

    #[test]
    fn the_model_is_asked_from_the_end_of_the_conversation_and_the_waiting_words() {
        let message = |role, content: &str| SessionMessage {
            role,
            ..SessionMessage::user(content, None, None, None)
        };
        let conversation = [
            message(MessageRole::System, "hidden"),
            message(MessageRole::User, "deploy the hub"),
            message(MessageRole::Assistant, "Deploying now."),
            message(MessageRole::Assistant, "  "),
        ];
        let asked = asked(&conversation, &[heard("is it out yet?", Utc::now())]);
        assert!(!asked.contains("hidden"), "{asked}");
        assert!(
            asked.contains("Person: deploy the hub\n\nYou: Deploying now.\n\n[What the person just wrote, while you work]\nis it out yet?"),
            "{asked}"
        );

        let long = "x".repeat(CONVERSATION_CHARS * 2);
        let asked = super::asked(&[message(MessageRole::User, &long)], &[]);
        assert!(
            asked.chars().count() < CONVERSATION_CHARS + 200,
            "only its end"
        );
    }
}
