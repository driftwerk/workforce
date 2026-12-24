//! What Slack sends, in order, ahead of the dispatch loop: a boss's
//! conversation may be had in a DM's thread, and what its person does there
//! is kept for the boss ([`crate::boss::slack`]) before the next event is
//! read, never waiting behind another person's turn. A stopping hub still
//! keeps it. What isn't a boss's goes on to the dispatch loop as it came.

use super::*;
use crate::boss::slack::{At, Bound, Change};
use workforce_common::channels::SharedFile;

/// What the loop ahead of the dispatch loop reads of the hub, as the dispatch loop does.
pub(super) struct Threads {
    pub registry: Arc<AgentRegistry>,
    pub bindings: HashMap<String, String>,
    pub dm_routing: DmRoutingConfig,
    pub surfaces: Vec<Arc<dyn ChannelSurface>>,
    pub workspace_surfaces: HashMap<String, Arc<dyn ChannelSurface>>,
    pub workspace_concrete_surfaces: HashMap<String, Arc<SlackSurface>>,
    pub channel_pairing: Option<Arc<ChannelPairingService>>,
    pub access_gate: Arc<crate::access_gate::AccessGate>,
    pub sentinel_config: SentinelConfig,
    pub identity_store: Option<Arc<dyn workforce_identity::store::IdentityStore>>,
    /// Whether `/cc` and its kind open a chat here.
    pub claude_chat: bool,
    /// Which hub task says what a message is answered with, when Slack gives
    /// it to more than one.
    pub claims: Option<Arc<dyn SlackMessageClaimer>>,
    /// The conversations whose boss is waited for.
    pub away: Arc<parking_lot::Mutex<HashMap<uuid::Uuid, Away>>>,
    /// Cancelled once the sockets are closed: what is left is dealt with at
    /// once, asking Slack nothing.
    pub finish: tokio_util::sync::CancellationToken,
}

/// A boss that isn't live, waited for since something was done in its
/// conversation.
#[derive(Default)]
pub(super) struct Away {
    /// What its person can be told through, once something this hub task
    /// answers was done there.
    surface: Option<Arc<dyn ChannelSurface>>,
    /// Whether they were: once is enough.
    told: bool,
    /// Whether anything was done there since its line was last looked at.
    heard: bool,
}

/// How long Slack is given to say whether a sender is from outside, before
/// their message is answered as not kept.
const ORIGIN_WITHIN: Duration = Duration::from_secs(5);

/// The thread `action` was done in, when it is one a boss's conversation
/// could be had in: words in a DM's thread, or a change of a message in one.
fn thread_of(action: &SlackAction) -> Option<At<'_>> {
    let (workspace, channel, user, thread) = match action {
        SlackAction::ProcessMessage {
            workspace_id,
            channel,
            user,
            thread_ts: Some(thread),
            message_ts: Some(_),
            is_dm: true,
            ..
        } => (workspace_id, channel, user, thread),
        SlackAction::MessageChanged {
            workspace_id,
            channel,
            user,
            message_ts,
            thread_ts: Some(thread),
            ..
        } if thread != message_ts => (workspace_id, channel, user, thread),
        SlackAction::MessageDeleted {
            workspace_id,
            channel,
            deleted_ts,
            user: Some(user),
            thread_ts: Some(thread),
            ..
        } if thread != deleted_ts => (workspace_id, channel, user, thread),
        _ => return None,
    };
    // Slack says of a change only its channel: a DM's id begins with a D.
    channel.starts_with('D').then_some(At {
        workspace,
        channel,
        thread,
        user,
    })
}

/// How long an agent that is starting is waited for before its person is
/// told it isn't back.
const BACK_WITHIN: Duration = Duration::from_secs(60);
/// How long another replica, whose boss may be live, has to give what waits
/// before its person is told it isn't back: longer than between two sweeps.
const ELSEWHERE_WITHIN: chrono::Duration =
    chrono::Duration::seconds(if cfg!(test) { 1 } else { 45 });
/// How long after a wait for it another is begun.
const LOOKED_AGAIN: Duration = Duration::from_secs(5);
/// What the person is told once a boss that isn't live hasn't come back.
const NOT_BACK: &str = "_Your boss isn't available right now. What you do here is kept for up to 30 days, and reaches it once it is back._";

impl Threads {
    /// Reads `actions` until there are none, in order, passing on to `rest`
    /// what isn't a boss's.
    pub(super) async fn run(
        self,
        actions: mpsc::Receiver<SlackAction>,
        rest: mpsc::UnboundedSender<SlackAction>,
    ) {
        let mut received = Received::new(actions);
        while let Some(action) = received.next().await {
            if self.kept(&action).await {
                continue;
            }
            if rest.send(action).is_err() {
                return;
            }
        }
    }

    /// Whether `action` was a boss's, so it is dealt with here.
    async fn kept(&self, action: &SlackAction) -> bool {
        let Some(at) = thread_of(action) else {
            return false;
        };
        let Some(crew) = crate::desk_crew::for_registry(&self.registry) else {
            return false;
        };
        // Its boss's whether or not that is live, never the default agent's
        // in its place.
        let agent = resolve_agent_for_slack(
            true,
            at.user,
            at.channel,
            at.workspace,
            &self.bindings,
            &self.dm_routing,
        )
        .unwrap_or_else(|| self.registry.default_id().to_string());
        match action {
            SlackAction::ProcessMessage {
                session_key,
                text,
                body,
                shared,
                message_ts: Some(ts),
                files,
                ..
            } => {
                let with_files = !files.is_empty();
                if self.is_command(text, with_files) || self.is_command(body, with_files) {
                    return false;
                }
                let identities = self.identity_store.as_ref();
                let bound = match crate::boss::slack::bound(&crew, &agent, identities, at).await {
                    Some(bound) => bound,
                    None => return false,
                };
                // Kept whichever hub task hears it, answered by one.
                let surface = match self.answers(at, ts).await {
                    true => self.surface(at),
                    false => None,
                };
                let (bound, identity) = match (bound, self.admitted(at, surface).await) {
                    (_, Err(Refused::Answered)) => return true,
                    (Ok(bound), Ok(identity)) => (bound, identity),
                    (Err(why), Ok(_)) | (_, Err(Refused::Unread(why))) => {
                        say(surface, at, why);
                        return true;
                    }
                };
                let service = self.registry.get(&agent);
                let session_key = match service.zip(identity.as_deref()) {
                    Some((service, person)) => crate::boss_links::slack::session_key_for(
                        &service,
                        at.workspace,
                        at.channel,
                        Some(at.thread),
                        person,
                        session_key.clone(),
                    ),
                    None => session_key.clone(),
                };
                let texts = inbound_texts(
                    text.clone(),
                    body,
                    shared,
                    false,
                    &session_key,
                    workforce_common::secret_marker::SecretSource::Slack {
                        workspace_id: at.workspace.to_string(),
                        channel: at.channel.to_string(),
                        message_ts: ts.clone(),
                        user: identity.unwrap_or_else(|| at.user.to_string()),
                    },
                );
                confirm_captures(
                    &texts.captured,
                    &session_key,
                    at.user,
                    surface,
                    self.workspace_concrete_surfaces.get(at.workspace),
                    at.channel,
                    Some(at.thread.to_string()),
                );
                let files: Vec<SharedFile> = files.iter().map(SharedFile::from).collect();
                let change = Change::Wrote {
                    text: &texts.content,
                    files: &files,
                };
                self.given(bound, at, ts, change, surface).await;
                true
            }
            SlackAction::MessageChanged {
                new_text,
                message_ts,
                edit_ts,
                ..
            } => {
                let Some(edited_at) = edit_ts.as_deref() else {
                    warn!(channel = %at.channel, %message_ts, "a Slack edit came with no ts of its own, so no boss is told of it");
                    return true;
                };
                let text = workforce_common::redact::redact_secrets(new_text);
                let change = Change::Edited {
                    text: &text,
                    at: edited_at,
                };
                self.changed(&crew, &agent, at, message_ts, change).await;
                true
            }
            SlackAction::MessageDeleted {
                deleted_ts,
                event_ts,
                ..
            } => {
                // With no time of its own it is taken as done just now.
                let now = format!("{:.6}", chrono::Utc::now().timestamp_micros() as f64 / 1e6);
                let change = Change::Deleted {
                    at: event_ts.as_deref().unwrap_or(&now),
                };
                self.changed(&crew, &agent, at, deleted_ts, change).await;
                true
            }
            _ => false,
        }
    }

    /// Whether `text` is a command, `/cc` among them where it opens a chat:
    /// the dispatch loop's.
    fn is_command(&self, text: &str, with_files: bool) -> bool {
        crate::commands::command_of(text, with_files).is_some()
            || self.claude_chat
                && crate::commands::command_body(text).is_some_and(|body| {
                    let word = body.split(char::is_whitespace).next().unwrap_or("");
                    crate::claude_code_chat::ChatKind::from_word(word).is_some()
                })
    }

    /// Whether this hub task answers the message `ts` in the thread `at`,
    /// when it is to be: no other has claimed that.
    async fn answers(&self, at: At<'_>, ts: &str) -> bool {
        let Some(claims) = &self.claims else {
            return true;
        };
        let agent = self.bindings.get(at.workspace).map_or("", String::as_str);
        claims
            .try_claim(agent, at.workspace, at.channel, ts)
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, channel = %at.channel, %ts, "Slack claim failed — proceeding fail-open");
                true
            })
    }

    /// Who `at`'s user is, when they are known, once the hub lets them write
    /// to the agent, asking Slack only what it must, and not for long:
    /// everyone else's events wait behind this. What they are told when they
    /// may not is said through `surface`.
    async fn admitted(
        &self,
        at: At<'_>,
        surface: Option<&Arc<dyn ChannelSurface>>,
    ) -> Result<Option<String>, Refused> {
        let thread = Some(at.thread.to_string());
        let pairing = self.channel_pairing.as_ref();
        match pairing_allows(pairing, surface, at.channel, at.user, thread.clone()) {
            Ok(true) => {}
            Ok(false) => return Err(Refused::Answered),
            Err(e) => {
                warn!(user = %at.user, error = %format!("{e:#}"), "whether someone may write in a boss's Slack thread couldn't be read: they are asked to say it again");
                return Err(Refused::Unread(crate::boss::person::UNKEPT.into()));
            }
        }
        // The person a boss has is known already, so none is made here.
        let known = self
            .identity_store
            .as_ref()
            .map(|store| store.get_by_linked_id("slack", at.user))
            .transpose();
        let identity = match known.map(Option::flatten) {
            Ok(Some(i)) if i.status == workforce_identity::types::IdentityStatus::Suspended => {
                info!(user = %at.user, "Suspended identity — dropping message");
                return Err(Refused::Answered);
            }
            Ok(identity) => identity.map(|i| i.id.to_string()),
            Err(e) => {
                warn!(user = %at.user, error = %format!("{e:#}"), "who wrote in a boss's Slack thread couldn't be read: they are asked to say it again");
                return Err(Refused::Unread(crate::boss::person::UNKEPT.into()));
            }
        };
        if identity.is_none() && !self.origin_known(at).await {
            return Err(Refused::Unread(crate::boss::person::UNKEPT.into()));
        }
        let allowed = access_allows(
            &self.access_gate,
            &self.sentinel_config,
            (&self.bindings, &self.dm_routing),
            &self.workspace_concrete_surfaces,
            surface,
            &Sender {
                workspace_id: at.workspace,
                channel: at.channel,
                user: at.user,
                identity_id: identity.as_deref(),
                is_dm: true,
                reply_thread: thread,
            },
        )
        .await;
        match allowed {
            true => Ok(identity),
            false => Err(Refused::Answered),
        }
    }

    /// Whether where `at`'s user, who no identity is linked to, is from can
    /// be told when the access gate asks it: Slack has said, or says now.
    async fn origin_known(&self, at: At<'_>) -> bool {
        let agent = resolve_agent_for_slack(
            true,
            at.user,
            at.channel,
            at.workspace,
            &self.bindings,
            &self.dm_routing,
        );
        let owners = &self.sentinel_config.owner_slack_ids;
        if !self
            .access_gate
            .external_check_needed(agent.as_deref().unwrap_or(""))
            || owners.iter().any(|id| id == at.user)
        {
            return true;
        }
        let Some(surface) = self.workspace_concrete_surfaces.get(at.workspace) else {
            return true;
        };
        let asked = tokio::time::timeout(ORIGIN_WITHIN, surface.is_external_sender(at.user));
        let said = tokio::select! {
            biased;
            said = asked => said,
            () = self.finish.cancelled() => return false,
        };
        match said {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                warn!(user = %at.user, error = %e, "where a boss's person is from couldn't be told");
                false
            }
            Err(_) => {
                warn!(user = %at.user, "Slack didn't say in time where a boss's person is from");
                false
            }
        }
    }

    /// Gives `change`, of the message `ts` in the thread `at`, to the boss
    /// conversation had there, when it is one and its author isn't suspended.
    async fn changed(
        &self,
        crew: &Arc<crate::desk_crew::CrewHub>,
        agent: &str,
        at: At<'_>,
        ts: &str,
        change: Change<'_>,
    ) {
        if crate::standing::suspended_on(self.identity_store.as_ref(), "slack", at.user).is_some() {
            return;
        }
        let identities = self.identity_store.as_ref();
        let surface = self.surface(at);
        match crate::boss::slack::bound(crew, agent, identities, at).await {
            Some(Ok(bound)) => self.given(bound, at, ts, change, surface).await,
            Some(Err(why)) => say(surface, at, why),
            None => {}
        }
    }

    /// Has `bound` keep `change`, done to the message `ts` in the thread
    /// `at`, then give it, apart from the events behind it: once its boss is
    /// back when it isn't live, its person told once when that takes long.
    /// What they are told is said through `surface`.
    async fn given(
        &self,
        bound: Bound,
        at: At<'_>,
        ts: &str,
        change: Change<'_>,
        surface: Option<&Arc<dyn ChannelSurface>>,
    ) {
        if let Err(why) = bound.keep(ts, change).await {
            return say(surface, at, why);
        }
        let id = bound.conversation();
        if bound.is_live() {
            // Told again, should it go before whoever waits sees it back.
            if let Some(boss) = self.away.lock().get_mut(&id) {
                boss.told = false;
            }
            tokio::spawn(bound.give());
            return;
        }
        {
            // Whoever waits already gives this too, and may now have what to
            // tell its person through.
            let mut away = self.away.lock();
            let waited = away.contains_key(&id);
            let boss = away.entry(id).or_default();
            boss.heard = true;
            if boss.surface.is_none() {
                boss.surface = surface.cloned();
            }
            if waited {
                return;
            }
        }
        let away = Arc::clone(&self.away);
        let (channel, thread) = (at.channel.to_string(), at.thread.to_string());
        tokio::spawn(async move {
            while !bound.back(BACK_WITHIN).await {
                if let Some(boss) = away.lock().get_mut(&id) {
                    boss.heard = false;
                }
                let waits = match bound.waits().await {
                    Ok(waits) => waits,
                    Err(e) => {
                        warn!(conversation = %id, error = %format!("{e:#}"), "whether anything waits in a boss's Slack thread couldn't be read");
                        tokio::time::sleep(LOOKED_AGAIN).await;
                        continue;
                    }
                };
                let untold = {
                    let mut away = away.lock();
                    let Some(boss) = away.get_mut(&id) else {
                        return;
                    };
                    // Given by another replica, or gone with its conversation.
                    if waits.is_none() && !boss.heard {
                        away.remove(&id);
                        return;
                    }
                    let tell = waits.is_some_and(|w| !w.held && w.waited > ELSEWHERE_WITHIN);
                    let surface = boss.surface.clone().filter(|_| tell && !boss.told);
                    boss.told |= surface.is_some();
                    surface
                };
                if let Some(surface) = untold {
                    answer_apart(&surface, &channel, Some(thread.clone()), NOT_BACK.into());
                }
                tokio::time::sleep(LOOKED_AGAIN).await;
            }
            away.lock().remove(&id);
            bound.give().await;
        });
    }

    fn surface(&self, at: At<'_>) -> Option<&Arc<dyn ChannelSurface>> {
        self.workspace_surfaces
            .get(at.workspace)
            .or_else(|| self.surfaces.first())
    }
}

/// Why what someone did isn't given to the boss whose thread it is in.
enum Refused {
    /// They may not write to it, and were told what anyone is.
    Answered,
    /// Whether they may couldn't be read: what they are told.
    Unread(String),
}

/// Says `why` something wasn't kept in the thread `at`, through `surface`.
fn say(surface: Option<&Arc<dyn ChannelSurface>>, at: At<'_>, why: String) {
    if let Some(surface) = surface {
        answer_apart(surface, at.channel, Some(at.thread.to_string()), why);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Slack doesn't say whether an edit is in a DM, so one in a channel's
    /// thread is told by its id: no boss conversation is ever there.
    #[test]
    fn only_a_dms_thread_may_be_a_boss_s() {
        let edited = |channel: &str, thread: &str| SlackAction::MessageChanged {
            workspace_id: "T1".into(),
            channel: channel.into(),
            user: "U1".into(),
            old_text: "a".into(),
            new_text: "b".into(),
            message_ts: "2.0".into(),
            thread_ts: Some(thread.into()),
            edit_ts: Some("3.0".into()),
        };
        assert!(thread_of(&edited("D1", "1.0")).is_some());
        assert!(thread_of(&edited("C1", "1.0")).is_none());
        assert!(thread_of(&edited("D1", "2.0")).is_none(), "its own first");
    }
}
