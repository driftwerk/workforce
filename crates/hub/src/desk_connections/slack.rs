//! Slack connections as the readers use them: each workspace a person
//! signed in to, its team and their own token, and what goes once they
//! signed out of it everywhere. Each keeps the Slack app it signs in on
//! beside its token; the one app an earlier Desk kept for the whole hub
//! goes to the connections signed in on it.

use std::sync::Arc;

use tracing::{info, warn};
use workforce_common::secret::Secret;
use workforce_common::settings::{VaultActor, VaultSource};
use workforce_desk::connections::Level;

use super::catalog::{self, Connector};
use super::{key_at, per_user, Conn, Connections};
use crate::vault::{Vault, VaultOp};

/// Where an earlier Desk kept its one Slack app, for the whole hub.
pub(super) const HUB_APP: [&str; 2] = [
    "skills/slack/oauth_client/client_id",
    "skills/slack/oauth_client/client_secret",
];

/// A Slack workspace a person signed in to, as the readers use it.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The connection it is, as Desk names it (`all~~acme`).
    pub connection: String,
    /// Its team id (`T0123ABCD`).
    pub team: String,
    /// Its name (`Acme`).
    pub name: String,
    /// Who the person is there.
    pub user: String,
    pub user_id: String,
    /// Its address (`https://acme.slack.com/`).
    pub url: Option<String>,
    pub token: Secret<String>,
    /// Its sign-in lets Desk post as the person
    /// ([`super::app::SLACK_SENDING`]).
    pub sends: bool,
}

fn slack() -> &'static Connector {
    catalog::find("slack").expect("Slack is in the catalog")
}

/// Where each Slack connection in `vault` is kept, anyone's:
/// `users/sarah/skills/slack/workspaces/acme/`.
pub(super) fn slack_connections(vault: &Vault) -> Vec<String> {
    let c = slack();
    let prefix = c.prefix.unwrap_or_default();
    vault
        .list(None)
        .into_iter()
        .filter_map(|path| {
            let dir = path.strip_suffix(c.primary_sub)?;
            let logical = match dir.strip_prefix("users/") {
                Some(rest) => rest.split_once('/')?.1,
                None => dir,
            };
            let key = logical.strip_prefix(prefix)?.strip_suffix('/')?;
            super::is_key(key).then(|| dir.to_string())
        })
        .collect()
}

impl Connections {
    /// [`Self::adopt_hub_app`], where no migration is under way.
    pub(super) async fn adopt_slack_app(&self, person: &str) {
        let _one = self.migrating.lock().await;
        self.adopt_hub_app(person);
    }

    /// Gives the one Slack app an earlier Desk kept for the whole hub to
    /// every connection signed in on it, whoever's it is, then removes it,
    /// used or not: each keeps working without being set up again, and no
    /// later workspace ever takes it. It stays while an agent isn't there to
    /// take it for its own connections. Stopped half way, the next run
    /// finishes it. `person` is who asked.
    pub(super) fn adopt_hub_app(&self, person: &str) {
        let Some(global) = self.global.as_ref() else {
            return;
        };
        if HUB_APP.iter().all(|path| global.get(path).is_none()) {
            return;
        }
        // Asked first: an agent that arrives meanwhile is among `vaults`.
        let complete = self.agents.complete();
        let mut vaults: Vec<Arc<Vault>> = vec![Arc::clone(global)];
        for vault in self.agents.all().into_iter().filter_map(|a| a.vault) {
            if !vaults.iter().any(|v| Arc::ptr_eq(v, &vault)) {
                vaults.push(vault);
            }
        }
        if let Err(e) = self.hand_out_hub_app(global, &vaults, person) {
            warn!(error = %format!("{e:#}"), "the hub's one Slack app didn't reach every connection signed in on it; it stays until it does");
            return;
        }
        if !complete {
            return;
        }
        let gone = HUB_APP.map(|path| VaultOp::Delete { path });
        match global.apply(&gone, VaultActor::User(person)) {
            Ok(_) => info!("the hub's one Slack app is gone: each connection keeps its own"),
            Err(e) => {
                warn!(error = %format!("{e:#}"), "the hub's one Slack app stayed beside the connections that took it")
            }
        }
    }

    /// Copies the hub's one Slack app to each connection in `vaults` signed
    /// in on it: one with the same client id, or that says none.
    fn hand_out_hub_app(
        &self,
        global: &Vault,
        vaults: &[Arc<Vault>],
        person: &str,
    ) -> eyre::Result<()> {
        // What another hub on these vaults changed meanwhile is seen first.
        for vault in vaults {
            vault.sync()?;
        }
        let [Some(id), Some(secret)] = HUB_APP.map(|path| global.get_entry(path)) else {
            return Ok(());
        };
        for vault in vaults {
            for dir in slack_connections(vault) {
                let (id_at, secret_at) = (format!("{dir}client_id"), format!("{dir}client_secret"));
                let kept_id = vault.get(&id_at);
                if kept_id.as_ref().is_some_and(|kept| *kept != id.value) {
                    continue;
                }
                // Its own secret for this app stays unless the hub's is
                // newer: an older Desk, gone back to, kept one there.
                let has_it = kept_id.is_some()
                    && vault.get_entry(&secret_at).is_some_and(|kept| {
                        kept.value == secret.value || kept.updated_at >= secret.updated_at
                    });
                if has_it {
                    continue;
                }
                Self::give_app(vault, &dir, &id.value, &secret.value, person)?;
            }
        }
        Ok(())
    }

    /// Keeps the app `id` and `secret` with the connection at `dir` of
    /// `vault`. Another hub may have removed that workspace since it was
    /// read: its app doesn't come back without it.
    pub(super) fn give_app(
        vault: &Vault,
        dir: &str,
        id: &str,
        secret: &str,
        person: &str,
    ) -> eyre::Result<()> {
        let (id_at, secret_at) = (format!("{dir}client_id"), format!("{dir}client_secret"));
        let own = [
            VaultOp::Set {
                path: &id_at,
                value: id,
            },
            VaultOp::Set {
                path: &secret_at,
                value: secret,
            },
        ];
        vault.apply(&own, VaultActor::User(person))?;
        vault.sync()?;
        if vault
            .get(&format!("{dir}{}", slack().primary_sub))
            .is_none()
        {
            let gone = [&id_at, &secret_at].map(|path| VaultOp::Delete { path });
            vault.apply(&gone, VaultActor::User(person))?;
        }
        Ok(())
    }

    /// The Slack workspaces `person` signed in to that `agent` reaches (its
    /// own first), or, with none, every one of theirs at any level: each
    /// team once. Only their own: a token kept where everyone's would be
    /// is someone's, and never read as another person.
    pub fn slack_workspaces(&self, person: &str, agent: Option<&str>) -> Vec<Workspace> {
        let c = slack();
        let levels = match agent {
            Some(agent) => vec![Level::Agent(agent.to_string()), Level::All],
            None => self.levels(),
        };
        let mut seen = std::collections::BTreeSet::new();
        levels
            .into_iter()
            .flat_map(|level| {
                self.instances(c, &level, person)
                    .into_iter()
                    .filter_map(move |(key, tier)| {
                        self.slack_workspace(
                            c,
                            &Conn {
                                level: level.clone(),
                                key,
                            },
                            tier,
                            person,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|w| seen.insert(w.team.clone()))
            .collect()
    }

    fn slack_workspace(
        &self,
        c: &Connector,
        conn: &Conn,
        tier: VaultSource,
        person: &str,
    ) -> Option<Workspace> {
        if !per_user(tier) {
            return None;
        }
        let vault = self.vault_at(tier, &conn.level).ok()?;
        let get = |sub: &str| vault.get(&key_at(tier, person, &c.at(&conn.key, sub)));
        let team = get("team_id")?;
        let user_id = get("user_id")?;
        Some(Workspace {
            connection: conn.id(),
            name: get(catalog::LABEL)
                .or_else(|| get("team"))
                .unwrap_or_else(|| team.clone()),
            user: get("user").unwrap_or_else(|| user_id.clone()),
            user_id,
            url: get("url"),
            token: Secret::new(get("user_token")?),
            sends: super::app::sends(&get("scopes").unwrap_or_default()),
            team,
        })
    }

    /// The team Slack connection `conn` of `person`'s is signed in to.
    pub(super) fn slack_team(&self, conn: &Conn, person: &str) -> Option<String> {
        let c = slack();
        let tier = self.held_at(c, &conn.level, &conn.key, person)?;
        let vault = self.vault_at(tier, &conn.level).ok()?;
        vault.get(&key_at(tier, person, &c.at(&conn.key, "team_id")))
    }

    /// Whether `person` is still signed in to `team`, at any level.
    fn slack_team_held(&self, team: &str, person: &str) -> bool {
        let c = slack();
        let theirs = format!("users/{person}/");
        let vaults = self
            .global
            .iter()
            .cloned()
            .chain(self.agents.all().into_iter().filter_map(|a| a.vault));
        vaults.into_iter().any(|vault| {
            vault.list(Some(&theirs)).into_iter().any(|path| {
                path.ends_with("/team_id")
                    && path.contains(c.prefix.unwrap_or_default())
                    && vault.get(&path).as_deref() == Some(team)
            })
        })
    }

    /// Once `person` signed out of `team` at every level, what they let
    /// agents read there and the messages kept for their chat go.
    pub(super) async fn slack_signed_out(&self, team: &str, person: &str) {
        if !self.slack_team_held(team, person) {
            crate::slack_reading::signed_out(person, team).await;
        }
    }
}
