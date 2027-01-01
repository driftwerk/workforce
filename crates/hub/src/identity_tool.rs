//! `identity.whoami` — report the current turn's identity, role, and the
//! per-capability decision view from the live role→capability matrix.
//!
//! This is the auditor-facing authorization introspection tool: ask the agent "what can I do" and
//! it answers from the same matrix every privileged tool is gated against.
//! Self-scoped — it only ever reports the caller's own role; capability
//! booleans only, never secrets.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use parking_lot::RwLock;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_identity::store::IdentityStore;

use crate::authz::{capability_summary, CapabilityMatrixHandle};

pub struct WhoAmIIdentityTool {
    identity_store: Arc<RwLock<Option<Arc<dyn IdentityStore>>>>,
    matrix: CapabilityMatrixHandle,
}

impl WhoAmIIdentityTool {
    pub fn new(
        identity_store: Arc<RwLock<Option<Arc<dyn IdentityStore>>>>,
        matrix: CapabilityMatrixHandle,
    ) -> Self {
        Self {
            identity_store,
            matrix,
        }
    }
}

#[async_trait]
impl Tool for WhoAmIIdentityTool {
    fn name(&self) -> &str {
        "identity.whoami"
    }

    fn description(&self) -> &str {
        "Report who you are talking to and what they are allowed to do: returns \
         identity_id, display_name, role (member / system_admin), and a \
         per-capability decision view (allow / ask / deny) from the live \
         authorization matrix, and the email their sign-in provider or their \
         workspace's Slack verified (verified_email, with verified_email_source \
         sign_in or slack; null when none). Use it to answer 'what can I do' or to check \
         whether the current user may perform an admin action before you try."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        })
    }

    async fn execute(&self, _input: Value) -> Result<ToolResult> {
        let start = Instant::now();
        let elapsed = || start.elapsed().as_millis() as u64;

        let Some(user_id) = crate::user_config::current_identity_id() else {
            return Ok(ToolResult::failure(
                "No active user in this context — `identity.whoami` is only meaningful \
                 inside a user-initiated turn (e.g. a Slack message). Background jobs \
                 and system-initiated workflows have no active user.",
                elapsed(),
            ));
        };

        let store = match self.identity_store.read().clone() {
            Some(store) => store,
            None => {
                return Ok(ToolResult::failure(
                    "Identity store is not configured on this hub — \
                     `identity.whoami` cannot resolve roles without it.",
                    elapsed(),
                ));
            }
        };

        let Ok(uuid) = Uuid::parse_str(&user_id) else {
            return Ok(ToolResult::failure(
                format!(
                    "Active user id '{user_id}' is not a UUID — identity store cannot \
                     resolve it. This usually means the request bypassed identity \
                     resolution (anonymous or system-scoped)."
                ),
                elapsed(),
            ));
        };

        let identity = match store.get_by_id(uuid) {
            Ok(Some(identity)) => identity,
            Ok(None) => {
                return Ok(ToolResult::failure(
                    format!(
                        "Active user {uuid} not found in the identity store — \
                         provisioning may be incomplete."
                    ),
                    elapsed(),
                ));
            }
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("Identity store lookup failed: {e}"),
                    elapsed(),
                ));
            }
        };

        let matrix = self.matrix.read().clone();
        let own = identity.effective_role_key();
        let capabilities = capability_summary(own, identity.status, &matrix);
        let role = match workforce_agent::talk::in_talk() {
            true => matrix.role_in_talk(own, identity.status),
            false => own,
        };
        let verified = crate::verified_email::verified(&identity);
        Ok(ToolResult::success(
            json!({
                "identity_id": identity.id.to_string(),
                "display_name": identity.display_name,
                "role": role,
                "capabilities": capabilities.capabilities,
                // Only what a sign-in or Slack vouched for: never a typed email.
                "verified_email": verified.as_ref().map(|(e, _)| e),
                "verified_email_source": verified.as_ref().map(|(_, s)| s.name()),
            }),
            elapsed(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    use workforce_identity::store::{IdentityFilter, IdentityStore};
    use workforce_identity::types::{Identity, IdentityRole};

    #[derive(Default)]
    struct InMemoryStore {
        identities: parking_lot::Mutex<Vec<Identity>>,
    }

    impl IdentityStore for InMemoryStore {
        fn create(&self, identity: &Identity) -> Result<()> {
            self.identities.lock().push(identity.clone());
            Ok(())
        }
        fn get_by_id(&self, id: Uuid) -> Result<Option<Identity>> {
            Ok(self.identities.lock().iter().find(|i| i.id == id).cloned())
        }
        fn get_by_email(&self, email: &str) -> Result<Option<Identity>> {
            Ok(self
                .identities
                .lock()
                .iter()
                .find(|i| i.email.as_deref() == Some(email))
                .cloned())
        }
        fn get_by_linked_id(&self, platform: &str, platform_id: &str) -> Result<Option<Identity>> {
            Ok(self
                .identities
                .lock()
                .iter()
                .find(|i| i.linked_ids.get(platform).map(|s| s.as_str()) == Some(platform_id))
                .cloned())
        }
        fn update(&self, identity: &Identity) -> Result<()> {
            let mut all = self.identities.lock();
            if let Some(slot) = all.iter_mut().find(|i| i.id == identity.id) {
                *slot = identity.clone();
            }
            Ok(())
        }
        fn change_links(
            &self,
            id: Uuid,
            change: workforce_identity::store::LinksChange<'_>,
        ) -> Result<bool> {
            let mut all = self.identities.lock();
            let found = all.iter_mut().find(|i| i.id == id);
            Ok(found.map(|i| change(&mut i.linked_ids)).is_some())
        }
        fn delete(&self, id: Uuid) -> Result<()> {
            self.identities.lock().retain(|i| i.id != id);
            Ok(())
        }
        fn list(&self, _filter: &IdentityFilter) -> Result<Vec<Identity>> {
            Ok(self.identities.lock().clone())
        }
        fn count_filtered(&self, _filter: &IdentityFilter) -> Result<usize> {
            Ok(self.identities.lock().len())
        }
    }

    fn make_tool(store: Arc<dyn IdentityStore>) -> WhoAmIIdentityTool {
        tool_under(store, Default::default())
    }

    fn tool_under(
        store: Arc<dyn IdentityStore>,
        matrix: crate::authz::CapabilityMatrix,
    ) -> WhoAmIIdentityTool {
        WhoAmIIdentityTool::new(
            Arc::new(RwLock::new(Some(store))),
            Arc::new(RwLock::new(Arc::new(matrix))),
        )
    }

    fn decision_for(output: &Value, key: &str) -> String {
        output["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["capability"] == json!(key))
            .unwrap_or_else(|| panic!("capability {key} missing"))["decision"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn whoami_fails_without_current_user() {
        let store = Arc::new(InMemoryStore::default()) as Arc<dyn IdentityStore>;
        let result = make_tool(store).execute(json!({})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("No active user"));
    }

    #[tokio::test]
    async fn whoami_reports_member_capabilities() {
        let store = Arc::new(InMemoryStore::default());
        let identity = Identity::new("Member User", IdentityRole::Member);
        let uid = identity.id;
        store.create(&identity).unwrap();
        let tool = make_tool(store as Arc<dyn IdentityStore>);
        let result = workforce_agent::runner::CURRENT_USER_ID
            .scope(uid.to_string(), async {
                tool.execute(json!({})).await.unwrap()
            })
            .await;
        assert!(result.success, "expected success, got {:?}", result.error);
        let out = result.output;
        assert_eq!(out["identity_id"], json!(uid.to_string()));
        assert_eq!(out["role"], json!("member"));
        assert_eq!(decision_for(&out, "own_data_rw"), "allow");
        assert_eq!(decision_for(&out, "agents_manage"), "deny");
        assert_eq!(decision_for(&out, "vault_shared_delete"), "deny");
    }

    /// In a talk an administrator's powers are a member's, and reported so;
    /// what would ask them is denied there. Elsewhere they are their own.
    #[tokio::test]
    async fn whoami_in_a_talk_reports_the_powers_it_really_has() {
        use workforce_agent::runner::{CURRENT_SESSION_KEY, CURRENT_USER_ID};
        let store = Arc::new(InMemoryStore::default());
        let identity = Identity::new("Admin", IdentityRole::SystemAdmin);
        let uid = identity.id.to_string();
        store.create(&identity).unwrap();
        let tool = make_tool(store as Arc<dyn IdentityStore>);
        let as_in = |channel: String| {
            CURRENT_USER_ID.scope(
                uid.clone(),
                CURRENT_SESSION_KEY.scope(channel, tool.execute(json!({}))),
            )
        };
        let talk = as_in(workforce_agent::talk::testing::new_channel(&uid))
            .await
            .unwrap()
            .output;
        assert_eq!(talk["role"], "member");
        assert_eq!(decision_for(&talk, "agents_manage"), "deny");
        assert_eq!(decision_for(&talk, "own_data_rw"), "allow");
        assert_eq!(decision_for(&talk, "own_data_destructive"), "deny");
        let own = as_in("desk".into()).await.unwrap().output;
        assert_eq!(own["role"], "system_admin");
        assert_eq!(decision_for(&own, "agents_manage"), "allow");
    }

    /// A role that holds back what a member has is reported as itself in a
    /// talk, with the powers it holds back.
    #[tokio::test]
    async fn whoami_in_a_talk_reports_a_role_stricter_than_a_members() {
        use workforce_agent::runner::{CURRENT_SESSION_KEY, CURRENT_USER_ID};
        let matrix = crate::authz::CapabilityMatrix::from_overrides(&[
            workforce_permissions::capability::CapabilityOverride {
                capability: "skills_author".into(),
                role: "guest-of-whoami".into(),
                decision: workforce_permissions::capability::CapabilityDecision::Deny,
                updated_at: chrono::Utc::now(),
                updated_by: None,
            },
        ]);
        let store = Arc::new(InMemoryStore::default());
        let mut identity = Identity::new("Guest", IdentityRole::Member);
        identity.role_key = "guest-of-whoami".into();
        let uid = identity.id.to_string();
        store.create(&identity).unwrap();
        let tool = tool_under(store as Arc<dyn IdentityStore>, matrix);
        let talk = CURRENT_USER_ID
            .scope(
                uid.clone(),
                CURRENT_SESSION_KEY.scope(
                    workforce_agent::talk::testing::new_channel(&uid),
                    tool.execute(json!({})),
                ),
            )
            .await
            .unwrap()
            .output;
        assert_eq!(talk["role"], "guest-of-whoami");
        assert_eq!(decision_for(&talk, "skills_author"), "deny");
        assert_eq!(decision_for(&talk, "own_data_rw"), "allow");
    }

    /// Only the email the sign-in provider verified, lately, is reported;
    /// an identity's own (typed) email never is.
    #[tokio::test]
    async fn whoami_reports_only_the_verified_email() {
        let store = Arc::new(InMemoryStore::default());
        let mut identity = Identity::new("Sam", IdentityRole::Member);
        identity.email = Some("typed@example.com".into());
        identity.linked_ids.insert(
            crate::verified_email::OIDC_LINKED_ID_KEY.into(),
            "sub-sam".into(),
        );
        identity.linked_ids.insert(
            crate::verified_email::OIDC_VERIFIED_EMAIL_KEY.into(),
            "sam@example.com".into(),
        );
        identity.linked_ids.insert(
            crate::verified_email::OIDC_VERIFIED_AT_KEY.into(),
            chrono::Utc::now().to_rfc3339(),
        );
        let mut typed = Identity::new("Typed", IdentityRole::Member);
        typed.email = Some("typed@example.com".into());
        store.create(&identity).unwrap();
        store.create(&typed).unwrap();
        let tool = make_tool(store as Arc<dyn IdentityStore>);
        let ask = |id: Uuid| {
            workforce_agent::runner::CURRENT_USER_ID.scope(id.to_string(), async {
                tool.execute(json!({})).await.unwrap().output
            })
        };
        assert_eq!(ask(identity.id).await["verified_email"], "sam@example.com");
        assert_eq!(ask(typed.id).await["verified_email"], Value::Null);
    }

    #[tokio::test]
    async fn whoami_reports_system_admin_capabilities() {
        let store = Arc::new(InMemoryStore::default());
        let identity = Identity::new("Admin User", IdentityRole::SystemAdmin);
        let uid = identity.id;
        store.create(&identity).unwrap();
        let tool = make_tool(store as Arc<dyn IdentityStore>);
        let result = workforce_agent::runner::CURRENT_USER_ID
            .scope(uid.to_string(), async {
                tool.execute(json!({})).await.unwrap()
            })
            .await;
        assert!(result.success, "expected success, got {:?}", result.error);
        let out = result.output;
        assert_eq!(out["role"], json!("system_admin"));
        assert_eq!(decision_for(&out, "agents_manage"), "allow");
        assert_eq!(decision_for(&out, "vault_shared_delete"), "allow");
        // Cross-user read stays deny even for an admin (system-only).
        assert_eq!(decision_for(&out, "crossuser_read"), "deny");
    }

    #[tokio::test]
    async fn whoami_reports_suspended_admin_as_non_admin() {
        use workforce_identity::types::IdentityStatus;
        let store = Arc::new(InMemoryStore::default());
        let identity = Identity::new("Suspended Admin", IdentityRole::SystemAdmin)
            .with_status(IdentityStatus::Suspended);
        let uid = identity.id;
        store.create(&identity).unwrap();
        let tool = make_tool(store as Arc<dyn IdentityStore>);
        let result = workforce_agent::runner::CURRENT_USER_ID
            .scope(uid.to_string(), async {
                tool.execute(json!({})).await.unwrap()
            })
            .await;
        assert!(result.success, "expected success, got {:?}", result.error);
        let out = result.output;
        // Role string is still factual, but admin capabilities are all denied.
        assert_eq!(out["role"], json!("system_admin"));
        assert_eq!(decision_for(&out, "agents_manage"), "deny");
        assert_eq!(decision_for(&out, "vault_shared_delete"), "deny");
        assert_eq!(decision_for(&out, "vault_shared_write"), "deny");
    }
}
