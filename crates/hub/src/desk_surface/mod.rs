//! Desk, the desktop app, as a surface of the hub: what an agent is told
//! about a Desk turn and who it is for, delivering to a Desk conversation
//! outside a turn, and the hub link a Desk drains its conversations by.

#[cfg(feature = "postgres")]
mod close;
mod context;
mod deliver;
pub(crate) mod edit;
#[cfg(feature = "postgres")]
pub(crate) mod link;
mod notice;
mod retarget;
pub(crate) mod room_view;
mod surface;

use workforce_common::channels::desk::DeskTurn;
use workforce_common::trust::TrustLevel;

#[cfg(feature = "postgres")]
pub(crate) use close::{close, is_room, message_in_chain};
pub(crate) use context::{desk_context, person_name};
pub(crate) use deliver::{
    deliver, deliver_as, deliver_file, post_id, posted, resumed, save_on_head, signal, Delivered,
    Delivery, Once, Outbox, Stamp,
};
pub(crate) use notice::{in_conversation, notice};
pub(crate) use retarget::retarget;
pub(crate) use surface::DeskSurface;

/// What a crew check-in's prompt starts with: the person never typed it, so
/// the DM's history leaves it out.
pub(crate) const CHECK_IN: &str = "[Desk check-in]";

/// User-role rows the hub writes for the model, never typed by anyone: a
/// rolled-over thread's carry-over, compaction's orientation note, the
/// overflow notes the runner leaves when it drops context, and a crew
/// check-in.
const HUB_NOTES: &[&str] = &[
    workforce_agent::rollover::CARRYOVER_PREFIX,
    "[System note:",
    "[SYSTEM]",
    CHECK_IN,
];

/// Whether `text`, already trimmed, is a note the hub wrote ([`HUB_NOTES`]).
pub(crate) fn hub_note(text: &str) -> bool {
    HUB_NOTES.iter().any(|note| text.starts_with(note))
}

/// Whether `entry` is something the person said: a user row that is no
/// tool's, no note the hub wrote, and not another agent's hand-off.
pub(crate) fn persons(entry: &workforce_common::session::TranscriptEntry) -> bool {
    entry.role == workforce_common::session::MessageRole::User
        && entry.tool_metadata.is_none()
        && !hub_note(entry.content.trim())
        && !entry.desk.as_ref().is_some_and(|mark| {
            matches!(
                mark.speaker,
                Some(workforce_common::channels::desk::DeskSpeaker::Agent { .. })
            )
        })
}

/// The hub's surface allow list, where it keeps one: what each person
/// always allows an agent to write to from their Desk turns.
pub(crate) fn allows() -> Option<std::sync::Arc<dyn workforce_agent::tools::dispatch::SurfaceAllows>>
{
    #[cfg(feature = "postgres")]
    {
        crate::surface_allows::installed()
    }
    #[cfg(not(feature = "postgres"))]
    {
        None
    }
}

/// What a call that sets up delivery to a Slack channel it names (a job's
/// result, a workflow's status) does to its surface: writes there, so an
/// attended Desk turn asks before it is set up, as it asks before a post.
pub(crate) fn delivers_to_slack(
    input: &serde_json::Value,
) -> Option<workforce_agent::tools::SurfaceEffect> {
    input["channel_id"]
        .as_str()
        .filter(|channel| !channel.trim().is_empty())
        .map(|channel| workforce_agent::tools::SurfaceEffect::Writes {
            platform: "slack".to_string(),
            destination: channel.to_string(),
        })
}

/// A message's text as a live channel sends it: secret markers as previews,
/// credentials redacted.
pub(crate) fn shown(content: &str) -> String {
    let rendered = workforce_common::secret_marker::render_markers_as_preview(content);
    match workforce_common::security_scanner::contains_credentials(&rendered) {
        true => workforce_common::security_scanner::redact_credentials(&rendered),
        false => rendered,
    }
}

/// Where output a run sets up to come later goes, stamped when the job,
/// heartbeat check or workflow run is made: the voice bridge a spoken turn
/// came from, else the Desk conversation the run answers to. `None` leaves
/// it to Slack, as before either existed.
///
/// Reads the per-turn task-locals, never the session: one session is shared
/// by every surface a person uses with an agent, so its flags say what one
/// of the person's turns was, not what this one is. The stamp is permanent
/// and invisible, so it has to be right; whether the surface is reachable
/// is decided when the output is delivered.
pub(crate) fn origin() -> Option<workforce_common::delivery::DeliveryTarget> {
    workforce_agent::runner::CURRENT_VOICE_CHANNEL
        .try_with(Clone::clone)
        .ok()
        .filter(|channel| !channel.is_empty())
        .map(workforce_common::delivery::DeliveryTarget::voice)
        .or_else(|| {
            workforce_agent::runner::current_desk()
                .map(|scope| workforce_common::delivery::DeliveryTarget::desk(scope.target))
        })
}

/// How the Desk turn `desk` in `session_id` ended: its client's id, and
/// its reply id when an answer was saved under it. A turn answered by a slash
/// command, refused by the budget or stopped saved none. `ran`: the text the
/// turn ran, where it ran at all (a refused turn ran nothing); a command
/// there is said to be one, so the Desk settles it without a kept copy.
pub(crate) fn turn_end(
    service: &crate::serve::AgentService,
    session_id: &str,
    desk: &workforce_common::channels::desk::DeskTurnContext,
    ran: Option<&str>,
) -> workforce_common::channels::desk::TurnEnd {
    let saved = service
        .sessions
        .get(session_id)
        .ok()
        .flatten()
        .is_some_and(|session| session.messages.iter().any(|m| m.id == desk.reply_id));
    // A command saves no answer: a near miss sent with files went to the
    // agent, which did.
    let command = !saved && ran.is_some_and(|text| crate::commands::parse_command(text).is_some());
    workforce_common::channels::desk::TurnEnd {
        turn_ref: desk.turn_ref.clone(),
        reply_id: saved.then(|| desk.reply_id.clone()),
        command,
    }
}

/// The trust a turn runs at: another agent's hand-off is that agent's
/// output, not the person's, so it is held to [`TrustLevel::Paired`] and
/// scanned as such.
pub(crate) fn hand_off_trust(
    desk: Option<&DeskTurn>,
    trust: Option<TrustLevel>,
) -> Option<TrustLevel> {
    match desk {
        Some(turn) if turn.is_hand_off() => {
            Some(trust.unwrap_or(TrustLevel::Owner).min(TrustLevel::Paired))
        }
        _ => trust,
    }
}

/// Why a turn isn't run: another agent's hand-off that reads as one of the
/// hub's commands, which run as the person (a `cmd: secret` in it would be
/// kept as theirs). Only the person runs them.
pub(crate) fn hand_off_refused(desk: Option<&DeskTurn>, content: &str) -> Option<&'static str> {
    let command = [false, true]
        .into_iter()
        .any(|with_files| crate::commands::command_of(content, with_files).is_some());
    (command && desk.is_some_and(DeskTurn::is_hand_off)).then_some(HAND_OFF_COMMAND)
}

/// What a hand-off that reads as a command is told.
const HAND_OFF_COMMAND: &str =
    "Another agent's hand-off never runs one of Desk's commands: only the person does.";

/// The sessions of `owner`'s threads of the DM in `store`, at most
/// `limit` of those last written to: each thread's conversation is a
/// session of its own on its channel, rolled-over ones included.
pub(crate) fn dm_threads(
    store: &dyn workforce_common::session::SessionStore,
    owner: &str,
    limit: usize,
) -> eyre::Result<Vec<workforce_common::session::Session>> {
    let on = workforce_core::desk::DESK_THREAD_PREFIX.trim_end_matches(':');
    Ok(store
        .list_for_owner_on(owner, on, limit)?
        .into_iter()
        .filter(|s| workforce_core::desk::dm_thread_parent(&s.channel).is_some())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::channels::desk::{DeskPlace, DeskSpeaker};

    #[test]
    fn setting_up_delivery_to_a_named_slack_channel_writes_there() {
        assert_eq!(
            delivers_to_slack(&serde_json::json!({"action": "create", "channel_id": "C_OPS"}))
                .and_then(|effect| effect.destination())
                .map(|to| (to.platform, to.target)),
            Some(("slack".to_string(), "c_ops".to_string()))
        );
        for named_none in [
            serde_json::json!({"action": "create"}),
            serde_json::json!({"action": "create", "channel_id": " "}),
        ] {
            assert_eq!(delivers_to_slack(&named_none), None);
        }
    }

    fn from(speaker: DeskSpeaker) -> DeskTurn {
        DeskTurn {
            place: DeskPlace::Dm { thread: None },
            speaker,
            hop: 1,
            context: Vec::new(),
            message: None,
            spoken: false,
            voice: None,
            members: Vec::new(),
            edit: None,
            starts_thread: false,
        }
    }

    #[tokio::test]
    async fn what_a_run_sets_up_goes_to_the_voice_bridge_then_desk_then_slack() {
        use workforce_agent::runner::{with_desk, CURRENT_VOICE_CHANNEL};
        use workforce_common::channels::desk::{DeskScope, DeskTarget};
        use workforce_common::delivery::DeliveryTarget;
        let desk = || {
            Some(DeskScope {
                target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
                attended: true,
                relayed: false,
                relayed_by: None,
                owner: "person-1".into(),
            })
        };
        assert_eq!(origin(), None);
        assert_eq!(
            with_desk(desk(), async { origin() }).await,
            Some(DeliveryTarget::desk(DeskTarget::of_turn(
                &DeskPlace::Dm { thread: None },
                "desk",
                None,
                false
            )))
        );
        let spoken = CURRENT_VOICE_CHANNEL
            .scope("voice-pe".into(), with_desk(desk(), async { origin() }))
            .await;
        assert_eq!(spoken, Some(DeliveryTarget::voice("voice-pe".into())));
    }

    #[test]
    fn a_hand_off_runs_no_higher_than_paired() {
        let hand_off = from(DeskSpeaker::Agent {
            name: "helper".into(),
        });
        let person = from(DeskSpeaker::Person);
        assert_eq!(
            hand_off_trust(Some(&hand_off), Some(TrustLevel::Owner)),
            Some(TrustLevel::Paired)
        );
        assert_eq!(
            hand_off_trust(Some(&hand_off), None),
            Some(TrustLevel::Paired)
        );
        assert_eq!(
            hand_off_trust(Some(&hand_off), Some(TrustLevel::Untrusted)),
            Some(TrustLevel::Untrusted)
        );
        assert_eq!(
            hand_off_trust(Some(&person), Some(TrustLevel::Owner)),
            Some(TrustLevel::Owner)
        );
        assert_eq!(hand_off_trust(None, None), None);
    }

    #[test]
    fn a_hand_off_never_runs_a_command() {
        let hand_off = from(DeskSpeaker::Agent {
            name: "helper".into(),
        });
        let person = from(DeskSpeaker::Person);
        let secret = "cmd: secret bank_key x";
        assert_eq!(
            hand_off_refused(Some(&hand_off), secret),
            Some(HAND_OFF_COMMAND)
        );
        assert_eq!(
            hand_off_refused(Some(&hand_off), "/new"),
            Some(HAND_OFF_COMMAND)
        );
        assert_eq!(
            hand_off_refused(Some(&hand_off), "Here's what I found."),
            None
        );
        assert_eq!(hand_off_refused(Some(&person), secret), None);
        assert_eq!(hand_off_refused(None, secret), None);
    }
}
