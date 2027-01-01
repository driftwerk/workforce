//! A person's own accounts at the providers that make media, on
//! `/api/me/media`: each named, its key checked before it is kept and never
//! sent back, with the default models chosen from the provider's live list.
//!
//! On a hub with Desk, its Connections do the same (`desk_connections`).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use workforce_common::settings::VaultActor;
use workforce_skills::adapters::media::account::{Access, Net, Service};
use workforce_skills::adapters::media::choice::{choices, keepable, Choices};
use workforce_skills::adapters::utils::is_instance_name;
use workforce_skills::adapters::{media_connector, media_connectors};

use super::my_settings::{enforce_action_rate_limit, is_allowed_path};
use crate::gateway::GatewayState;
use crate::vault::{Vault, VaultOp};

type Refused = (StatusCode, Json<serde_json::Value>);

fn refuse(status: StatusCode, why: impl std::fmt::Display) -> Refused {
    (
        status,
        Json(serde_json::json!({ "error": why.to_string() })),
    )
}

#[derive(Debug, Serialize)]
pub struct MediaConnector {
    id: &'static str,
    name: &'static str,
    about: &'static str,
    /// The regions an account may be in, the usual one first; empty where
    /// there is one.
    regions: Vec<&'static str>,
    accounts: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MediaConnectors {
    connectors: Vec<MediaConnector>,
}

#[derive(Deserialize)]
pub struct AddAccount {
    name: String,
    api_key: String,
    #[serde(default)]
    region: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Added {
    name: String,
    /// What the provider says the account is.
    account: String,
}

#[derive(Deserialize)]
pub struct Again {
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
pub struct ChooseModel {
    makes: String,
    #[serde(default)]
    model: Option<String>,
}

/// `person`'s accounts in the hub's vault.
struct Mine<'a> {
    vault: &'a Vault,
    person: &'a str,
    net: Net,
}

impl Mine<'_> {
    fn service(id: &str) -> Result<&'static Service, Refused> {
        media_connector(id)
            .map(|c| c.service)
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("There's no connector {id}")))
    }

    fn at(&self, service: &Service, account: &str, field: &str) -> String {
        format!(
            "users/{}/skills/{}/workspaces/{account}/{field}",
            self.person, service.id
        )
    }

    fn accounts(&self, service: &Service) -> Vec<String> {
        let prefix = format!("users/{}/skills/{}/workspaces/", self.person, service.id);
        let mut names: Vec<String> = self
            .vault
            .list(Some(&prefix))
            .iter()
            .filter_map(|path| path.strip_prefix(&prefix)?.strip_suffix("/api_key"))
            .filter(|name| is_instance_name(name))
            .map(str::to_string)
            .collect();
        names.sort();
        names
    }

    fn connectors(&self) -> MediaConnectors {
        let connectors = media_connectors()
            .map(|c| MediaConnector {
                id: c.service.id,
                name: c.service.name,
                about: c.about,
                regions: match c.service.hosts {
                    [_] => Vec::new(),
                    hosts => hosts.iter().map(|(word, _)| *word).collect(),
                },
                accounts: self.accounts(c.service),
            })
            .collect();
        MediaConnectors { connectors }
    }

    fn access(&self, id: &str, account: &str) -> Result<Access, Refused> {
        let service = Self::service(id)?;
        let gone = || refuse(StatusCode::NOT_FOUND, "That account isn't there any more");
        if !is_instance_name(account) {
            return Err(gone());
        }
        let kept = |field: &str| self.vault.get(&self.at(service, account, field));
        let key = kept("api_key").ok_or_else(gone)?;
        Access::given(service, &key, kept("region").as_deref(), self.net.clone())
            .map(|access| access.with_defaults(kept))
            .map_err(|e| refuse(StatusCode::BAD_REQUEST, e))
    }

    /// Whether each of `ops`' paths held a value before.
    fn write(&self, ops: &[VaultOp<'_>]) -> Result<Vec<bool>, Refused> {
        self.vault
            .apply(ops, VaultActor::User(self.person))
            .map_err(|e| {
                tracing::error!(error = %format!("{e:#}"), "a media account wasn't written");
                refuse(StatusCode::INTERNAL_SERVER_ERROR, "That couldn't be saved")
            })
    }

    /// Keeps a new account once its key works. One of the same name stays
    /// as it is.
    async fn add(&self, id: &str, new: &AddAccount) -> Result<Added, Refused> {
        let service = Self::service(id)?;
        let name = new.name.trim();
        let path = format!("skills/{}/workspaces/{name}/api_key", service.id);
        if !is_instance_name(name) || !is_allowed_path(&path) {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "Name the account with letters, digits, - and _",
            ));
        }
        let taken = || {
            refuse(
                StatusCode::CONFLICT,
                format!("You already have a {} account '{name}'", service.name),
            )
        };
        let key_at = self.at(service, name, "api_key");
        if self.vault.get(&key_at).is_some() {
            return Err(taken());
        }
        let region = new
            .region
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty());
        let key = new.api_key.trim();
        let access = Access::given(service, key, region, self.net.clone())
            .map_err(|e| refuse(StatusCode::BAD_REQUEST, e))?;
        let account = (service.check)(&access).await.map_err(|e| {
            let why = format!("{:#}", eyre::Report::new(e));
            refuse(StatusCode::UNPROCESSABLE_ENTITY, why)
        })?;

        // The key and its region in one write, so neither is ever kept
        // without the other. Another request may have kept an account of
        // this name meanwhile, and then neither is written.
        let region_at = self.at(service, name, "region");
        let mut ops = vec![VaultOp::Claim {
            path: &key_at,
            value: key,
        }];
        if service.hosts.len() > 1 {
            ops.push(VaultOp::Set {
                path: &region_at,
                value: access.region(),
            });
        }
        if self.write(&ops)?[0] {
            return Err(taken());
        }
        Ok(Added {
            name: name.to_string(),
            account,
        })
    }

    fn remove(&self, id: &str, account: &str) -> Result<(), Refused> {
        let service = Self::service(id)?;
        if !is_instance_name(account) {
            return Err(refuse(StatusCode::NOT_FOUND, "There's no such account"));
        }
        let paths = self.vault.list(Some(&self.at(service, account, "")));
        let ops: Vec<VaultOp<'_>> = paths.iter().map(|path| VaultOp::Delete { path }).collect();
        self.write(&ops).map(drop)
    }

    async fn models(&self, id: &str, account: &str, refresh: bool) -> Result<Choices, Refused> {
        let access = self.access(id, account)?;
        choices(&access, refresh)
            .await
            .map_err(|e| refuse(StatusCode::BAD_GATEWAY, format!("{e:#}")))
    }

    async fn choose(
        &self,
        id: &str,
        account: &str,
        choice: &ChooseModel,
    ) -> Result<Choices, Refused> {
        let access = self.access(id, account)?;
        let service = access.service;
        let field = service.model_field(&choice.makes).ok_or_else(|| {
            refuse(
                StatusCode::BAD_REQUEST,
                format!("{} makes nothing of that kind", service.name),
            )
        })?;
        let path = self.at(service, account, field);
        let model = choice
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let op = match model {
            Some(value) => {
                keepable(&access, &choice.makes, value)
                    .await
                    .map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
                VaultOp::Set { path: &path, value }
            }
            None => VaultOp::Delete { path: &path },
        };
        self.write(&[op])?;
        self.models(id, account, false).await
    }
}

/// The caller, the hub's vault and the way to the providers; `limited`
/// counts the call against the caller's limit on changes.
macro_rules! mine {
    ($state:expr, $headers:expr, limited: $limited:expr) => {{
        let person = super::identity::require_identity(&$state, &$headers)?;
        if $limited {
            enforce_action_rate_limit(&$state, &person)?;
        }
        let vault = $state
            .vault
            .clone()
            .ok_or_else(|| refuse(StatusCode::SERVICE_UNAVAILABLE, "Vault not configured"))?;
        let net = Net::live().map_err(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, e))?;
        (person, vault, net)
    }};
}

pub async fn list(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
) -> Result<Json<MediaConnectors>, Refused> {
    let person = super::identity::require_identity(&state, &headers)?;
    let vault = state
        .vault
        .as_ref()
        .ok_or_else(|| refuse(StatusCode::SERVICE_UNAVAILABLE, "Vault not configured"))?;
    let net = Net::live().map_err(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, e))?;
    Ok(Json(
        Mine {
            vault,
            person: &person,
            net,
        }
        .connectors(),
    ))
}

pub async fn add(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(connector): Path<String>,
    Json(body): Json<AddAccount>,
) -> Result<Json<Added>, Refused> {
    let (person, vault, net) = mine!(state, headers, limited: true);
    let mine = Mine {
        vault: &vault,
        person: &person,
        net,
    };
    mine.add(&connector, &body).await.map(Json)
}

pub async fn remove(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((connector, account)): Path<(String, String)>,
) -> Result<StatusCode, Refused> {
    let (person, vault, net) = mine!(state, headers, limited: true);
    let mine = Mine {
        vault: &vault,
        person: &person,
        net,
    };
    mine.remove(&connector, &account)
        .map(|()| StatusCode::NO_CONTENT)
}

pub async fn models(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((connector, account)): Path<(String, String)>,
    Query(again): Query<Again>,
) -> Result<Json<Choices>, Refused> {
    let (person, vault, net) = mine!(state, headers, limited: again.refresh);
    let mine = Mine {
        vault: &vault,
        person: &person,
        net,
    };
    mine.models(&connector, &account, again.refresh)
        .await
        .map(Json)
}

pub async fn choose(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((connector, account)): Path<(String, String)>,
    Json(body): Json<ChooseModel>,
) -> Result<Json<Choices>, Refused> {
    let (person, vault, net) = mine!(state, headers, limited: true);
    let mine = Mine {
        vault: &vault,
        person: &person,
        net,
    };
    mine.choose(&connector, &account, &body).await.map(Json)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{header, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const ONE: &str = "fake-key-one";
    const TWO: &str = "fake-key-two";

    struct Fake {
        _dir: tempfile::TempDir,
        server: MockServer,
        vault: Vault,
        net: Net,
    }

    impl Fake {
        async fn new() -> Self {
            let server = MockServer::start().await;
            for key in [ONE, TWO] {
                Mock::given(path("/apikey/self"))
                    .and(header("authorization", format!("Bearer {key}").as_str()))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                    .mount(&server)
                    .await;
            }
            Mock::given(path("/apikey/self"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(json!({ "message": "bad key" })),
                )
                .with_priority(9)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let vault = Vault::open(&dir.path().join("vault"), "test-key").unwrap();
            let fake = Self {
                _dir: dir,
                net: Net::fake(&server.uri()).unwrap(),
                server,
                vault,
            };
            fake.releases(&["s2"], 5).await;
            fake
        }

        /// The provider's list, a lower `priority` winning.
        async fn releases(&self, models: &[&str], priority: u8) {
            let data: Vec<_> = models
                .iter()
                .map(|id| {
                    json!({
                        "id": format!("fish-audio/{id}"),
                        "architecture": { "output_modalities": ["speech"] },
                    })
                })
                .collect();
            Mock::given(path("/compat/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
                .with_priority(priority)
                .mount(&self.server)
                .await;
        }

        fn of<'a>(&'a self, person: &'a str) -> Mine<'a> {
            Mine {
                vault: &self.vault,
                person,
                net: self.net.clone(),
            }
        }
    }

    fn new(name: &str, key: &str) -> AddAccount {
        AddAccount {
            name: name.into(),
            api_key: key.into(),
            region: None,
        }
    }

    fn speech(model: Option<&str>) -> ChooseModel {
        ChooseModel {
            makes: "speech".into(),
            model: model.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn a_second_account_sits_beside_the_first_and_never_replaces_it() {
        let f = Fake::new().await;
        let ann = f.of("ann");
        ann.add("fish_audio", &new("studio", ONE)).await.unwrap();
        ann.add("fish_audio", &new("games", TWO)).await.unwrap();
        let (status, _) = ann
            .add("fish_audio", &new("studio", TWO))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);

        let service = Mine::service("fish_audio").unwrap();
        assert_eq!(ann.accounts(service), ["games", "studio"]);
        assert_eq!(
            f.vault
                .get("users/ann/skills/fish_audio/workspaces/studio/api_key")
                .as_deref(),
            Some(ONE)
        );
        assert!(f.of("bob").accounts(service).is_empty());
        let shown = serde_json::to_string(&ann.connectors()).unwrap();
        assert!(!shown.contains(ONE) && !shown.contains(TWO), "{shown}");
    }

    #[tokio::test]
    async fn an_account_and_its_region_are_kept_together() {
        let f = Fake::new().await;
        Mock::given(path("/v1/user/subscription"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "tier": "pro" })))
            .mount(&f.server)
            .await;
        let ann = f.of("ann");
        let at = |field: &str| {
            let path = format!("users/ann/skills/elevenlabs/workspaces/studio/{field}");
            f.vault.get(&path)
        };
        // A region an earlier account left behind is not this one's.
        let left = "users/ann/skills/elevenlabs/workspaces/studio/region";
        f.vault.set(left, "sg").unwrap();
        ann.add("elevenlabs", &new("studio", ONE)).await.unwrap();
        assert_eq!(at("api_key").as_deref(), Some(ONE));
        assert_eq!(at("region").as_deref(), Some("global"));

        // A second of that name changes neither.
        let abroad = AddAccount {
            region: Some("EU".into()),
            ..new("studio", TWO)
        };
        let (status, _) = ann.add("elevenlabs", &abroad).await.unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(at("api_key").as_deref(), Some(ONE));
        assert_eq!(at("region").as_deref(), Some("global"));

        ann.remove("elevenlabs", "studio").unwrap();
        ann.add("elevenlabs", &abroad).await.unwrap();
        assert_eq!(at("region").as_deref(), Some("eu"));
    }

    /// Another request keeps an account of the name while the provider is
    /// still being asked about this one's key.
    #[tokio::test]
    async fn an_account_kept_meanwhile_is_left_as_it_is() {
        let f = Fake::new().await;
        let slow = ResponseTemplate::new(200)
            .set_delay(std::time::Duration::from_millis(500))
            .set_body_json(json!({ "tier": "pro" }));
        Mock::given(path("/v1/user/subscription"))
            .respond_with(slow)
            .mount(&f.server)
            .await;
        let ann = f.of("ann");
        let abroad = AddAccount {
            region: Some("eu".into()),
            ..new("studio", TWO)
        };
        let at = "users/ann/skills/elevenlabs/workspaces/studio";
        let other = async {
            while f.server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            f.vault.set(&format!("{at}/api_key"), ONE).unwrap();
        };
        let (added, ()) = tokio::join!(ann.add("elevenlabs", &abroad), other);
        assert_eq!(added.unwrap_err().0, StatusCode::CONFLICT);
        let kept = |field: &str| f.vault.get(&format!("{at}/{field}"));
        assert_eq!(kept("api_key").as_deref(), Some(ONE));
        assert_eq!(kept("region"), None, "the refused one's");
    }

    #[tokio::test]
    async fn a_key_the_provider_refuses_is_not_kept_or_repeated() {
        let f = Fake::new().await;
        let ann = f.of("ann");
        let (status, Json(why)) = ann
            .add("fish_audio", &new("studio", "fake-key-wrong"))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!why.to_string().contains("fake-key-wrong"), "{why}");
        assert_eq!(why["error"], "Fish Audio refused the key: bad key");
        assert!(f.vault.list(None).is_empty());
    }

    #[tokio::test]
    async fn a_released_model_can_be_chosen_and_an_unknown_one_cannot() {
        let f = Fake::new().await;
        let ann = f.of("ann");
        ann.add("fish_audio", &new("studio", ONE)).await.unwrap();
        ann.models("fish_audio", "studio", false).await.unwrap();

        let (status, _) = ann
            .choose("fish_audio", "studio", &speech(Some("s3")))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);

        f.releases(&["s2", "s3"], 1).await;
        let now = ann
            .choose("fish_audio", "studio", &speech(Some("s3")))
            .await
            .unwrap();
        assert_eq!(now.choices[0].chosen.as_deref(), Some("s3"));
        let none = ann
            .choose("fish_audio", "studio", &speech(None))
            .await
            .unwrap();
        assert_eq!(none.choices[0].chosen, None);
    }

    #[tokio::test]
    async fn removing_an_account_leaves_the_others() {
        let f = Fake::new().await;
        let ann = f.of("ann");
        ann.add("fish_audio", &new("studio", ONE)).await.unwrap();
        ann.add("fish_audio", &new("studio2", TWO)).await.unwrap();
        ann.choose("fish_audio", "studio", &speech(Some("s2")))
            .await
            .unwrap();
        ann.remove("fish_audio", "studio").unwrap();
        assert_eq!(
            f.vault.list(None),
            ["users/ann/skills/fish_audio/workspaces/studio2/api_key"]
        );
    }
}
