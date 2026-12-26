use std::collections::HashMap;

use eyre::Result;
use uuid::Uuid;

use crate::types::{Identity, IdentityRole, IdentityStatus};

/// Filter for listing identities. An empty filter returns the first page of
/// every identity; `search` matches `display_name` or `email` case-insensitively.
#[derive(Debug, Clone, Default)]
pub struct IdentityFilter {
    pub role: Option<IdentityRole>,
    pub status: Option<IdentityStatus>,
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// A change to a person's links, by the key each is under.
pub type LinksChange<'a> = &'a dyn Fn(&mut HashMap<String, String>);

/// What to make of an identity, as it is now: `Ok(false)` leaves it so.
pub type IdentityChange<'a> = &'a mut dyn FnMut(&mut Identity) -> Result<bool>;

/// Trait for identity persistence.
pub trait IdentityStore: Send + Sync {
    fn create(&self, identity: &Identity) -> Result<()>;
    fn get_by_id(&self, id: Uuid) -> Result<Option<Identity>>;
    fn get_by_email(&self, email: &str) -> Result<Option<Identity>>;
    /// Whose link this is: of several, always the same one's.
    fn get_by_linked_id(&self, platform: &str, platform_id: &str) -> Result<Option<Identity>>;
    /// Write every field of `identity` as given, whatever is kept by now. To
    /// alter someone's record, [`Self::change`] it.
    fn update(&self, identity: &Identity) -> Result<()>;
    /// Make `change` to identity `id` in one transaction, and answer it as it
    /// then is: `None` when there is no such identity. A `change` that fails
    /// saves nothing. It runs while the store is held: it must not use the
    /// store.
    fn change(&self, id: Uuid, change: IdentityChange<'_>) -> Result<Option<Identity>>;
    /// [`Self::change`] the links of identity `id`. `Ok(false)` when there is
    /// no such identity.
    fn change_links(&self, id: Uuid, change: LinksChange<'_>) -> Result<bool> {
        let changed = self.change(id, &mut |who| {
            change(&mut who.linked_ids);
            Ok(true)
        })?;
        Ok(changed.is_some())
    }
    fn delete(&self, id: Uuid) -> Result<()>;
    fn list(&self, filter: &IdentityFilter) -> Result<Vec<Identity>>;

    /// Total identities matching `filter`, ignoring its `limit`/`offset` — the
    /// page total for paginated listings.
    fn count_filtered(&self, filter: &IdentityFilter) -> Result<usize>;

    /// Total identities across the store.
    fn count(&self) -> Result<usize> {
        self.count_filtered(&IdentityFilter::default())
    }
}

/// Combined identity + team store.
///
/// Both `SqliteIdentityStore` and `PostgresIdentityStore` implement
/// every method on both [`IdentityStore`] and
/// [`crate::team::TeamStore`], so consumers that need both can hold
/// a single `Arc<dyn IdentityAndTeamStore>` instead of two separate
/// trait objects pointing at the same backend.
pub trait IdentityAndTeamStore:
    IdentityStore
    + crate::team::TeamStore
    + crate::remote_mcp_token::RemoteMcpTokenStore
    + crate::lifecycle::LifecycleOpStore
{
    /// Upcast to a bare `IdentityStore` trait object. The blanket
    /// `Arc::clone` + `as`-cast doesn't work across two unrelated
    /// trait objects, so each backend provides this explicitly.
    fn as_identity_store(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn IdentityStore>;

    /// Upcast to a bare `TeamStore` trait object.
    fn as_team_store(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn crate::team::TeamStore>;

    /// Upcast to a bare `RemoteMcpTokenStore` trait object.
    fn as_remote_mcp_token_store(
        self: std::sync::Arc<Self>,
    ) -> std::sync::Arc<dyn crate::remote_mcp_token::RemoteMcpTokenStore>;

    /// Upcast to a bare `LifecycleOpStore` trait object.
    fn as_lifecycle_op_store(
        self: std::sync::Arc<Self>,
    ) -> std::sync::Arc<dyn crate::lifecycle::LifecycleOpStore>;
}

/// What both stores do alike.
#[cfg(test)]
pub(crate) mod contract {
    use std::sync::Arc;

    use super::*;

    pub(crate) fn one_link_of_several(store: &dyn IdentityStore) {
        let held = |n: u8| Identity::new(format!("P{n}"), IdentityRole::Member);
        let several: Vec<_> = (0..4)
            .map(|n| held(n).with_linked_id("desk", "mac"))
            .collect();
        for person in &several {
            store.create(person).unwrap();
        }
        let first = several.iter().map(|p| p.id).min().unwrap();
        for person in &several {
            let found = store.get_by_linked_id("desk", "mac").unwrap().unwrap();
            assert_eq!(found.id, first);
            store.update(person).unwrap();
        }
    }

    pub(crate) async fn changing_links(store: Arc<dyn IdentityStore>) {
        let person = Identity::new("Sam", IdentityRole::Member)
            .with_email("sam@example.com")
            .with_linked_id("slack", "U1");
        store.create(&person).unwrap();
        let changing: Vec<_> = (0..12)
            .map(|n| {
                let (store, id) = (Arc::clone(&store), person.id);
                tokio::task::spawn_blocking(move || {
                    store.change_links(id, &|links| {
                        links.insert(format!("k{n}"), format!("d{n}"));
                    })
                })
            })
            .collect();
        for changed in changing {
            assert!(changed.await.unwrap().unwrap());
        }
        let now = store.get_by_id(person.id).unwrap().unwrap();
        assert_eq!(now.linked_ids.len(), 13, "{:?}", now.linked_ids);
        assert_eq!(now.linked_ids["slack"], "U1");
        assert_eq!(now.email, person.email);

        store
            .change_links(person.id, &|links| links.retain(|_, id| id != "d3"))
            .unwrap();
        let now = store.get_by_id(person.id).unwrap().unwrap();
        assert_eq!(now.linked_ids.len(), 12);
        assert!(!now.linked_ids.contains_key("k3"));
        assert!(!store.change_links(Uuid::new_v4(), &|_| {}).unwrap());
    }

    /// `stores`: each a hub's own, of the same people.
    pub(crate) async fn changing_a_person(stores: [Arc<dyn IdentityStore>; 2]) {
        type Edit = fn(&mut Identity);
        let edits: [Edit; 5] = [
            |who| who.display_name = "Samira".into(),
            |who| who.email = Some("samira@example.com".into()),
            |who| who.password_hash = Some("hash".into()),
            |who| who.set_role(IdentityRole::Manager),
            |who| who.status = IdentityStatus::Suspended,
        ];
        for round in 0..8 {
            let person = Identity::new("Sam", IdentityRole::Member)
                .with_email(format!("sam{round}@example.com"));
            stores[0].create(&person).unwrap();
            let id = person.id;
            let changing: Vec<_> = (0..12)
                .map(|n| {
                    let store = Arc::clone(&stores[n % 2]);
                    tokio::task::spawn_blocking(move || {
                        store.change(id, &mut |who| {
                            match edits.get(n) {
                                Some(edit) => edit(who),
                                None => who.link_id(format!("k{n}"), "d"),
                            }
                            Ok(true)
                        })
                    })
                })
                .collect();
            for changed in changing {
                assert!(changed.await.unwrap().unwrap().is_some());
            }
            let now = stores[1].get_by_id(id).unwrap().unwrap();
            assert_eq!(now.display_name, "Samira");
            assert_eq!(now.email.as_deref(), Some("samira@example.com"));
            assert_eq!(now.password_hash.as_deref(), Some("hash"));
            assert_eq!(now.role, IdentityRole::Manager);
            assert_eq!(now.status, IdentityStatus::Suspended);
            assert_eq!(now.linked_ids.len(), 7, "{:?}", now.linked_ids);
            assert!(now.updated_at > person.updated_at);
            stores[0].delete(id).unwrap();
        }

        let store = &stores[0];
        let person = Identity::new("Sam", IdentityRole::Member);
        store.create(&person).unwrap();
        let mut rename = |answer: Result<bool>| {
            let mut answer = Some(answer);
            store.change(person.id, &mut |who| {
                who.display_name = "Alex".into();
                answer.take().unwrap()
            })
        };
        assert!(rename(Err(eyre::eyre!("no"))).is_err());
        let left = rename(Ok(false)).unwrap().unwrap();
        assert_eq!(left.display_name, "Sam");
        let kept = store.get_by_id(person.id).unwrap().unwrap();
        assert_eq!(kept.display_name, "Sam");
        assert_eq!(kept.updated_at, left.updated_at);
        let nobody = store.change(Uuid::new_v4(), &mut |_| Ok(true)).unwrap();
        assert!(nobody.is_none());
    }
}
