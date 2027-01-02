use std::collections::HashMap;

use chrono::Utc;
use eyre::{ensure, Result};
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

/// What to make of several identities together, as they are now: `Ok(false)`
/// leaves them so.
pub type PeopleChange<'a> = &'a mut dyn FnMut(&mut [Identity]) -> Result<bool>;

/// Whom a [`PeopleChange`] is made to.
#[derive(Debug, Clone, Copy)]
pub enum Whom<'a> {
    /// These, in this order.
    These(&'a [Uuid]),
    /// Everyone linked to `linked` under one of `keys`, and `and` too.
    Linked {
        linked: &'a str,
        keys: &'a [String],
        and: Uuid,
    },
    /// `one`, changed with everyone else held too: no one else is saved. It
    /// fails when the links of one who may have one of `links` can't be read.
    Among {
        one: Uuid,
        links: &'a [(String, String)],
    },
}

impl Whom<'_> {
    /// Whether a change saves `id`, held by this.
    pub(crate) fn saves(&self, id: Uuid) -> bool {
        match self {
            Self::Among { one, .. } => *one == id,
            _ => true,
        }
    }

    /// Whether this can be more than one identity.
    #[cfg(feature = "postgres")]
    pub(crate) fn are_several(&self) -> bool {
        !matches!(self, Self::These([] | [_]))
    }
}

/// An identity held to be changed.
pub(crate) struct Held {
    pub who: Identity,
    /// Whether its links could be read. When not, `who` has none, and those
    /// stored are left as they are.
    pub has_links_read: bool,
    /// Whether the change made was to their links, which are only then saved.
    pub are_links_changed: bool,
}

/// Make `change` to `held`, and answer whether to save them. Someone whose
/// links can't be read can only be suspended.
pub(crate) fn change_held(
    held: &mut [Held],
    whom: Whom<'_>,
    change: PeopleChange<'_>,
) -> Result<bool> {
    let mut people: Vec<_> = held.iter().map(|h| h.who.clone()).collect();
    if !change(&mut people)? {
        return Ok(false);
    }
    let is_alone = held.iter().filter(|h| whom.saves(h.who.id)).count() == 1;
    let now = Utc::now();
    for (held, mut who) in held.iter_mut().zip(people) {
        if !whom.saves(held.who.id) {
            continue;
        }
        let is_suspension = is_alone
            && held.who.status != IdentityStatus::Suspended
            && who.status == IdentityStatus::Suspended
            && who.linked_ids.is_empty();
        ensure!(
            held.has_links_read || is_suspension,
            "the links of identity {} can't be read",
            held.who.id
        );
        who.updated_at = now;
        held.are_links_changed = held.has_links_read && who.linked_ids != held.who.linked_ids;
        held.who = who;
    }
    Ok(true)
}

/// `held`, whom a change to [`Whom::Linked`] is made to, if the links of each
/// can be read: known before the change is begun.
pub(crate) fn ensure_all_read(held: Vec<Held>) -> Result<Vec<Held>> {
    match held.iter().find(|h| !h.has_links_read) {
        Some(h) => eyre::bail!("the links of identity {} can't be read", h.who.id),
        None => Ok(held),
    }
}

/// Trait for identity persistence.
pub trait IdentityStore: Send + Sync {
    fn create(&self, identity: &Identity) -> Result<()>;
    fn get_by_id(&self, id: Uuid) -> Result<Option<Identity>>;
    fn get_by_email(&self, email: &str) -> Result<Option<Identity>>;
    /// Whose link this is: of several, always the same one's.
    fn get_by_linked_id(&self, platform: &str, platform_id: &str) -> Result<Option<Identity>>;
    /// Make `change` to `whom` in one transaction, and answer them as they
    /// then are, without any there is no such identity for. They are saved in
    /// the order given. A `change` that fails saves nothing. It runs while the
    /// store is held: it must not use the store.
    fn change_people(&self, whom: Whom<'_>, change: PeopleChange<'_>) -> Result<Vec<Identity>>;
    /// [`Self::change_people`] identity `id` alone: `None` when there is no
    /// such identity.
    fn change(&self, id: Uuid, change: IdentityChange<'_>) -> Result<Option<Identity>> {
        let changed = self.change_people(Whom::These(&[id]), &mut |people| match people {
            [who] => change(who),
            _ => Ok(false),
        })?;
        Ok(changed.into_iter().next())
    }
    /// Write every field of `identity` as given, whatever is kept by now.
    #[cfg(any(test, feature = "test-support"))]
    fn update(&self, identity: &Identity) -> Result<()> {
        self.change(identity.id, &mut |now| {
            *now = identity.clone();
            Ok(true)
        })?;
        Ok(())
    }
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
    /// Delete identity `id` if it is still as provisioning made it: a member
    /// named by their email, with no link and no password. A store that can't
    /// tell leaves it, as `Ok(false)` does.
    fn delete_unused(&self, _id: Uuid) -> Result<bool> {
        Ok(false)
    }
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
        let rename = |answer: Result<bool>| {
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

    /// `stores`: each a hub's own, of the same people.
    pub(crate) async fn a_link_moved_between_people(stores: [Arc<dyn IdentityStore>; 2]) {
        const KEYS: [&str; 2] = ["ios_device:phone", "ios_device"];
        let holds = |who: &Identity| who.linked_ids.values().any(|id| id == "phone");
        let people: Vec<_> = (0..4)
            .map(|n| Identity::new(format!("P{n}"), IdentityRole::Member))
            .map(|who| who.with_linked_id("slack", "U1"))
            .collect();
        for person in &people {
            stores[0].create(person).unwrap();
        }
        let ids: Vec<_> = people.iter().map(|p| p.id).collect();
        for _ in 0..8 {
            let moving: Vec<_> = (0..16)
                .map(|n| {
                    let store = Arc::clone(&stores[n % 2]);
                    let (from, to) = (ids[n % 3], ids[n % 3 + 1]);
                    tokio::task::spawn_blocking(move || {
                        if n % 4 == 0 {
                            return store.change_people(Whom::These(&[from, to]), &mut |both| {
                                let links = std::mem::take(&mut both[0].linked_ids);
                                both[1].linked_ids.extend(links);
                                Ok(true)
                            });
                        }
                        let whom = Whom::Linked {
                            linked: "phone",
                            keys: &KEYS.map(String::from),
                            and: to,
                        };
                        store.change_people(whom, &mut |holders| {
                            for who in holders {
                                who.linked_ids.retain(|_, id| id != "phone");
                                if who.id == to {
                                    who.link_id(KEYS[n % 2], "phone");
                                }
                            }
                            Ok(true)
                        })
                    })
                })
                .collect();
            for moved in moving {
                assert!(!moved.await.unwrap().unwrap().is_empty());
            }
            let now = stores[1].list(&IdentityFilter::default()).unwrap();
            assert_eq!(now.iter().filter(|who| holds(who)).count(), 1, "{now:?}");
        }
        let nobodys = Whom::Linked {
            linked: "tablet",
            keys: &KEYS.map(String::from),
            and: Uuid::new_v4(),
        };
        let nobody = stores[0].change_people(nobodys, &mut |_| Ok(true)).unwrap();
        assert!(nobody.is_empty());
    }

    pub(crate) fn two_people_together(store: &dyn IdentityStore) {
        let from = Identity::new("Sam", IdentityRole::Member)
            .with_email("sam@example.com")
            .with_linked_id("slack", "U1");
        let into = Identity::new("Alex", IdentityRole::Member);
        for who in [&from, &into] {
            store.create(who).unwrap();
        }
        let ids = [from.id, into.id];
        let hand_over = |people: &mut [Identity]| {
            let [from, into] = people else {
                eyre::bail!("someone is gone");
            };
            into.email = from.email.take();
            into.linked_ids = std::mem::take(&mut from.linked_ids);
            Ok(())
        };
        let read = |id| store.get_by_id(id).unwrap().unwrap();

        let refused = store.change_people(Whom::These(&ids), &mut |people| {
            hand_over(people)?;
            eyre::bail!("no")
        });
        assert!(refused.is_err());
        let left = store.change_people(Whom::These(&ids), &mut |people| {
            hand_over(people)?;
            Ok(false)
        });
        assert_eq!(left.unwrap()[0].email, from.email);
        let with_nobody = store.change_people(Whom::These(&[from.id, Uuid::new_v4()]), &mut |p| {
            hand_over(p)?;
            Ok(true)
        });
        assert!(with_nobody.is_err());
        assert_eq!(read(from.id).email, from.email);
        assert_eq!(read(from.id).linked_ids, from.linked_ids);
        assert_eq!(read(into.id).email, None);

        let changed = store.change_people(Whom::These(&ids), &mut |people| {
            hand_over(people)?;
            Ok(true)
        });
        let changed: Vec<_> = changed.unwrap().iter().map(|who| who.id).collect();
        assert_eq!(changed, ids);
        assert_eq!(read(from.id).email, None);
        assert!(read(from.id).linked_ids.is_empty());
        assert_eq!(read(into.id).email, from.email);
        assert_eq!(read(into.id).linked_ids, from.linked_ids);
    }

    pub(crate) fn unused_ones_deleted(store: &dyn IdentityStore) {
        let made = |email: &str| {
            Identity::new(email, IdentityRole::Member)
                .with_email(email)
                .with_status(IdentityStatus::AutoProvisioned)
        };
        let [mut named, mut raised] = ["b@example.com", "c@example.com"].map(made);
        named.display_name = "Sam".into();
        raised.set_role(IdentityRole::SystemAdmin);
        let used = [
            named,
            raised,
            made("d@example.com").with_linked_id("slack", "U1"),
            made("e@example.com").with_password_hash("x"),
            made("f@example.com").with_status(IdentityStatus::Active),
        ];
        let unused = made("a@example.com");
        for who in used.iter().chain([&unused]) {
            store.create(who).unwrap();
        }
        for who in &used {
            assert!(!store.delete_unused(who.id).unwrap(), "{who:?}");
            assert!(store.get_by_id(who.id).unwrap().is_some());
        }
        assert!(store.delete_unused(unused.id).unwrap());
        assert!(store.get_by_id(unused.id).unwrap().is_none());
        assert!(!store.delete_unused(unused.id).unwrap());
    }

    /// `id`'s links can't be read.
    pub(crate) fn only_suspended(store: &dyn IdentityStore, id: Uuid) {
        let other = Identity::new("Alex", IdentityRole::Member);
        store.create(&other).unwrap();
        let rename = &mut |who: &mut Identity| {
            who.display_name = "Alex".into();
            Ok(true)
        };
        assert!(store.change(id, rename).is_err());
        let suspend = |who: &mut Identity| who.status = IdentityStatus::Suspended;
        let relinked = store.change(id, &mut |who| {
            suspend(who);
            who.link_id("slack", "U2");
            Ok(true)
        });
        assert!(relinked.is_err());
        let both = store.change_people(Whom::These(&[id, other.id]), &mut |people| {
            people.iter_mut().for_each(suspend);
            Ok(true)
        });
        assert!(both.is_err());
        let status = |id| store.get_by_id(id).unwrap().unwrap().status;
        assert_eq!(status(id), IdentityStatus::Active);
        assert_eq!(status(other.id), IdentityStatus::Active);

        let suspended = store.change(id, &mut |who| {
            suspend(who);
            Ok(true)
        });
        assert!(suspended.unwrap().is_some());
        assert_eq!(status(id), IdentityStatus::Suspended);
        assert!(store.change_links(id, &|links| links.clear()).is_err());

        let linked = Whom::Linked {
            linked: "phone",
            keys: &["ios_device".to_string()],
            and: id,
        };
        let mut is_begun = false;
        let changed = store.change_people(linked, &mut |_| {
            is_begun = true;
            Ok(true)
        });
        assert!(changed.is_err() && !is_begun);
    }
}
