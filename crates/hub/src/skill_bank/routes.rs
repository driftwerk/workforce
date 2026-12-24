//! Settings → Connections → Bank: the skills a person let read their bank,
//! and revoking one. Each person lists and revokes only their own.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use workforce_desk::conversations::ConversationError;

use super::{standing, BankGrants, Grant};
use crate::desk_conversations::HubConversations;
use crate::gateway::GatewayState;

pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/desk/bank/skills", get(list))
        .route("/api/desk/bank/skills/{skill}", delete(revoke))
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// The person asking, and the hub's bank grants.
async fn caller(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Arc<dyn BankGrants>), ConversationError> {
    let person = HubConversations::new(Arc::clone(state))
        .person(headers, token)
        .await?;
    let grants =
        super::installed().ok_or_else(|| ConversationError::Unavailable(super::NO_STORE.into()))?;
    Ok((person, grants))
}

fn failed(e: eyre::Report) -> ConversationError {
    ConversationError::Internal(format!("{e:#}"))
}

/// `person`'s grants whose skills still stand to hold them; any other goes.
pub(crate) async fn standing_grants(
    grants: &dyn BankGrants,
    skills: Option<&workforce_wasm_runtime::WasmSkillStore>,
    person: &str,
) -> eyre::Result<Vec<Grant>> {
    let mut kept = Vec::new();
    for grant in grants.of(person).await? {
        let stands = skills
            .and_then(|s| s.get_installed(&grant.skill))
            .is_some_and(|installed| standing(&installed, person).is_ok());
        match stands {
            true => kept.push(grant),
            false => {
                grants.revoke(person, &grant.skill).await?;
                tracing::info!(
                    target: "sentinel.audit",
                    skill = %grant.skill, person = %person,
                    "a skill's bank grant dropped: the skill no longer stands to hold it"
                );
            }
        }
    }
    Ok(kept)
}

/// `GET /api/desk/bank/skills`: `{"skills": [{skill, accounts: [{connection,
/// account, label}], granted_at, last_read_at}]}`.
async fn list(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (person, grants) = caller(&state, &headers, q.token.as_deref()).await?;
        let skills = crate::wasm_skill_tools::global_skill_store();
        let kept = standing_grants(grants.as_ref(), skills.as_deref(), &person)
            .await
            .map_err(failed)?;
        Ok::<_, ConversationError>(Json(json!({ "skills": kept })))
    }
    .await
    .into_response()
}

/// `DELETE /api/desk/bank/skills/{skill}`: the skill reads the person's bank
/// no more, from its next call on any replica.
async fn revoke(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(skill): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (person, grants) = caller(&state, &headers, q.token.as_deref()).await?;
        if !grants.revoke(&person, &skill).await.map_err(failed)? {
            return Err(ConversationError::NotFound(
                "That helper can't read your bank.".into(),
            ));
        }
        tracing::info!(
            target: "sentinel.audit",
            skill = %skill, person = %person,
            "a person revoked a skill's bank access"
        );
        Ok::<_, ConversationError>(Json(json!({ "revoked": skill })))
    }
    .await
    .into_response()
}

#[cfg(test)]
mod tests {
    use workforce_core::access::{Grant as Share, GrantLevel, Visibility};
    use workforce_wasm_runtime::SkillOwnership;

    use super::super::{MemoryBankGrants, TickedAccount};
    use super::*;

    #[tokio::test]
    async fn the_list_is_the_persons_own_and_drops_skills_that_no_longer_stand() {
        let (_dir, skills) = crate::skill_access::testing::store_with(&[
            (
                "expenses",
                SkillOwnership::owned("alice", Visibility::Private),
                Vec::new(),
            ),
            (
                "shared",
                SkillOwnership::owned("alice", Visibility::Private),
                vec![Share::user("bob", GrantLevel::Run)],
            ),
        ]);
        let grants = MemoryBankGrants::default();
        let ticked = [TickedAccount {
            connection: "natwest".into(),
            account: "1".into(),
            label: "Current •••• 1234".into(),
        }];
        for (person, skill) in [
            ("alice", "expenses"),
            ("alice", "shared"),
            ("alice", "gone"),
            ("bob", "expenses"),
        ] {
            grants.grant(person, skill, "c", &ticked).await.unwrap();
        }
        let kept = standing_grants(&grants, Some(&skills), "alice")
            .await
            .unwrap();
        assert_eq!(
            kept.iter().map(|g| g.skill.as_str()).collect::<Vec<_>>(),
            ["expenses"]
        );
        assert_eq!(grants.of("alice").await.unwrap().len(), 1);
        let listed = serde_json::to_value(&kept[0]).unwrap();
        assert_eq!(listed["accounts"][0]["label"], "Current •••• 1234");
        assert!(listed.get("build").is_none());
        assert_eq!(
            standing_grants(&grants, Some(&skills), "bob")
                .await
                .unwrap()
                .len(),
            0,
            "not bob's skill"
        );
    }
}
