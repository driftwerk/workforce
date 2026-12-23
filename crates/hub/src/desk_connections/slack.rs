//! Slack connections as the readers use them: each workspace a person
//! signed in to, its team and their own token, and what goes with a
//! workspace once nobody on the hub is signed in to it any more.

use workforce_common::secret::Secret;
use workforce_common::settings::{VaultActor, VaultSource};
use workforce_desk::connections::Level;

use super::catalog::{self, Connector};
use super::{key_at, Conn, Connections};
use crate::vault::VaultOp;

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
}

fn slack() -> &'static Connector {
    catalog::find("slack").expect("Slack is in the catalog")
}

impl Connections {
    /// The Slack workspaces `person` signed in to that `agent` reaches (its
    /// own first), or, with none, every one of theirs at any level: each
    /// team once.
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

    /// Whether `person`, or with none anyone on the hub, is still signed
    /// in to `team`, at any level.
    fn slack_team_held(&self, team: &str, person: Option<&str>) -> bool {
        let c = slack();
        let theirs = person.map(|p| format!("users/{p}/"));
        let vaults = self
            .global
            .iter()
            .cloned()
            .chain(self.agents.all().into_iter().filter_map(|a| a.vault));
        vaults.into_iter().any(|vault| {
            vault.list(None).into_iter().any(|path| {
                path.ends_with("/team_id")
                    && path.contains(c.prefix.unwrap_or_default())
                    && theirs.as_deref().is_none_or(|t| path.starts_with(t))
                    && vault.get(&path).as_deref() == Some(team)
            })
        })
    }

    /// Once `person` signed out of `team` at every level, what they let
    /// agents read there and the messages kept for their chat go; once
    /// nobody on the hub is signed in to it, its bot token too.
    pub(super) async fn slack_signed_out(&self, team: &str, person: &str) {
        if self.slack_team_held(team, Some(person)) {
            return;
        }
        crate::slack_reading::signed_out(person, team).await;
        if self.slack_team_held(team, None) {
            return;
        }
        let path = catalog::slack_bot_at(team);
        let gone = self
            .global
            .as_ref()
            .map(|vault| vault.apply(&[VaultOp::Delete { path: &path }], VaultActor::User(person)));
        if let Some(Err(e)) = gone {
            tracing::warn!(error = %format!("{e:#}"), "a Slack workspace's bot token wasn't removed after its last sign-out");
        }
    }
}
