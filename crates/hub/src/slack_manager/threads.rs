//! What people do in Slack DM threads, ahead of everything else Slack sends:
//! a boss's conversation may be had in one, and what its person does there
//! is kept for the boss ([`crate::boss::slack`]) before the next event is
//! read, never waiting behind another person's turn. A stopping hub still
//! keeps it. What isn't a boss's goes on to the dispatch loop as it came.

use super::*;
use crate::boss::slack::{At, Bound, Change};
use workforce_common::channels::SharedFile;

/// What the threads' loop reads of the hub, as the dispatch loop does.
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
}

/// The thread `action` was done in, when it is one a boss's conversation
/// could be had in: words in a DM's thread, or a change of a message in one.
pub(super) fn thread_of(action: &SlackAction) -> Option<At<'_>> {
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
/// What the person is told once a boss that isn't live hasn't come back.
const NOT_BACK: &str = "_Your boss isn't available right now. What you did here is kept, and reaches it once it is back._";

impl Threads {
    /// Reads `actions` until there are none, in order, passing on to `rest`
    /// what isn't a boss's.
    pub(super) async fn run(
        self,
        mut actions: mpsc::Receiver<SlackAction>,
        rest: mpsc::Sender<SlackAction>,
    ) {
        while let Some(action) = actions.recv().await {
            if self.kept(&action).await {
                continue;
            }
            if rest.send(action).await.is_err() {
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
                let Some(bound) = self.bound(&crew, &agent, at).await else {
                    return false;
                };
                let Ok(bound) = bound else {
                    return true;
                };
                // Kept whichever hub task hears it, answered by one.
                let surface = match self.answers(at, ts).await {
                    true => self.surface(at),
                    false => None,
                };
                let Some(identity) = self.admitted(at, surface).await else {
                    return true;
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
                self.given(bound, at, ts, change).await;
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

    /// The boss conversation the thread `at` is `agent`'s person's in
    /// ([`crate::boss::slack::bound`]), what they are answered when that
    /// couldn't be read said to them.
    async fn bound(
        &self,
        crew: &Arc<crate::desk_crew::CrewHub>,
        agent: &str,
        at: At<'_>,
    ) -> Option<Result<Bound, ()>> {
        match crate::boss::slack::bound(crew, agent, self.identity_store.as_ref(), at).await? {
            Ok(bound) => Some(Ok(bound)),
            Err(why) => {
                self.say(at, why);
                Some(Err(()))
            }
        }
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
    /// to the agent: else `None`, having told them through `surface` what it
    /// tells anyone.
    async fn admitted(
        &self,
        at: At<'_>,
        surface: Option<&Arc<dyn ChannelSurface>>,
    ) -> Option<Option<String>> {
        let thread = Some(at.thread.to_string());
        if !pairing_allows(
            self.channel_pairing.as_ref(),
            surface,
            at.channel,
            at.user,
            thread.clone(),
        )
        .await
        {
            return None;
        }
        let identity = match resolve_slack_identity_for_request(
            self.identity_store.as_ref(),
            self.workspace_concrete_surfaces
                .get(at.workspace)
                .map(Arc::as_ref),
            at.user,
        )
        .await
        {
            SlackIdentityForRequest::Resolved { identity_id, .. } => Some(identity_id),
            SlackIdentityForRequest::Anonymous => None,
            SlackIdentityForRequest::Suspended => {
                info!(user = %at.user, "Suspended identity — dropping message");
                return None;
            }
        };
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
        allowed.then_some(identity)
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
        if let Some(Ok(bound)) = self.bound(crew, agent, at).await {
            self.given(bound, at, ts, change).await;
        }
    }

    /// Has `bound` keep `change`, done to the message `ts` in the thread
    /// `at`, and give it: once its boss is back when it isn't live, its
    /// person told when that takes long.
    async fn given(&self, bound: Bound, at: At<'_>, ts: &str, change: Change<'_>) {
        if let Err(why) = bound.heard(ts, change).await {
            return self.say(at, why);
        }
        if bound.is_live() {
            return;
        }
        let surface = self.surface(at).cloned();
        let (channel, thread) = (at.channel.to_string(), at.thread.to_string());
        tokio::spawn(async move {
            if bound.given_once_back(BACK_WITHIN).await {
                return;
            }
            if let Some(surface) = surface {
                post(surface.as_ref(), channel, thread, NOT_BACK.to_string()).await;
            }
        });
    }

    fn surface(&self, at: At<'_>) -> Option<&Arc<dyn ChannelSurface>> {
        self.workspace_surfaces
            .get(at.workspace)
            .or_else(|| self.surfaces.first())
    }

    /// Says `why` something wasn't kept in the thread `at`, apart from the
    /// events behind it.
    fn say(&self, at: At<'_>, why: String) {
        let Some(surface) = self.surface(at).cloned() else {
            return;
        };
        let (channel, thread) = (at.channel.to_string(), at.thread.to_string());
        tokio::spawn(async move { post(surface.as_ref(), channel, thread, why).await });
    }
}

/// Says `text` in a boss's Slack thread.
async fn post(surface: &dyn ChannelSurface, channel: String, thread: String, text: String) {
    let reply = channels::OutboundMessage {
        thread_id: Some(thread),
        ..channels::OutboundMessage::text(channel, text)
    };
    if let Err(e) = surface.send_message(&reply).await {
        warn!(error = %e, "what became of words in a boss's Slack thread wasn't said there");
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
