//! The phones paired with this computer, and the offers they are paired
//! from, in Postgres: any copy of the hub may make an offer, take a claim
//! on it, or remove a phone another copy holds the link of.

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::store::DeskStore;

/// How long an offer may be claimed.
pub const OFFER_SECS: i32 = 120;
/// How long a claimed offer waits on the person to allow the phone.
pub const ALLOW_SECS: i32 = 600;
/// How long an offer's row is kept, to say why a late scan is refused.
const OFFER_KEPT_DAYS: i32 = 1;

/// The state key of the switch over every phone's `may_run`: unset, each
/// phone's own applies.
pub const MAY_RUN: &str = "desk.phones.may_run";

/// The SHA-256 a pairing secret or a relay pass is kept as.
pub type SecretHash = [u8; 32];

pub fn hash_secret(secret: &[u8]) -> SecretHash {
    Sha256::digest(secret).into()
}

/// A phone's public keys: the X25519 key its link is made with, and the
/// P-256 point its approvals are signed with, which a phone with no
/// passcode has none of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneKeys {
    pub link: [u8; 32],
    pub approval: Option<[u8; 65]>,
}

/// A phone the person allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPhone {
    pub name: String,
    pub keys: PhoneKeys,
    pub pass_hash: SecretHash,
    pub may_run: bool,
}

/// A phone as kept, removed or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phone {
    pub id: Uuid,
    pub person: String,
    pub name: String,
    pub keys: PhoneKeys,
    pub pass_hash: SecretHash,
    /// Its own switch, whatever the one over every phone says.
    pub may_run: bool,
    pub paired_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub removed_at: Option<DateTime<Utc>>,
}

/// What a phone may do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// Paired: `may_run` is its own switch and the one over every phone.
    Paired {
        person: String,
        may_run: bool,
    },
    Removed,
}

/// An offer to pair that may still be claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub id: Uuid,
    pub person: String,
    pub secret_hash: SecretHash,
    pub expires_at: DateTime<Utc>,
}

/// What came of a claim on an offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    /// This claim took it: the phone waits on `person` to allow it.
    Taken {
        person: String,
    },
    Used,
    Expired,
    /// No such offer, or not its secret.
    Unknown,
}

const PHONE: &str = "id, person, name, link_key, approval_key, pass_hash, may_run, paired_at, \
     last_seen_at, removed_at";

fn bytes<const N: usize>(kept: &[u8]) -> Result<[u8; N]> {
    kept.try_into()
        .with_context(|| format!("{} bytes kept where {N} belong", kept.len()))
}

fn phone_of(r: &Row) -> Result<Phone> {
    Ok(Phone {
        id: r.try_get("id")?,
        person: r.try_get("person")?,
        name: r.try_get("name")?,
        keys: PhoneKeys {
            link: bytes(r.try_get("link_key")?)?,
            approval: r
                .try_get::<_, Option<&[u8]>>("approval_key")?
                .map(bytes)
                .transpose()?,
        },
        pass_hash: bytes(r.try_get("pass_hash")?)?,
        may_run: r.try_get("may_run")?,
        paired_at: r.try_get("paired_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
        removed_at: r.try_get("removed_at")?,
    })
}

fn offer_of(r: &Row) -> Result<Offer> {
    Ok(Offer {
        id: r.try_get("id")?,
        person: r.try_get("person")?,
        secret_hash: bytes(r.try_get("secret_hash")?)?,
        expires_at: r.try_get("expires_at")?,
    })
}

impl DeskStore {
    /// Offers to pair a phone with `person`, for [`OFFER_SECS`].
    pub async fn phone_offer_put(&self, person: &str, secret_hash: &SecretHash) -> Result<Offer> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM desk_phone_pairings \
                 WHERE expires_at < now() - make_interval(days => $1)",
                &[&OFFER_KEPT_DAYS],
            )
            .await
            .context("forgetting old offers to pair")?;
        let row = client
            .query_one(
                "INSERT INTO desk_phone_pairings (id, person, secret_hash, expires_at) \
                 VALUES ($1, $2, $3, now() + make_interval(secs => $4::int)) \
                 RETURNING id, person, secret_hash, expires_at",
                &[
                    &Uuid::new_v4(),
                    &person,
                    &secret_hash.as_slice(),
                    &OFFER_SECS,
                ],
            )
            .await
            .context("keeping an offer to pair")?;
        offer_of(&row)
    }

    /// Offer `id`, while it may still be claimed.
    pub async fn phone_offer(&self, id: Uuid) -> Result<Option<Offer>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT id, person, secret_hash, expires_at FROM desk_phone_pairings \
                 WHERE id = $1 AND claimed_at IS NULL AND expires_at > now()",
                &[&id],
            )
            .await
            .context("reading an offer to pair")?
            .as_ref()
            .map(offer_of)
            .transpose()
    }

    /// Claims offer `id` for the phone that knows its secret. Of claims at
    /// once, on any copies of the hub, one takes it. A wrong secret leaves
    /// it as it was.
    pub async fn phone_offer_claim(&self, id: Uuid, secret_hash: &SecretHash) -> Result<Claimed> {
        let client = self.pool().get().await?;
        let taken = client
            .query_opt(
                "UPDATE desk_phone_pairings SET claimed_at = now() \
                 WHERE id = $1 AND secret_hash = $2 AND claimed_at IS NULL \
                   AND expires_at > now() \
                 RETURNING person",
                &[&id, &secret_hash.as_slice()],
            )
            .await
            .context("claiming an offer to pair")?;
        if let Some(row) = taken {
            return Ok(Claimed::Taken {
                person: row.try_get(0)?,
            });
        }
        let used = client
            .query_opt(
                "SELECT claimed_at IS NOT NULL FROM desk_phone_pairings \
                 WHERE id = $1 AND secret_hash = $2",
                &[&id, &secret_hash.as_slice()],
            )
            .await
            .context("reading why an offer wasn't claimed")?
            .map(|r| r.try_get::<_, bool>(0))
            .transpose()?;
        Ok(match used {
            Some(true) => Claimed::Used,
            Some(false) => Claimed::Expired,
            None => Claimed::Unknown,
        })
    }

    /// Keeps `new` as a phone of the person whose claimed offer `offer` is,
    /// once and within [`ALLOW_SECS`] of the claim. None when the offer has
    /// no claim waiting. An earlier pairing of the same link key is removed
    /// by it.
    pub async fn phone_pair(&self, offer: Uuid, new: &NewPhone) -> Result<Option<Phone>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let Some(person) = tx
            .query_opt(
                "UPDATE desk_phone_pairings SET paired_at = now() \
                 WHERE id = $1 AND paired_at IS NULL \
                   AND claimed_at > now() - make_interval(secs => $2::int) \
                 RETURNING person",
                &[&offer, &ALLOW_SECS],
            )
            .await
            .context("settling an offer to pair")?
            .map(|r| r.try_get::<_, String>(0))
            .transpose()?
        else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE desk_phones SET removed_at = now(), approval_key = NULL \
             WHERE link_key = $1 AND removed_at IS NULL",
            &[&new.keys.link.as_slice()],
        )
        .await
        .context("removing a phone's earlier pairing")?;
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO desk_phones \
                       (id, person, name, link_key, approval_key, pass_hash, may_run, paired_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, now()) RETURNING {PHONE}"
                ),
                &[
                    &Uuid::new_v4(),
                    &person,
                    &new.name,
                    &new.keys.link.as_slice(),
                    &new.keys.approval.as_ref().map(<[u8; 65]>::as_slice),
                    &new.pass_hash.as_slice(),
                    &new.may_run,
                ],
            )
            .await
            .context("keeping a phone")?;
        let phone = phone_of(&row)?;
        tx.commit().await?;
        Ok(Some(phone))
    }

    /// Phone `id`, removed or not.
    pub async fn phone(&self, id: Uuid) -> Result<Option<Phone>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!("SELECT {PHONE} FROM desk_phones WHERE id = $1"),
                &[&id],
            )
            .await
            .context("reading a phone")?
            .as_ref()
            .map(phone_of)
            .transpose()
    }

    /// The phones paired now, oldest first.
    pub async fn phones(&self) -> Result<Vec<Phone>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {PHONE} FROM desk_phones WHERE removed_at IS NULL \
                     ORDER BY paired_at, id"
                ),
                &[],
            )
            .await
            .context("reading the phones")?
            .iter()
            .map(phone_of)
            .collect()
    }

    /// What phone `id` may do now; None for one never paired.
    pub async fn phone_standing(&self, id: Uuid) -> Result<Option<Standing>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT person, removed_at IS NOT NULL, \
                   may_run AND coalesce( \
                     (SELECT value = 'true'::jsonb FROM state WHERE key = $2), true) \
                 FROM desk_phones WHERE id = $1",
                &[&id, &MAY_RUN],
            )
            .await
            .context("reading what a phone may do")?
            .map(|r| {
                Ok(match r.try_get(1)? {
                    true => Standing::Removed,
                    false => Standing::Paired {
                        person: r.try_get(0)?,
                        may_run: r.try_get(2)?,
                    },
                })
            })
            .transpose()
    }

    /// Phone `id` is connected now.
    pub async fn phone_seen(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phones SET last_seen_at = now() \
                 WHERE id = $1 AND removed_at IS NULL",
                &[&id],
            )
            .await
            .context("keeping when a phone was last seen")?;
        Ok(())
    }

    /// Changes phone `id`'s name, its `may_run`, or both, and leaves what
    /// isn't given; None for one that isn't paired.
    pub async fn phone_change(
        &self,
        id: Uuid,
        name: Option<&str>,
        may_run: Option<bool>,
    ) -> Result<Option<Phone>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE desk_phones SET name = coalesce($2, name), \
                       may_run = coalesce($3, may_run) \
                     WHERE id = $1 AND removed_at IS NULL RETURNING {PHONE}"
                ),
                &[&id, &name, &may_run],
            )
            .await
            .context("changing a phone")?
            .as_ref()
            .map(phone_of)
            .transpose()
    }

    /// Removes phone `id`, and its approval key with it: whether it was
    /// paired.
    pub async fn phone_remove(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let removed = client
            .execute(
                "UPDATE desk_phones SET removed_at = now(), approval_key = NULL \
                 WHERE id = $1 AND removed_at IS NULL",
                &[&id],
            )
            .await
            .context("removing a phone")?;
        Ok(removed == 1)
    }

    /// Everyone with phones, removed or not, or offers to pair one, and how
    /// many each.
    pub async fn phone_people(&self) -> Result<Vec<(String, u64)>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT person, count(*) FROM ( \
                   SELECT person FROM desk_phones \
                   UNION ALL SELECT person FROM desk_phone_pairings) held \
                 GROUP BY person ORDER BY person",
                &[],
            )
            .await
            .context("counting people's phones")?
            .iter()
            .map(|r| Ok((r.try_get(0)?, u64::try_from(r.try_get::<_, i64>(1)?)?)))
            .collect()
    }

    /// Hands every phone and offer of `from` to `into`.
    pub async fn phones_reassign(&self, from: &str, into: &str) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "WITH offers AS ( \
                   UPDATE desk_phone_pairings SET person = $2 WHERE person = $1) \
                 UPDATE desk_phones SET person = $2 WHERE person = $1",
                &[&from, &into],
            )
            .await
            .context("handing on a person's phones")?;
        Ok(())
    }

    /// Erases every phone and offer of `person`, who is being erased.
    pub async fn phones_forget(&self, person: &str) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "WITH offers AS (DELETE FROM desk_phone_pairings WHERE person = $1) \
                 DELETE FROM desk_phones WHERE person = $1",
                &[&person],
            )
            .await
            .context("erasing a person's phones")?;
        Ok(())
    }

    /// Whether any phone may run things, by the switch over them all.
    pub async fn phones_may_run(&self) -> Result<bool> {
        Ok(self
            .state(MAY_RUN)
            .await?
            .is_none_or(|e| e.value == serde_json::Value::Bool(true)))
    }

    pub async fn set_phones_may_run(&self, on: bool) -> Result<()> {
        self.put_state(MAY_RUN, &on.into()).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_postgres::test_support::with_test_pool;

    const PERSON: &str = "person-1";

    fn new_phone(link: u8, may_run: bool) -> NewPhone {
        let mut point = [7; 65];
        point[0] = 4;
        NewPhone {
            name: "Pocket".into(),
            keys: PhoneKeys {
                link: [link; 32],
                approval: Some(point),
            },
            pass_hash: hash_secret(b"pass"),
            may_run,
        }
    }

    async fn claimed(store: &DeskStore) -> Uuid {
        let hash = hash_secret(b"one time");
        let offer = store.phone_offer_put(PERSON, &hash).await.unwrap();
        assert_eq!(
            store.phone_offer_claim(offer.id, &hash).await.unwrap(),
            Claimed::Taken {
                person: PERSON.into()
            }
        );
        offer.id
    }

    async fn paired(store: &DeskStore, new: &NewPhone) -> Phone {
        let offer = claimed(store).await;
        store.phone_pair(offer, new).await.unwrap().unwrap()
    }

    fn standing(may_run: bool) -> Option<Standing> {
        Some(Standing::Paired {
            person: PERSON.into(),
            may_run,
        })
    }

    async fn run(store: &DeskStore, sql: &str) -> Result<u64, tokio_postgres::Error> {
        store.pool().get().await.unwrap().execute(sql, &[]).await
    }

    #[tokio::test]
    async fn an_offer_is_claimed_once_with_its_secret_and_in_time() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            let other = DeskStore::from_pool(pool);
            let hash = hash_secret(b"one time");
            let offer = store.phone_offer_put(PERSON, &hash).await.unwrap();
            let left = offer.expires_at - Utc::now();
            assert!(left <= chrono::Duration::seconds(i64::from(OFFER_SECS) + 5));
            assert!(left > chrono::Duration::seconds(i64::from(OFFER_SECS) - 30));
            assert_eq!(
                other.phone_offer(offer.id).await.unwrap().as_ref(),
                Some(&offer),
                "any copy of the hub reads it"
            );
            assert_eq!(
                other
                    .phone_offer_claim(offer.id, &hash_secret(b"guess"))
                    .await
                    .unwrap(),
                Claimed::Unknown
            );
            assert_eq!(
                store
                    .phone_offer_claim(Uuid::new_v4(), &hash)
                    .await
                    .unwrap(),
                Claimed::Unknown
            );

            let claims = futures::future::join_all((0..8).map(|n| {
                let copy = if n % 2 == 0 { &store } else { &other };
                copy.phone_offer_claim(offer.id, &hash)
            }))
            .await;
            let taken = claims
                .iter()
                .filter(|c| matches!(c, Ok(Claimed::Taken { .. })))
                .count();
            assert_eq!(taken, 1, "{claims:?}");
            assert_eq!(
                claims
                    .iter()
                    .filter(|c| matches!(c, Ok(Claimed::Used)))
                    .count(),
                7,
                "{claims:?}"
            );
            assert_eq!(store.phone_offer(offer.id).await.unwrap(), None);

            let late = store.phone_offer_put(PERSON, &hash).await.unwrap();
            run(
                &store,
                "UPDATE desk_phone_pairings SET expires_at = now() - interval '1 second' \
                 WHERE claimed_at IS NULL",
            )
            .await
            .unwrap();
            assert_eq!(store.phone_offer(late.id).await.unwrap(), None);
            assert_eq!(
                store.phone_offer_claim(late.id, &hash).await.unwrap(),
                Claimed::Expired
            );

            run(
                &store,
                "UPDATE desk_phone_pairings SET expires_at = now() - interval '2 days'",
            )
            .await
            .unwrap();
            store.phone_offer_put(PERSON, &hash).await.unwrap();
            assert_eq!(
                store.phone_offer_claim(late.id, &hash).await.unwrap(),
                Claimed::Unknown,
                "an old offer is forgotten when the next is made"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_is_paired_once_from_a_claimed_offer() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let hash = hash_secret(b"one time");
            let unclaimed = store.phone_offer_put(PERSON, &hash).await.unwrap();
            let new = new_phone(1, true);
            assert_eq!(store.phone_pair(unclaimed.id, &new).await.unwrap(), None);
            assert_eq!(store.phone_pair(Uuid::new_v4(), &new).await.unwrap(), None);

            let offer = claimed(&store).await;
            let (a, b) = tokio::join!(store.phone_pair(offer, &new), store.phone_pair(offer, &new));
            let made: Vec<Phone> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
            let [phone] = made.as_slice() else {
                panic!("one phone from one offer: {made:?}");
            };
            assert_eq!(
                (&phone.person, &phone.name, &phone.keys, phone.may_run),
                (&PERSON.to_string(), &new.name, &new.keys, true)
            );
            assert_eq!(phone.pass_hash, new.pass_hash);
            assert_eq!(store.phone(phone.id).await.unwrap().as_ref(), Some(phone));

            let stale = claimed(&store).await;
            run(
                &store,
                "UPDATE desk_phone_pairings SET claimed_at = now() - interval '11 minutes' \
                 WHERE paired_at IS NULL",
            )
            .await
            .unwrap();
            assert_eq!(
                store.phone_pair(stale, &new_phone(2, true)).await.unwrap(),
                None,
                "nobody allowed it in time"
            );

            let again = paired(&store, &new_phone(1, false)).await;
            assert_eq!(
                store.phone_standing(phone.id).await.unwrap(),
                Some(Standing::Removed),
                "one device is one phone"
            );
            assert_eq!(store.phones().await.unwrap(), [again]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_runs_things_only_while_its_switch_and_the_one_over_all_are_on() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let on = paired(&store, &new_phone(1, true)).await.id;
            let off = paired(&store, &new_phone(2, false)).await.id;
            assert!(store.phones_may_run().await.unwrap());
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(true));
            assert_eq!(store.phone_standing(off).await.unwrap(), standing(false));

            store.set_phones_may_run(false).await.unwrap();
            assert!(!store.phones_may_run().await.unwrap());
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(false));
            assert!(
                store.phone(on).await.unwrap().unwrap().may_run,
                "its own switch stays as it was set"
            );
            store.set_phones_may_run(true).await.unwrap();
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(true));
            assert_eq!(store.phone_standing(off).await.unwrap(), standing(false));

            for broken in [serde_json::json!("true"), serde_json::Value::Null] {
                store.put_state(MAY_RUN, &broken).await.unwrap();
                assert!(!store.phones_may_run().await.unwrap(), "{broken}");
                assert_eq!(store.phone_standing(on).await.unwrap(), standing(false));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_removed_phone_is_known_but_can_do_and_sign_nothing() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, &new_phone(1, true)).await;
            assert_eq!(phone.last_seen_at, None);
            store.phone_seen(phone.id).await.unwrap();
            let renamed = store
                .phone_change(phone.id, Some("Spare"), None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((renamed.name.as_str(), renamed.may_run), ("Spare", true));
            assert!(renamed.last_seen_at.is_some());
            let held = store
                .phone_change(phone.id, None, Some(false))
                .await
                .unwrap()
                .unwrap();
            assert_eq!((held.name.as_str(), held.may_run), ("Spare", false));

            assert!(store.phone_remove(phone.id).await.unwrap());
            assert!(!store.phone_remove(phone.id).await.unwrap());
            let kept = store.phone(phone.id).await.unwrap().unwrap();
            assert!(kept.removed_at.is_some());
            assert_eq!(kept.keys.link, phone.keys.link);
            assert_eq!(kept.keys.approval, None);
            assert_eq!(
                store.phone_standing(phone.id).await.unwrap(),
                Some(Standing::Removed)
            );
            assert!(store.phones().await.unwrap().is_empty());
            assert_eq!(
                store
                    .phone_change(phone.id, Some("Back"), Some(true))
                    .await
                    .unwrap(),
                None
            );
            store.phone_seen(phone.id).await.unwrap();
            assert_eq!(
                store.phone(phone.id).await.unwrap().unwrap().last_seen_at,
                kept.last_seen_at
            );
            assert!(
                run(
                    &store,
                    "UPDATE desk_phones SET approval_key = '\\x04'::bytea || \
                       decode(repeat('07', 64), 'hex')"
                )
                .await
                .is_err(),
                "a removed phone never holds an approval key"
            );
            assert_eq!(store.phone_standing(Uuid::new_v4()).await.unwrap(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_with_no_passcode_has_no_approval_key() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = NewPhone {
                keys: PhoneKeys {
                    link: [3; 32],
                    approval: None,
                },
                ..new_phone(3, false)
            };
            assert_eq!(paired(&store, &new).await.keys, new.keys);
            let offer = claimed(&store).await;
            let compressed = NewPhone {
                keys: PhoneKeys {
                    link: [4; 32],
                    approval: Some([2; 65]),
                },
                ..new
            };
            assert!(store.phone_pair(offer, &compressed).await.is_err());
            assert!(
                store
                    .phone_pair(offer, &new_phone(4, false))
                    .await
                    .unwrap()
                    .is_some(),
                "a phone that couldn't be kept leaves its offer waiting"
            );
        })
        .await;
    }
}
