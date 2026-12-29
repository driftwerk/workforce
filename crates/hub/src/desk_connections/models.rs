//! The default models of a connection that makes media: the provider's live
//! list to choose from, and the choice, kept beside the connection's key.

use workforce_skills::adapters::media::account::Access;
use workforce_skills::adapters::media::choice::{choices, keepable, Choices};
use workforce_skills::adapters::media_connector;

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChooseBody {
    /// What the model makes: `speech`, `music`.
    makes: String,
    /// The provider's id for it; `None` keeps no default.
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Again {
    #[serde(default)]
    refresh: bool,
}

impl Connections {
    fn media_access(
        &self,
        person: &str,
        id: &str,
        conn: &str,
    ) -> Result<(&'static Connector, Conn, VaultSource, Access), Refusal> {
        let c = Self::connector(id)?;
        let Some(media) = media_connector(c.id) else {
            return Err(Refusal::Invalid(format!("{} has no models", c.name)));
        };
        let conn = self.conn(conn)?;
        let tier = self
            .held_at(c, &conn.level, &conn.key, person)
            .ok_or_else(|| {
                Refusal::NotFound(format!("That {} connection isn't there any more", c.name))
            })?;
        let fields = self.kept(c, &conn.level, &conn.key, tier, person);
        let net = self.services.media.clone().map_err(Refusal::Unavailable)?;
        let field = |name: &str| fields.get(name).cloned();
        let access = Access::given(
            media.service,
            &field("api_key").unwrap_or_default(),
            field("region").as_deref(),
            net,
        )
        .map_err(|e| Refusal::Invalid(e.to_string()))?
        .with_defaults(field);
        Ok((c, conn, tier, access))
    }

    /// The models connection `conn` can use now, and those it uses unless
    /// asked otherwise.
    pub async fn models(
        &self,
        person: &str,
        id: &str,
        conn: &str,
        refresh: bool,
    ) -> Result<Choices, Refusal> {
        let (_, _, _, access) = self.media_access(person, id, conn)?;
        choices(&access, refresh)
            .await
            .map_err(|e| Refusal::Unavailable(format!("{e:#}")))
    }

    /// Keeps `model` as the one connection `conn` makes `makes` with, or
    /// none, at the tier its key is kept at.
    pub async fn choose_model(
        &self,
        person: &str,
        id: &str,
        conn: &str,
        makes: &str,
        model: Option<&str>,
    ) -> Result<Choices, Refusal> {
        let (c, conn_at, tier, access) = self.media_access(person, id, conn)?;
        let field = access
            .service
            .model_field(makes)
            .ok_or_else(|| Refusal::Invalid(format!("{} makes no {makes}", c.name)))?;
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        if let Some(model) = model {
            keepable(&access, makes, model)
                .await
                .map_err(|e| Refusal::Invalid(format!("{e:#}")))?;
        }
        let path = key_at(tier, person, &c.at(&conn_at.key, field));
        let op = match model {
            Some(value) => VaultOp::Set { path: &path, value },
            None => VaultOp::Delete { path: &path },
        };
        self.vault_at(tier, &conn_at.level)?
            .apply(&[op], VaultActor::User(person))
            .map_err(Refusal::Internal)?;
        self.models(person, id, conn, false).await
    }
}

pub(super) async fn list(
    State(r): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Query(again): Query<Again>,
    Path((connector, connection)): Path<(String, String)>,
) -> Response {
    let person = person!(r, h, q);
    r.connections
        .models(&person, &connector, &connection, again.refresh)
        .await
        .map(Json)
        .into_response()
}

pub(super) async fn choose(
    State(r): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path((connector, connection)): Path<(String, String)>,
    Json(body): Json<ChooseBody>,
) -> Response {
    let person = person!(r, h, q);
    r.connections
        .choose_model(
            &person,
            &connector,
            &connection,
            &body.makes,
            body.model.as_deref(),
        )
        .await
        .map(Json)
        .into_response()
}
