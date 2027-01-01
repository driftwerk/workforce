//! What a running turn has of the messages it was offered from phones. One
//! waits in the turn's inbox until its run looks, so whether its phone may
//! still speak into the turn is looked at as the run takes it in, and once
//! more before an end that didn't go through the run's answer keeps it. One
//! that may not is neither shown to a model nor kept: its sender, waiting
//! for the turn to end, then says it in a turn of its own or is told why
//! not ([`super::phone_said`]). What the person typed is always let in.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use uuid::Uuid;
use workforce_agent::runner::Intake;
use workforce_desk::phone::speaking;

use super::deliver::phone_of;
use crate::hub_core::live_turns::{Heard, HeardLog};
use crate::serve::AgentService;

/// How long the looks at what a turn leaves may take in all: well within
/// what the turn holds its session for while its follow-ups are kept
/// ([`crate::hub_core::live_turns::SETTLE_WAIT`]).
const LOOKED_WITHIN: Duration = Duration::from_secs(4);

/// A turn's, over what it `heard`.
#[derive(Clone)]
pub(crate) struct PhoneIntake {
    service: Arc<AgentService>,
    heard: HeardLog,
}

/// The phone `heard` came from, if one.
fn from_phone(heard: &Heard) -> Option<Uuid> {
    heard.external_id.as_deref().and_then(phone_of)
}

impl PhoneIntake {
    pub(crate) fn of(service: &Arc<AgentService>, heard: HeardLog) -> Self {
        Self {
            service: Arc::clone(service),
            heard,
        }
    }

    pub(crate) fn heard(&self) -> &HeardLog {
        &self.heard
    }

    /// Asked as the turn's run takes a message in.
    pub(crate) fn hook(&self) -> Intake {
        let intake = self.clone();
        Arc::new(move |id: &str, words: &str| {
            let (intake, id, words) = (intake.clone(), id.to_string(), words.to_string());
            async move { intake.takes(&id, &words).await }.boxed()
        })
    }

    /// Whether `phone` may speak into the agent's running turn now, as it
    /// must to be offered to it.
    async fn may_steer(&self, phone: Uuid) -> bool {
        let Some((crew, service)) = super::for_agent(&self.service) else {
            return false;
        };
        let reaches = crew.phone_reaches(&service, phone).await;
        reaches.is_ok_and(|allowed| allowed.may_run)
    }

    /// Whether the turn may have the message `id` that says `words`, looked
    /// at now; one it was refused before stays refused. The first time it
    /// may, a boss's picture has them as the person's.
    async fn takes(&self, id: &str, words: &str) -> bool {
        let Some(phone) = phone_of(id) else {
            return true;
        };
        let before = self.heard.lets(id);
        let lets = before != Some(false) && self.may_steer(phone).await;
        self.heard.judged(id, lets);
        if lets && before.is_none() {
            self.pictured(phone, words).await;
        }
        lets
    }

    async fn pictured(&self, phone: Uuid, words: &str) {
        let Some((crew, service)) = super::for_agent(&self.service) else {
            return;
        };
        let agent = service.agent_id.as_str();
        if crew.overseer_named(agent).is_some() {
            speaking(Some(phone), async {
                crew.picture_person_told(agent, words);
            })
            .await;
        }
    }

    /// What the turn leaves to be kept, taken out of what it heard, each
    /// phone's message looked at first. One not looked at within
    /// [`LOOKED_WITHIN`], or that came since, isn't kept, and is one the turn
    /// may not have: its sender says it again.
    pub(crate) async fn left(&self) -> Vec<Heard> {
        let mut may = Vec::new();
        let looks = async {
            for heard in self.heard.so_far() {
                let Some(id) = heard.external_id.filter(|id| phone_of(id).is_some()) else {
                    continue;
                };
                if self.takes(&id, &heard.text).await {
                    may.push(id);
                }
            }
        };
        if tokio::time::timeout(LOOKED_WITHIN, looks).await.is_err() {
            tracing::warn!(agent_id = %self.service.agent_id, "what phones said into a turn couldn't all be looked at as it ended");
        }
        let (left, unkept): (Vec<Heard>, Vec<Heard>) =
            self.heard.take().into_iter().partition(|heard| {
                let id = heard.external_id.as_ref();
                from_phone(heard).is_none() || id.is_some_and(|id| may.contains(id))
            });
        for id in unkept
            .iter()
            .filter_map(|heard| heard.external_id.as_deref())
        {
            self.heard.judged(id, false);
        }
        left
    }

    /// Of `words`, waiting on the turn, those a model other than the turn's
    /// may read now.
    pub(crate) async fn readable(&self, words: Vec<Heard>) -> Vec<Heard> {
        let mut readable = Vec::with_capacity(words.len());
        for heard in words {
            match (from_phone(&heard), &heard.external_id) {
                (Some(phone), Some(id)) if !self.may_steer(phone).await => {
                    self.heard.judged(id, false);
                }
                _ => readable.push(heard),
            }
        }
        readable
    }
}
