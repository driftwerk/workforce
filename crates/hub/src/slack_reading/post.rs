//! A draft made, and a draft sent: where an agent's ask to post goes in
//! Slack and whose voice it is in, what the person's rule for that place
//! says, and the post itself, with the person's own token or the agent's
//! own bot, marked with whom it is from.

use std::collections::HashSet;

use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;
use workforce_common::admin::AuditOutcome;
use workforce_common::channels::OutboundMessage;
use workforce_common::redact::redact_secrets;

use super::api::Failed;
use super::bots::{Bot, Bots};
use super::rules::{is_channel_id, Reading};
use super::sending::{
    attribution, checked_text, defused, is_user_id, message, named, posts_now, refused,
    surely_unposted, Draft, DraftState, Voice, HELD_MAX,
};
use super::store::Quote;
use super::{is_dm_id, permalink, tools::chosen, Reader};
use crate::desk_connections::slack::Workspace;

/// What an agent asks to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub voice: Voice,
    /// The workspace's name or team id, or the agent's bot's workspace.
    pub workspace: Option<String>,
    /// A conversation's id, or a chosen channel's `#name`.
    pub channel: Option<String>,
    /// A person's Slack user id, for a direct message.
    pub to: Option<String>,
    pub thread_ts: Option<String>,
    pub text: String,
    /// The boss conversation it is asked in, told what came of it.
    pub boss: Option<Uuid>,
}

/// Where a draft goes: what its rule is kept by, and how the person knows
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    target: String,
    name: String,
    channel: Option<String>,
    direct: bool,
}

/// Where the voice posts from: the workspace as the person knows it, and
/// the agent's bot there when it is the agent's voice.
struct Origin {
    team: String,
    workspace: String,
    bot: Option<Bot>,
    mine: Option<Workspace>,
}

const WHERE: &str =
    "Say where: `channel` (a conversation's id, or a chosen channel's #name) or `to` (a person's Slack user id).";

impl Reader {
    /// The name Slack shows for user `id`, read as the person in `ws` when
    /// they are signed in there.
    async fn user_named(&self, ws: Option<&Workspace>, id: &str) -> String {
        match ws {
            Some(ws) => self
                .names(ws, HashSet::from([id.to_string()]))
                .await
                .remove(id)
                .unwrap_or_else(|| id.to_string()),
            None => id.to_string(),
        }
    }

    /// Channel `id`'s name, as the person chose it or Slack names it.
    async fn channel_named(&self, ws: Option<&Workspace>, rules: &Reading, id: &str) -> String {
        if let Some(chosen) = rules.channels.iter().find(|c| c.id == id) {
            return format!("#{}", chosen.name);
        }
        let Some(ws) = ws else {
            return id.to_string();
        };
        match self
            .call(ws, "conversations.info", &[("channel", id.to_string())])
            .await
        {
            Ok(v) if v["channel"]["is_mpim"].as_bool() == Some(true) => {
                "a group message".to_string()
            }
            Ok(v) => v["channel"]["name"]
                .as_str()
                .map_or_else(|| id.to_string(), |name| format!("#{name}")),
            Err(_) => id.to_string(),
        }
    }

    /// Where `asked` goes in the person's Slack, as `from` posts.
    async fn place(&self, from: &Origin, rules: &Reading, asked: &Asked) -> Result<Place, String> {
        let ws = from.mine.as_ref();
        if let Some(to) = asked.to.as_deref().map(str::trim) {
            if !is_user_id(to) {
                return Err(format!("{to} isn't a Slack person's id (U…)."));
            }
            return Ok(Place {
                target: to.to_string(),
                name: self.user_named(ws, to).await,
                channel: None,
                direct: true,
            });
        }
        let channel = asked.channel.as_deref().map(str::trim).ok_or(WHERE)?;
        if let Some(name) = channel.strip_prefix('#') {
            let chosen = rules
                .channels
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    format!(
                        "#{name} isn't a channel the person chose in {}: give its id, from a search.",
                        from.workspace
                    )
                })?;
            return Ok(Place {
                target: chosen.id.clone(),
                name: format!("#{}", chosen.name),
                channel: Some(chosen.id.clone()),
                direct: false,
            });
        }
        if is_channel_id(channel) {
            return Ok(Place {
                target: channel.to_string(),
                name: self.channel_named(ws, rules, channel).await,
                channel: Some(channel.to_string()),
                direct: false,
            });
        }
        if !is_dm_id(channel) {
            return Err(WHERE.into());
        }
        let (Some(ws), None) = (ws, &from.bot) else {
            return Err(
                "Your bot can't post in the person's own direct messages: give `to`, the other person's Slack user id."
                    .into(),
            );
        };
        let v = self
            .call(
                ws,
                "conversations.info",
                &[("channel", channel.to_string())],
            )
            .await
            .map_err(|f| f.words(&ws.name))?;
        let user = v["channel"]["user"]
            .as_str()
            .filter(|u| is_user_id(u))
            .ok_or("That direct message is with more than one person: give a channel instead.")?;
        Ok(Place {
            target: user.to_string(),
            name: self.user_named(Some(ws), user).await,
            channel: Some(channel.to_string()),
            direct: true,
        })
    }

    /// Where `voice` posts from for `person`'s `agent`, of the person's
    /// workspaces `all` and the agent's own bots.
    async fn from(
        &self,
        bots: &dyn Bots,
        agent: &str,
        all: Vec<Workspace>,
        asked: &Asked,
    ) -> Result<Origin, String> {
        match asked.voice {
            Voice::Person => {
                if all.is_empty() {
                    return Err("The person hasn't signed in to Slack. They can in Settings → Connections → Slack.".into());
                }
                let ws = chosen(all, asked.workspace.as_deref(), false)?.remove(0);
                if !ws.sends {
                    return Err(format!(
                        "The person hasn't let Desk send in {} yet. They can press Let Desk send in Settings → Connections → Slack.",
                        ws.name
                    ));
                }
                Ok(Origin {
                    team: ws.team.clone(),
                    workspace: ws.name.clone(),
                    bot: None,
                    mine: Some(ws),
                })
            }
            Voice::Agent => {
                let mut bots = bots.of(agent).await;
                if bots.is_empty() {
                    return Err("You have no Slack bot of your own. The person can ask you to set one up in Settings → Connections → Slack.".into());
                }
                let bot = match asked.workspace.as_deref() {
                    Some(asked) => {
                        let team = all
                            .iter()
                            .find(|w| w.name.eq_ignore_ascii_case(asked))
                            .map(|w| w.team.clone());
                        bots.into_iter()
                            .find(|b| {
                                b.workspace == asked
                                    || b.team.as_deref() == Some(asked)
                                    || (team.is_some() && b.team == team)
                            })
                            .ok_or_else(|| format!("You have no Slack bot in {asked}."))?
                    }
                    None if bots.len() == 1 => bots.remove(0),
                    None => {
                        return Err(format!(
                            "Say which workspace (`workspace`): {}.",
                            bots.iter()
                                .map(|b| b.workspace.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    }
                };
                let mine = all.into_iter().find(|w| Some(&w.team) == bot.team.as_ref());
                Ok(Origin {
                    team: bot.team().to_string(),
                    workspace: mine
                        .as_ref()
                        .map_or_else(|| bot.workspace.clone(), |w| w.name.clone()),
                    bot: Some(bot),
                    mine,
                })
            }
        }
    }

    /// `person`'s `agent` asks to post `asked`, in a turn outside content
    /// didn't steer when `clean`: kept as a draft for the person, or sent
    /// at once where their rule for the place lets it. `all` is the
    /// person's signed-in workspaces; `name` their display name.
    #[allow(clippy::too_many_arguments)]
    pub async fn drafted(
        &self,
        bots: &dyn Bots,
        person: &str,
        agent: &str,
        all: Vec<Workspace>,
        asked: Asked,
        clean: bool,
        name: Option<&str>,
    ) -> Result<Draft, String> {
        let text = redact_secrets(&defused(&checked_text(&asked.text)?));
        let from = self.from(bots, agent, all.clone(), &asked).await?;
        let rules = match &from.mine {
            Some(ws) => self.reading(person, ws).await?,
            None => Reading::default(),
        };
        let place = self.place(&from, &rules, &asked).await?;
        let unavailable = |e: eyre::Report| {
            warn!(error = %format!("{e:#}"), "a Slack draft couldn't be kept");
            "Desk couldn't keep the draft. Try again.".to_string()
        };
        if self.store.held_drafts(person).await.map_err(unavailable)? >= HELD_MAX {
            return Err(format!(
                "{HELD_MAX} drafts are waiting on the person already: wait until they answer some."
            ));
        }
        let rule = self
            .store
            .rule(person, &from.team, &place.target, asked.voice)
            .await
            .map_err(unavailable)?;
        let now = posts_now(rule, clean, &place.name, &from.workspace)?;
        let thread_ts = asked
            .thread_ts
            .map(|ts| ts.trim().to_string())
            .filter(|ts| !ts.is_empty());
        let quote = match (&place.channel, &thread_ts) {
            (Some(channel), Some(ts)) => {
                let id = Quote::id_of(person, &from.team, channel, ts);
                self.store
                    .quote(person, id)
                    .await
                    .ok()
                    .flatten()
                    .map(|q| q.id)
            }
            _ => None,
        };
        let at = chrono::Utc::now();
        let draft = Draft {
            id: Uuid::new_v4(),
            person: person.to_string(),
            agent: agent.to_string(),
            voice: asked.voice,
            team: from.team,
            workspace: from.workspace,
            bot: from.bot.map(|b| b.workspace),
            boss: asked.boss,
            channel: place.channel,
            target: place.target.clone(),
            target_name: named(&place.name, &place.target),
            direct: place.direct,
            thread_ts,
            quote,
            text,
            state: match now {
                true => DraftState::Sending,
                false => DraftState::Held,
            },
            why: None,
            sent_ts: None,
            permalink: None,
            created_at: at,
            updated_at: at,
        };
        self.store.keep_draft(&draft).await.map_err(unavailable)?;
        Ok(match now {
            true => self.send(bots, &all, draft, name).await,
            false => draft,
        })
    }

    /// Posts `draft`, which its person's claim moved to sending, and keeps
    /// what came of it: sent, held again with why when Slack surely didn't
    /// take it, or unsure. `all` is its person's signed-in workspaces.
    pub async fn send(
        &self,
        bots: &dyn Bots,
        all: &[Workspace],
        draft: Draft,
        name: Option<&str>,
    ) -> Draft {
        let line = attribution(draft.voice, name);
        let (fallback, blocks) = message(&draft.text, &line);
        let mine = all.iter().find(|w| w.team == draft.team);
        let posted = match draft.voice {
            Voice::Person => self.as_person(mine, &draft, &fallback, &blocks).await,
            Voice::Agent => self.as_bot(bots, mine, &draft, fallback, blocks).await,
        };
        let settled = match &posted {
            Ok((ts, link)) => {
                self.store
                    .settle(draft.id, DraftState::Sent, None, Some((ts, link)))
                    .await
            }
            Err(failed) => {
                let why = refused(failed, draft.voice, &draft.workspace, &draft.agent);
                let to = match surely_unposted(failed) {
                    true => DraftState::Held,
                    false => DraftState::Unsure,
                };
                self.store.settle(draft.id, to, Some(&why), None).await
            }
        };
        let current = match settled {
            Ok(Some(done)) => Ok(Some(done)),
            Ok(None) => self.store.draft(&draft.person, draft.id).await,
            Err(e) => Err(e),
        };
        match current {
            Ok(Some(done)) => done,
            Ok(None) => draft,
            Err(e) => {
                warn!(draft = %draft.id, error = %format!("{e:#}"), "what came of a Slack post wasn't kept");
                Draft {
                    state: match posted {
                        Ok(_) => DraftState::Sent,
                        Err(_) => DraftState::Unsure,
                    },
                    ..draft
                }
            }
        }
    }

    /// Posts `draft` with its person's own token in `ws`: where Slack put
    /// it, and its link.
    async fn as_person(
        &self,
        ws: Option<&Workspace>,
        draft: &Draft,
        fallback: &str,
        blocks: &[Value],
    ) -> Result<(String, String), Failed> {
        let ws = ws
            .filter(|w| w.sends)
            .ok_or_else(|| Failed::Said("not_authed".into()))?;
        let channel = match &draft.channel {
            Some(channel) => channel.clone(),
            None => {
                let opened = self
                    .post(ws, "conversations.open", &json!({ "users": draft.target }))
                    .await?;
                let channel = opened["channel"]["id"]
                    .as_str()
                    .filter(|c| is_dm_id(c))
                    .ok_or(Failed::Unreachable)?
                    .to_string();
                if let Err(e) = self.store.opened(draft.id, &channel).await {
                    warn!(error = %format!("{e:#}"), "a Slack draft's direct message wasn't kept");
                }
                channel
            }
        };
        let mut body = json!({
            "channel": channel,
            "text": fallback,
            "blocks": blocks,
            "unfurl_links": false,
            "unfurl_media": false,
        });
        if let Some(ts) = &draft.thread_ts {
            body["thread_ts"] = json!(ts);
        }
        let sent = self.post(ws, "chat.postMessage", &body).await?;
        let ts = sent["ts"].as_str().ok_or(Failed::Unreachable)?.to_string();
        let link = self
            .call(
                ws,
                "chat.getPermalink",
                &[("channel", channel.clone()), ("message_ts", ts.clone())],
            )
            .await
            .ok()
            .and_then(|v| v["permalink"].as_str().map(str::to_string))
            .filter(|l| l.starts_with("https://"))
            .unwrap_or_else(|| permalink(ws, &channel, &ts, draft.thread_ts.as_deref()));
        Ok((ts, link))
    }

    /// Posts `draft` with its agent's own bot: where Slack put it, and its
    /// link.
    async fn as_bot(
        &self,
        bots: &dyn Bots,
        mine: Option<&Workspace>,
        draft: &Draft,
        fallback: String,
        blocks: Vec<Value>,
    ) -> Result<(String, String), Failed> {
        let workspace = draft
            .bot
            .as_deref()
            .ok_or_else(|| Failed::Said("not_authed".into()))?;
        let channel = draft
            .channel
            .clone()
            .unwrap_or_else(|| draft.target.clone());
        let message = OutboundMessage {
            thread_id: draft.thread_ts.clone(),
            blocks: Some(blocks),
            outside: true,
            ..OutboundMessage::text(channel.clone(), fallback)
        };
        let ts = bots.post(&draft.agent, workspace, &message).await?;
        let link = match (mine, draft.channel.as_deref()) {
            (Some(ws), Some(channel)) => permalink(ws, channel, &ts, draft.thread_ts.as_deref()),
            _ => format!(
                "https://slack.com/app_redirect?team={}&channel={channel}",
                draft.team
            ),
        };
        Ok((ts, link))
    }
}

/// What follows a change to `draft`: a post, or one that may have gone, is
/// audited (who, which voice, where and how long; never the text), its
/// person's Desks read their drafts again and their Needs you list follows
/// it.
pub async fn after(state: &crate::gateway::GatewayState, draft: &Draft) {
    let outcome = match draft.state {
        DraftState::Sent => Some(AuditOutcome::Success),
        DraftState::Unsure => Some(AuditOutcome::Error),
        DraftState::Held | DraftState::Sending | DraftState::Discarded => None,
    };
    if let Some(outcome) = outcome {
        if let Some(telemetry) = state.telemetry_store.clone() {
            let detail = json!({
                "person": draft.person,
                "voice": draft.voice,
                "team": draft.team,
                "channel": draft.channel.as_deref().unwrap_or(&draft.target),
                "length": draft.text.chars().count(),
            })
            .to_string();
            let agent = draft.agent.clone();
            let recorded = tokio::task::spawn_blocking(move || {
                telemetry.record_audit(&agent, "slack.sent", "slack", Some(&detail), outcome)
            })
            .await;
            match recorded {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!(error = %format!("{e:#}"), "a Slack post wasn't audited"),
                Err(e) => warn!(error = %e, "a Slack post wasn't audited"),
            }
        }
    }
    changed(&draft.person).await;
    crate::desk_crew::approvals_moved();
}

/// `person`'s Desks read their drafts and sending rules again, on every
/// replica.
pub async fn changed(person: &str) {
    if let Some(push) = crate::session_push::installed() {
        push.signal(
            workforce_common::channels::desk::DeskSignal::Drafts,
            Some(person),
        )
        .await;
    }
}
