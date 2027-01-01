//! The phones paired with this computer, and the offers they are paired
//! from, in Postgres: any copy of the hub may make an offer, take a claim
//! on it, or remove a phone another copy holds the link of.
//!
//! A link finds its phone or offer by the id the relay names, whoever's it
//! is, and is told the person. Everything a person does is theirs alone:
//! those calls take the person, and another's phone isn't there for them.

use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{eyre, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{Row, Transaction};
use uuid::Uuid;
use workforce_phone_link::envelope::RelayAddress;
use workforce_phone_link::{shown_name, ApprovalKey, OfferKey, PublicKey, Secret};

use crate::memory_store::keep_setting;
use crate::store::DeskStore;

/// How long an offer may be claimed.
pub const OFFER_SECS: i32 = 120;
/// How long a claimed offer waits on the person to allow the phone.
pub const ALLOW_SECS: i32 = 600;
/// How many words a person compares.
const WORDS: usize = 3;
/// How long an offer's row is kept, to say why a late scan is refused.
const OFFER_KEPT_DAYS: i32 = 1;
/// How many offers a person makes in an hour, well under what the relay keeps
/// of one hub's.
const OFFERS_AN_HOUR: i64 = 30;
/// How long a removed phone that hasn't come back may still be told.
const UNTOLD_DAYS: i32 = 30;
/// How many phones one person pairs: a hub's passes are everyone's on it.
const PHONES_EACH: i64 = 8;
/// How many phones' passes the relay keeps for one hub.
const PASSES: i64 = 64;
/// The setting that keeps the [`RelayChoice`].
const RELAY: &str = "phones.relay";

/// A phone the person allows: what it said of itself, and the pass it is
/// given to the computer's room on the relay.
#[derive(Debug, Clone)]
pub struct NewPhone {
    /// As its introduction gave it.
    pub name: String,
    pub link_key: PublicKey,
    /// None on a phone with no passcode.
    pub approval_key: Option<ApprovalKey>,
    /// Kept as [`Secret::hash`], which is what the relay knows it by.
    pub pass: Secret,
    pub may_run: bool,
}

/// A phone paired now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phone {
    pub id: Uuid,
    pub person: String,
    pub name: String,
    pub link_key: PublicKey,
    /// None on a phone with no passcode.
    pub approval_key: Option<ApprovalKey>,
    pub pass_hash: [u8; 32],
    /// Its own switch, whatever its person's over all their phones says.
    pub may_run: bool,
    pub paired_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// Whom a link finds by a phone's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Known {
    Paired(Phone),
    /// Removed and not yet told: it finishes its handshake with its key, is
    /// told, and gets nothing else.
    Removed {
        person: String,
        link_key: PublicKey,
    },
}

/// The passes to the computer's room on the relay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Passes {
    /// What the relay should know: those of phones paired, and of those
    /// removed that may still be told.
    pub wanted: Vec<(Uuid, [u8; 32])>,
    /// What it should have forgotten: those of phones removed and told, of
    /// those that weren't back to be told in [`UNTOLD_DAYS`], and of those
    /// erased with their person.
    pub over: Vec<Uuid>,
    /// Offers a phone may still come by.
    pub offers: Vec<OfferPass>,
    /// Offers no phone may come by any more, though there was time left.
    pub withdrawn: Vec<Uuid>,
    /// Whether a phone waits on its person to allow it.
    pub waiting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferPass {
    pub id: Uuid,
    pub pass_hash: [u8; 32],
    /// How long it is still taken.
    pub seconds: u32,
    /// Whether it is kept that the relay has it.
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// Paired: `may_run` is its own switch and its person's over all of
    /// theirs.
    Paired {
        person: String,
        may_run: bool,
    },
    Removed,
}

/// An offer to pair that may still be claimed.
#[derive(Debug, Clone)]
pub struct Offer {
    pub id: Uuid,
    pub person: String,
    /// What the handshake of a phone that scanned it is made with.
    pub key: OfferKey,
    /// The hash of [`Secret::offer_pass`], which the relay knows the phone
    /// by until it is paired.
    pub pass_hash: [u8; 32],
    pub expires_at: DateTime<Utc>,
}

/// A phone that holds an offer's secret, before its person allows it.
#[derive(Debug, Clone)]
pub struct Waiting {
    /// As its introduction gave it.
    pub name: String,
    pub link_key: PublicKey,
    /// None on a phone with no passcode.
    pub approval_key: Option<ApprovalKey>,
    /// What both screens show, for the person to compare.
    pub words: String,
}

/// How far an offer has come, as its person sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum OfferState {
    /// The relay doesn't have it yet.
    Opening,
    /// A phone may scan it.
    Ready,
    /// A phone did, and waits to be allowed.
    Waiting {
        name: String,
        words: String,
    },
    /// The person allowed it, and it is being paired.
    Allowed {
        name: String,
    },
    Paired {
        phone: Uuid,
    },
    Declined,
    /// Nobody scanned it, or allowed the phone, in time.
    Expired,
    /// The relay wouldn't take it.
    Refused {
        reason: String,
    },
    /// Another took its place ([`ANOTHER_CODE`]), every phone's pairing was
    /// ended ([`STARTED_AGAIN`]), or else the connection of the phone that
    /// came by it ended before the phone was allowed, for the reason named.
    Ended {
        reason: String,
    },
    /// The phone was allowed, and went before it was paired: it has to scan
    /// a new one.
    Lost,
}

/// An offer as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferNow {
    pub id: Uuid,
    pub person: String,
    pub state: OfferState,
    /// How long it still may be scanned or, once a phone waits, allowed.
    pub seconds_left: u32,
}

/// Why an offer ended that a newer one of its person's took the place of.
pub const ANOTHER_CODE: &str = "anotherCode";
/// Why one ended with every phone's pairing.
pub const STARTED_AGAIN: &str = "startedAgain";

/// Why one ended when the person chose another relay, or none.
pub const RELAY_CHANGED: &str = "relayChanged";

/// Which relay phones reach this computer through, as chosen in Settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "choice", rename_all = "camelCase")]
pub enum RelayChoice {
    /// The one the hub's own settings name, if they do.
    #[default]
    Default,
    /// None: no phone reaches it.
    Off,
    Own {
        relay: RelayAddress,
    },
}

/// What is kept as the person's [`RelayChoice`] isn't one.
#[derive(Debug, thiserror::Error)]
#[error("reading which relay was chosen")]
pub struct RelayUnread(#[source] serde_json::Error);

impl RelayChoice {
    /// The relay this comes to, where the hub's own settings name `default`.
    pub fn relay<'a>(&'a self, default: Option<&'a RelayAddress>) -> Option<&'a RelayAddress> {
        match self {
            Self::Default => default,
            Self::Off => None,
            Self::Own { relay } => Some(relay),
        }
    }
}

/// What a connection to the relay that is over leaves of one offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub offer: Uuid,
    /// Whether the phone that claimed the offer came by that connection, or
    /// may have. One that surely didn't ends the offer only if nobody has
    /// claimed it: the relay lets no other phone in by it.
    pub claimed: bool,
    /// Whether its phone may have been sent its pass.
    pub sent: bool,
    /// Why the connection ended.
    pub reason: String,
}

/// Why no more phones can be paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRoom {
    /// The person has as many as one person may.
    Theirs,
    /// The hub has.
    Hubs,
}

/// What came of allowing a phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allow {
    Allowed,
    /// None waited, or no longer.
    NotWaiting,
    /// It still waits.
    NoRoom(NoRoom),
}

/// The connection to the relay, as whichever copy of the hub has it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkState {
    pub connected: bool,
    /// Why it last ended, until it is connected again.
    pub problem: Option<String>,
    /// How many more seconds every copy of the hub waits before it dials
    /// again, unless a phone or an offer is new.
    pub retry_in: Option<u32>,
}

/// What came of a claim on an offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claimed {
    /// This claim took it: the phone waits on `person` to allow it.
    Taken {
        person: String,
    },
    Used,
    /// The person turned it down, or made another in its place.
    Ended,
    Expired,
    Unknown,
}

const PHONE: &str = "id, person, name, link_key, approval_key, pass_hash, may_run, paired_at, \
     last_seen_at";

const OFFER: &str = "id, person, offer_key, pass_hash, expires_at";

/// What [`offer_now`] reads, of offers `o`: `$1` is [`ALLOW_SECS`].
const OFFER_NOW: &str = "o.id, o.person, o.name, o.words, o.refused, o.why_ended, \
     p.id AS paired, o.paired_at IS NOT NULL AS pairing, o.declined_at IS NOT NULL AS declined, \
     o.ended_at IS NOT NULL AS ended, o.allowed_at IS NOT NULL AS allowed, \
     o.claimed_at IS NOT NULL AS claimed, o.ready_at IS NOT NULL AS ready, \
     greatest(ceil(extract(epoch FROM coalesce(o.claimed_at + make_interval(secs => $1::int), \
       o.expires_at) - now())), 0)::int AS seconds_left \
     FROM desk_phone_pairings o \
     LEFT JOIN desk_phones p ON p.id = o.phone AND p.given_at IS NOT NULL";

fn bytes<const N: usize>(kept: &[u8]) -> Result<[u8; N]> {
    kept.try_into()
        .with_context(|| format!("{} bytes kept where {N} belong", kept.len()))
}

fn link_key_of(r: &Row) -> Result<PublicKey> {
    Ok(bytes::<32>(r.try_get("link_key")?)?.try_into()?)
}

fn approval_key_of(r: &Row) -> Result<Option<ApprovalKey>> {
    r.try_get::<_, Option<&[u8]>>("approval_key")?
        .map(|kept| ApprovalKey::try_from(bytes::<65>(kept)?).map_err(|why| eyre!(why)))
        .transpose()
}

fn phone_of(r: &Row) -> Result<Phone> {
    Ok(Phone {
        id: r.try_get("id")?,
        person: r.try_get("person")?,
        name: r.try_get("name")?,
        link_key: link_key_of(r)?,
        approval_key: approval_key_of(r)?,
        pass_hash: bytes(r.try_get("pass_hash")?)?,
        may_run: r.try_get("may_run")?,
        paired_at: r.try_get("paired_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
    })
}

fn offer_of(r: &Row) -> Result<Offer> {
    Ok(Offer {
        id: r.try_get("id")?,
        person: r.try_get("person")?,
        key: bytes::<32>(r.try_get("offer_key")?)?.into(),
        pass_hash: bytes(r.try_get("pass_hash")?)?,
        expires_at: r.try_get("expires_at")?,
    })
}

fn offer_now(r: &Row) -> Result<OfferNow> {
    let is = |column| r.try_get::<_, bool>(column);
    let said = |column| Ok::<_, eyre::Report>(r.try_get::<_, Option<String>>(column)?);
    let name = || {
        let name = said("name")?.filter(|name| !name.is_empty());
        name.ok_or_else(|| eyre!("a phone's name isn't kept"))
    };
    let seconds_left = u32::try_from(r.try_get::<_, i32>("seconds_left")?)?;
    let state = if let Some(phone) = r.try_get("paired")? {
        OfferState::Paired { phone }
    } else if is("declined")? {
        OfferState::Declined
    } else if let Some(reason) = said("refused")? {
        OfferState::Refused { reason }
    } else if is("ended")? {
        let reason = said("why_ended")?.unwrap_or_default();
        match is("allowed")? && reason != RELAY_CHANGED {
            true => OfferState::Lost,
            false => OfferState::Ended { reason },
        }
    } else if is("pairing")? {
        OfferState::Allowed { name: name()? }
    } else if seconds_left == 0 {
        OfferState::Expired
    } else if is("allowed")? {
        OfferState::Allowed { name: name()? }
    } else if is("claimed")? {
        OfferState::Waiting {
            name: name()?,
            words: said("words")?
                .filter(|words| words.split_whitespace().count() == WORDS)
                .ok_or_else(|| eyre!("the words to compare aren't kept"))?,
        }
    } else if is("ready")? {
        OfferState::Ready
    } else {
        OfferState::Opening
    };
    Ok(OfferNow {
        id: r.try_get("id")?,
        person: r.try_get("person")?,
        state,
        seconds_left,
    })
}

/// Whether copy `$1` of the hub holds the connection to the relay, and holds
/// it until the transaction ends: what it says of a phone is said before any
/// other copy takes the connection, or not at all.
const HELD: &str = "WITH held AS ( \
     SELECT 1 FROM desk_phone_link WHERE holder = $1 AND held_until > now() FOR SHARE)";

const UNSETTLED: &str = "num_nonnulls(paired_at, declined_at, ended_at) = 0";

/// What is kept of a phone that is removed and has nothing left to be told.
const REMOVED_AND_TOLD: &str = "removed_at = coalesce(removed_at, now()), told_at = now(), \
     approval_key = NULL, may_run = false";

/// Keeps `new` as a phone of `person`. A link key is one phone, and whoever
/// pairs it last has it: an earlier pairing of it ends, another person's too,
/// and is never told it was removed, as the phone is paired.
async fn keep_phone(tx: &Transaction<'_>, person: &str, new: &NewPhone) -> Result<Phone> {
    let name = shown_name(&new.name)?;
    // Of two pairings of one key at once, the second ends the first.
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtext('desk_phones:' || encode($1, 'hex')))",
        &[&new.link_key.as_bytes().as_slice()],
    )
    .await?;
    tx.execute(
        &format!(
            "UPDATE desk_phones SET {REMOVED_AND_TOLD} WHERE link_key = $1 AND told_at IS NULL"
        ),
        &[&new.link_key.as_bytes().as_slice()],
    )
    .await
    .context("ending a phone's earlier pairing")?;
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
                &name,
                &new.link_key.as_bytes().as_slice(),
                &new.approval_key.as_ref().map(|k| k.as_bytes().as_slice()),
                &new.pass.hash().as_slice(),
                &new.may_run,
            ],
        )
        .await
        .context("keeping a phone")?;
    phone_of(&row)
}

/// Ends what was under way of `offers`, held by `tx`: those claimed, those
/// nobody has, or both. A phone paired by one that never had its pass, or
/// surely wasn't sent it (`unsent`), is paired no more.
async fn end_pairings(
    tx: &Transaction<'_>,
    offers: &[Uuid],
    (claimed, unclaimed): (bool, bool),
    unsent: bool,
    why: &str,
) -> Result<u64> {
    tx.execute(
        &format!(
            "WITH gone AS ( \
               UPDATE desk_phones SET {REMOVED_AND_TOLD}, given_at = NULL \
               WHERE $2 AND (given_at IS NULL OR $5) AND id IN ( \
                 SELECT phone FROM desk_phone_pairings WHERE id = ANY($1)) \
               RETURNING id) \
             UPDATE desk_phone_pairings \
             SET ended_at = now(), why_ended = $4, paired_at = NULL, offer_key = NULL \
             WHERE id = ANY($1) AND (phone IN (SELECT id FROM gone) \
               OR ({UNSETTLED} AND CASE WHEN claimed_at IS NULL THEN $3 ELSE $2 END))"
        ),
        &[&offers, &claimed, &unclaimed, &why, &unsent],
    )
    .await
    .context("ending the pairings under way")
}

fn ids_of(rows: &[Row]) -> Result<Vec<Uuid>> {
    Ok(rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?)
}

/// Takes the connection to the relay from whichever copy of the hub has it,
/// with all that is kept of it.
async fn take_back_link(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "UPDATE desk_phone_link \
         SET holder = NULL, held_until = NULL, next_try = NULL, \
           connected = false, problem = NULL",
        &[],
    )
    .await
    .context("taking back the connection to the relay")?;
    Ok(())
}

/// Why `person` can't have `more` phones than are paired or allowed now, if
/// they can't.
async fn no_room(tx: &Transaction<'_>, person: &str, more: i64) -> Result<Option<NoRoom>> {
    let row = tx
        .query_one(
            &format!(
                "SELECT count(*) FILTER (WHERE person = $1 AND theirs), count(*) FROM ( \
                   SELECT person, removed_at IS NULL AS theirs FROM desk_phones \
                   WHERE pass_hash IS NOT NULL AND told_at IS NULL \
                     AND coalesce(removed_at >= now() - make_interval(days => $2), true) \
                   UNION ALL SELECT person, true FROM desk_phone_pairings \
                   WHERE allowed_at IS NOT NULL AND {UNSETTLED} \
                     AND claimed_at > now() - make_interval(secs => $3::int)) kept"
            ),
            &[&person, &UNTOLD_DAYS, &ALLOW_SECS],
        )
        .await
        .context("counting the phones there are")?;
    let (theirs, all): (i64, i64) = (row.try_get(0)?, row.try_get(1)?);
    Ok(if theirs + more > PHONES_EACH {
        Some(NoRoom::Theirs)
    } else {
        (all + more > PASSES).then_some(NoRoom::Hubs)
    })
}

/// Whose phone `id` is and the key it signs approvals with, held until
/// `tx` ends: read in the transaction that records its decision, a phone
/// being removed is either gone here or removed only once that decision
/// stands. None for one removed, or that can't sign. It says nothing of
/// whether that person still holds the hub (they may be suspended): the
/// caller checks that too ([`crate::phone::Phone::standing`]).
pub async fn phone_signs(tx: &Transaction<'_>, id: Uuid) -> Result<Option<(String, ApprovalKey)>> {
    tx.query_opt(
        &format!(
            "SELECT {PHONE} FROM desk_phones \
             WHERE id = $1 AND removed_at IS NULL FOR SHARE"
        ),
        &[&id],
    )
    .await
    .context("reading the key a phone signs with")?
    .as_ref()
    .map(phone_of)
    .transpose()
    .map(|phone| phone.and_then(|p| p.approval_key.map(|key| (p.person, key))))
}

impl DeskStore {
    /// Offers to pair a phone with `person` for [`OFFER_SECS`], by the QR
    /// code that holds `secret`. It ends any offer of theirs not yet
    /// claimed. None once they made [`OFFERS_AN_HOUR`].
    pub async fn phone_offer_put(&self, person: &str, secret: &Secret) -> Result<Option<Offer>> {
        self.phone_offers_sweep().await?;
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        // Of two offers made at once, one ends the other.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('desk_phone_pairings:' || $1))",
            &[&person],
        )
        .await?;
        let made: i64 = tx
            .query_one(
                "SELECT count(*) FROM desk_phone_pairings WHERE person = $1 \
                   AND expires_at > now() - interval '1 hour' + make_interval(secs => $2::int)",
                &[&person, &OFFER_SECS],
            )
            .await
            .context("counting a person's offers")?
            .try_get(0)?;
        if made >= OFFERS_AN_HOUR {
            return Ok(None);
        }
        tx.execute(
            &format!(
                "UPDATE desk_phone_pairings \
                 SET ended_at = now(), why_ended = $2, offer_key = NULL \
                 WHERE person = $1 AND claimed_at IS NULL AND {UNSETTLED}"
            ),
            &[&person, &ANOTHER_CODE],
        )
        .await
        .context("ending a person's earlier offers")?;
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO desk_phone_pairings (id, person, offer_key, pass_hash, expires_at) \
                     VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5::int)) \
                     RETURNING {OFFER}"
                ),
                &[
                    &Uuid::new_v4(),
                    &person,
                    &secret.offer_key().as_bytes().as_slice(),
                    &secret.offer_pass().hash().as_slice(),
                    &OFFER_SECS,
                ],
            )
            .await
            .context("keeping an offer to pair")?;
        let offer = offer_of(&row)?;
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(Some(offer))
    }

    /// Offer `id`, while it may still be claimed.
    pub async fn phone_offer(&self, id: Uuid) -> Result<Option<Offer>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {OFFER} FROM desk_phone_pairings \
                     WHERE id = $1 AND offer_key IS NOT NULL AND expires_at > now()"
                ),
                &[&id],
            )
            .await
            .context("reading an offer to pair")?
            .as_ref()
            .map(offer_of)
            .transpose()
    }

    /// Keeps whether the relay took offer `id`, or why it didn't, which ends
    /// it: said by copy `holder` of the hub, whose connection to the relay it
    /// was.
    pub async fn phone_offer_relayed(
        &self,
        holder: Uuid,
        id: Uuid,
        refused: Option<&str>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                &format!(
                    "{HELD} UPDATE desk_phone_pairings \
                     SET ready_at = CASE WHEN $3::text IS NULL THEN now() END, refused = $3, \
                       ended_at = CASE WHEN $3::text IS NOT NULL THEN now() END, \
                       offer_key = CASE WHEN $3::text IS NULL THEN offer_key END \
                     WHERE id = $2 AND claimed_at IS NULL AND {UNSETTLED} \
                       AND EXISTS (SELECT 1 FROM held)"
                ),
                &[&holder, &id, &refused],
            )
            .await
            .context("keeping what the relay said of an offer")?;
        self.phones.send_replace(());
        Ok(())
    }

    /// Claims offer `id` for the phone that has just introduced itself with
    /// it, which its handshake proved, on the connection copy `holder` of the
    /// hub has. Of claims at once, one takes it; its key is gone from then
    /// on.
    pub async fn phone_offer_claim(
        &self,
        holder: Uuid,
        id: Uuid,
        phone: &Waiting,
    ) -> Result<Claimed> {
        let name = shown_name(&phone.name)?;
        let client = self.pool().get().await?;
        let taken = client
            .query_opt(
                &format!(
                    "{HELD} UPDATE desk_phone_pairings \
                     SET claimed_at = now(), offer_key = NULL, name = $3, link_key = $4, \
                       approval_key = $5, words = $6 \
                     WHERE id = $2 AND offer_key IS NOT NULL AND expires_at > now() \
                       AND EXISTS (SELECT 1 FROM held) \
                     RETURNING person"
                ),
                &[
                    &holder,
                    &id,
                    &name,
                    &phone.link_key.as_bytes().as_slice(),
                    &phone.approval_key.as_ref().map(|k| k.as_bytes().as_slice()),
                    &phone.words,
                ],
            )
            .await
            .context("claiming an offer to pair")?;
        self.phones.send_replace(());
        if let Some(row) = taken {
            return Ok(Claimed::Taken {
                person: row.try_get(0)?,
            });
        }
        let Some(row) = client
            .query_opt(
                "SELECT claimed_at IS NOT NULL, num_nonnulls(declined_at, ended_at) > 0 \
                 FROM desk_phone_pairings WHERE id = $1",
                &[&id],
            )
            .await
            .context("reading why an offer wasn't claimed")?
        else {
            return Ok(Claimed::Unknown);
        };
        Ok(match (row.try_get(0)?, row.try_get(1)?) {
            (true, _) => Claimed::Used,
            (false, true) => Claimed::Ended,
            (false, false) => Claimed::Expired,
        })
    }

    /// Turns down offer `id` of `person`, claimed or not, for good: whether
    /// it still could be.
    pub async fn phone_offer_decline(&self, person: &str, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let declined = client
            .execute(
                &format!(
                    "UPDATE desk_phone_pairings SET declined_at = now(), offer_key = NULL \
                     WHERE id = $1 AND person = $2 AND {UNSETTLED}"
                ),
                &[&id, &person],
            )
            .await
            .context("declining a phone")?;
        self.phones.send_replace(());
        Ok(declined == 1)
    }

    /// Keeps that `person` allows the phone that waits on their offer `id`,
    /// within [`ALLOW_SECS`] of its claim, and whether it may run things.
    pub async fn phone_allow(&self, person: &str, id: Uuid, may_run: bool) -> Result<Allow> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        // Of two phones allowed at once, the second counts the first.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('desk_phones_room'))",
            &[],
        )
        .await?;
        let allowed = tx
            .execute(
                &format!(
                    "UPDATE desk_phone_pairings SET allowed_at = now(), may_run = $3 \
                     WHERE id = $1 AND person = $2 AND allowed_at IS NULL AND {UNSETTLED} \
                       AND name <> '' AND cardinality(string_to_array(words, ' ')) = {WORDS} \
                       AND claimed_at > now() - make_interval(secs => $4::int)"
                ),
                &[&id, &person, &may_run, &ALLOW_SECS],
            )
            .await
            .context("allowing a phone")?;
        if allowed == 0 {
            return Ok(Allow::NotWaiting);
        }
        if let Some(why) = no_room(&tx, person, 0).await? {
            return Ok(Allow::NoRoom(why));
        }
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(Allow::Allowed)
    }

    /// Why `person` can't pair another phone, if they can't.
    pub async fn phones_no_room(&self, person: &str) -> Result<Option<NoRoom>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        no_room(&tx, person, 1).await
    }

    /// How far offer `id` has come; None for one never made, or forgotten.
    pub async fn phone_offer_state(&self, id: Uuid) -> Result<Option<OfferNow>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!("SELECT {OFFER_NOW} WHERE o.id = $2"),
                &[&ALLOW_SECS, &id],
            )
            .await
            .context("reading how far an offer has come")?
            .as_ref()
            .map(offer_now)
            .transpose()
    }

    /// `person`'s offers that aren't over, the newest first.
    pub async fn phone_offers_open(&self, person: &str) -> Result<Vec<OfferNow>> {
        let client = self.pool().get().await?;
        let offers = client
            .query(
                &format!(
                    "SELECT {OFFER_NOW} WHERE o.person = $2 \
                       AND num_nonnulls(o.declined_at, o.ended_at) = 0 \
                     ORDER BY o.expires_at DESC, o.id"
                ),
                &[&ALLOW_SECS, &person],
            )
            .await
            .context("reading a person's offers")?
            .iter()
            .map(offer_now)
            .collect::<Result<Vec<_>>>()?;
        let open = |offer: &OfferNow| {
            matches!(
                offer.state,
                OfferState::Opening
                    | OfferState::Ready
                    | OfferState::Waiting { .. }
                    | OfferState::Allowed { .. }
            )
        };
        Ok(offers.into_iter().filter(open).collect())
    }

    /// Keeps the phone its person allowed on offer `offer`, once, with
    /// `pass`: said by copy `holder` of the hub, whose connection it waits
    /// on. None when nobody allowed it, or no longer. Until
    /// [`Self::phone_given`], it is a phone that never had its pass.
    pub async fn phone_pair(
        &self,
        holder: Uuid,
        offer: Uuid,
        pass: &Secret,
    ) -> Result<Option<Phone>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let Some(allowed) = tx
            .query_opt(
                &format!(
                    "{HELD} UPDATE desk_phone_pairings SET paired_at = now() \
                     WHERE id = $2 AND allowed_at IS NOT NULL AND {UNSETTLED} \
                       AND claimed_at > now() - make_interval(secs => $3::int) \
                       AND EXISTS (SELECT 1 FROM held) \
                     RETURNING person, name, link_key, approval_key, may_run"
                ),
                &[&holder, &offer, &ALLOW_SECS],
            )
            .await
            .context("settling an offer to pair")?
        else {
            return Ok(None);
        };
        let new = NewPhone {
            name: allowed.try_get("name")?,
            link_key: link_key_of(&allowed)?,
            approval_key: approval_key_of(&allowed)?,
            pass: pass.clone(),
            may_run: allowed.try_get("may_run")?,
        };
        let phone = keep_phone(&tx, allowed.try_get("person")?, &new).await?;
        tx.execute(
            "UPDATE desk_phone_pairings SET phone = $2 WHERE id = $1",
            &[&offer, &phone.id],
        )
        .await
        .context("keeping which phone an offer paired")?;
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(Some(phone))
    }

    /// Keeps that phone `id` is about to be sent its pass: whether it is
    /// still paired, and may be.
    pub async fn phone_given(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let given = client
            .execute(
                "UPDATE desk_phones SET given_at = now() \
                 WHERE id = $1 AND removed_at IS NULL AND given_at IS NULL",
                &[&id],
            )
            .await
            .context("keeping that a phone is given its pass")?;
        self.phones.send_replace(());
        Ok(given == 1)
    }

    /// Ends what was under way on a connection that is gone: what it `left`,
    /// or without that all a copy of the hub left that no longer has the
    /// relay's connection, once copy `holder` has. A phone that waited no
    /// longer does, and one that was paired but surely never sent its pass is
    /// paired no more.
    ///
    /// It holds the offers before it looks at them, so what was still being
    /// kept of one is waited for and then ended too, and what comes later
    /// finds it ended. Offers go before phones, as in
    /// [`Self::phones_reassign`].
    pub async fn phone_pairings_left(&self, holder: Uuid, left: Option<&Left>) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let offers = tx
            .query(
                &format!(
                    "{HELD} SELECT id FROM desk_phone_pairings \
                     WHERE ($2::uuid IS NULL OR id = $2) \
                       AND num_nonnulls(declined_at, ended_at) = 0 \
                       AND EXISTS (SELECT 1 FROM held) \
                     ORDER BY id FOR UPDATE"
                ),
                &[&holder, &left.map(|left| left.offer)],
            )
            .await
            .context("holding the pairings of a connection that is gone")?;
        let offers = ids_of(&offers)?;
        let claimed = left.is_none_or(|left| left.claimed);
        let unsent = left.is_some_and(|left| !left.sent);
        let reason = left.map_or("lost", |left| left.reason.as_str());
        let ended = end_pairings(&tx, &offers, (claimed, left.is_some()), unsent, reason).await?;
        tx.commit().await?;
        if ended > 0 {
            self.phones.send_replace(());
        }
        Ok(())
    }

    /// Ends every pairing with this computer, of whoever: its keys are lost,
    /// so none of the phones can reach it again. Whichever copy of the hub is
    /// connected to the relay by other keys stops.
    pub async fn phones_start_again(&self) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        take_back_link(&tx).await?;
        for end in [
            format!(
                "UPDATE desk_phone_pairings \
                 SET ended_at = now(), why_ended = '{STARTED_AGAIN}', offer_key = NULL \
                 WHERE {UNSETTLED}"
            ),
            format!("UPDATE desk_phones SET {REMOVED_AND_TOLD} WHERE told_at IS NULL"),
        ] {
            tx.execute(&end, &[])
                .await
                .context("ending every phone's pairing")?;
        }
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(())
    }

    /// Which relay the person chose. [`RelayUnread`] for a choice that can't be
    /// read, never the default: they may have turned it off.
    pub async fn phone_relay(&self) -> Result<RelayChoice> {
        match self.setting(RELAY).await? {
            Some(chosen) => Ok(serde_json::from_value(chosen).map_err(RelayUnread)?),
            None => Ok(RelayChoice::default()),
        }
    }

    /// Keeps `choice`, on a hub whose own settings name `default`. When it
    /// comes to another relay than before, what is under way through that one
    /// ends: whichever copy of the hub is connected to it stops, and every
    /// offer is over. Phones stay paired.
    ///
    /// It holds the connection's row first, as whoever says something of an
    /// offer does: what is said of one from then on is said by a copy that
    /// took the connection after this choice.
    pub async fn phone_relay_choose(
        &self,
        choice: &RelayChoice,
        default: Option<&RelayAddress>,
    ) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.execute("SELECT 1 FROM desk_phone_link FOR UPDATE", &[])
            .await
            .context("holding the connection to the relay")?;
        let was = tx
            .query_opt("SELECT value FROM settings WHERE key = $1", &[&RELAY])
            .await
            .context("reading which relay was chosen")?
            .map(|row| row.try_get::<_, Value>(0))
            .transpose()?
            .map_or(Ok(RelayChoice::default()), serde_json::from_value);
        if !was.is_ok_and(|was| was.relay(default) == choice.relay(default)) {
            take_back_link(&tx).await?;
            let offers = tx
                .query(
                    "SELECT id FROM desk_phone_pairings \
                     WHERE num_nonnulls(declined_at, ended_at) = 0 ORDER BY id FOR UPDATE",
                    &[],
                )
                .await
                .context("holding the pairings through the relay that was")?;
            end_pairings(&tx, &ids_of(&offers)?, (true, true), false, RELAY_CHANGED).await?;
        }
        keep_setting(&*tx, RELAY, &json!(choice)).await?;
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(())
    }

    /// How many phones are paired with this computer or being paired,
    /// everyone's together.
    pub async fn phones_in_all(&self) -> Result<u64> {
        let client = self.pool().get().await?;
        let phones: i64 = client
            .query_one(
                &format!(
                    "SELECT (SELECT count(*) FROM desk_phones WHERE removed_at IS NULL) \
                       + (SELECT count(*) FROM desk_phone_pairings \
                          WHERE {UNSETTLED} \
                            AND claimed_at > now() - make_interval(secs => $1::int))"
                ),
                &[&ALLOW_SECS],
            )
            .await
            .context("counting everyone's phones")?
            .try_get(0)?;
        Ok(u64::try_from(phones)?)
    }

    /// Phone `id`, whoever's it is. None for one never paired, removed and
    /// told, or paired anew as another.
    pub async fn phone(&self, id: Uuid) -> Result<Option<Known>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {PHONE}, removed_at IS NOT NULL AS removed FROM desk_phones \
                     WHERE id = $1 AND told_at IS NULL"
                ),
                &[&id],
            )
            .await
            .context("reading a phone")?
            .map(|r| {
                Ok(match r.try_get("removed")? {
                    true => Known::Removed {
                        person: r.try_get("person")?,
                        link_key: link_key_of(&r)?,
                    },
                    false => Known::Paired(phone_of(&r)?),
                })
            })
            .transpose()
    }

    /// The phones paired with `person` now, oldest first.
    pub async fn phones(&self, person: &str) -> Result<Vec<Phone>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {PHONE} FROM desk_phones \
                     WHERE person = $1 AND removed_at IS NULL ORDER BY paired_at, id"
                ),
                &[&person],
            )
            .await
            .context("reading a person's phones")?
            .iter()
            .map(phone_of)
            .collect()
    }

    /// What phone `id` may do now; None as [`Self::phone`] says it.
    pub async fn phone_standing(&self, id: Uuid) -> Result<Option<Standing>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT p.person, p.removed_at IS NOT NULL, \
                   p.may_run AND coalesce(s.may_run, true) \
                 FROM desk_phones p LEFT JOIN desk_phone_switches s USING (person) \
                 WHERE p.id = $1 AND p.told_at IS NULL",
                &[&id],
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

    /// Keeps that phone `id` is connected now, unless it was removed.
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

    /// Changes the name of `person`'s phone `id`, its `may_run`, or both,
    /// and leaves what isn't given; None for one that isn't paired with
    /// them.
    pub async fn phone_change(
        &self,
        person: &str,
        id: Uuid,
        name: Option<&str>,
        may_run: Option<bool>,
    ) -> Result<Option<Phone>> {
        let name = name.map(shown_name).transpose()?;
        let client = self.pool().get().await?;
        let changed = client
            .query_opt(
                &format!(
                    "UPDATE desk_phones SET name = coalesce($3, name), \
                       may_run = coalesce($4, may_run) \
                     WHERE id = $1 AND person = $2 AND removed_at IS NULL RETURNING {PHONE}"
                ),
                &[&id, &person, &name, &may_run],
            )
            .await
            .context("changing a phone")?;
        self.phones.send_replace(());
        changed.as_ref().map(phone_of).transpose()
    }

    /// Removes `person`'s phone `id`, and with it its approval key and all it
    /// may do: whether it was paired with them.
    pub async fn phone_remove(&self, person: &str, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let removed = client
            .execute(
                "UPDATE desk_phones \
                 SET removed_at = now(), approval_key = NULL, may_run = false \
                 WHERE id = $1 AND person = $2 AND removed_at IS NULL",
                &[&id, &person],
            )
            .await
            .context("removing a phone")?;
        self.phones.send_replace(());
        Ok(removed == 1)
    }

    /// Keeps that removed phone `id` has been told it was.
    pub async fn phone_told(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phones SET told_at = now() \
                 WHERE id = $1 AND removed_at IS NOT NULL AND told_at IS NULL",
                &[&id],
            )
            .await
            .context("keeping that a phone was told it was removed")?;
        self.phones.send_replace(());
        Ok(())
    }

    /// The passes of every phone and offer, whoever's it is, as the relay
    /// should have them now.
    pub async fn phone_passes(&self) -> Result<Passes> {
        let client = self.pool().get().await?;
        let passes = client
            .query(
                "SELECT id, pass_hash, told_at IS NOT NULL \
                   OR coalesce(removed_at < now() - make_interval(days => $1), false) \
                 FROM desk_phones WHERE pass_hash IS NOT NULL \
                 UNION ALL SELECT phone, NULL, true FROM desk_phone_passes_over \
                 ORDER BY 1",
                &[&UNTOLD_DAYS],
            )
            .await
            .context("reading the phones' passes")?
            .iter()
            .try_fold(Passes::default(), |mut passes, r| {
                let id = r.try_get(0)?;
                match r.try_get(2)? {
                    true => passes.over.push(id),
                    false => passes.wanted.push((id, bytes(r.try_get(1)?)?)),
                }
                Ok::<_, eyre::Report>(passes)
            })?;
        client
            .query(
                &format!(
                    "SELECT id, pass_hash, claimed_at IS NOT NULL, {UNSETTLED}, \
                       greatest(extract(epoch FROM expires_at - now()), 0)::int, \
                       ready_at IS NOT NULL \
                     FROM desk_phone_pairings \
                     WHERE (claimed_at IS NULL AND refused IS NULL AND expires_at > now()) \
                       OR (claimed_at > now() - make_interval(secs => $1::int) AND {UNSETTLED}) \
                     ORDER BY id"
                ),
                &[&ALLOW_SECS],
            )
            .await
            .context("reading the offers' passes")?
            .iter()
            .try_fold(passes, |mut passes, r| {
                let id = r.try_get(0)?;
                match (r.try_get(2)?, r.try_get(3)?) {
                    (true, _) => passes.waiting = true,
                    (false, false) => passes.withdrawn.push(id),
                    (false, true) => passes.offers.push(OfferPass {
                        id,
                        pass_hash: bytes(r.try_get(1)?)?,
                        seconds: u32::try_from(r.try_get::<_, i32>(4)?)?,
                        ready: r.try_get(5)?,
                    }),
                }
                Ok(passes)
            })
    }

    /// Clears the pass of a phone removed or erased, once the relay has
    /// forgotten it.
    pub async fn phone_pass_forgotten(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phones SET pass_hash = NULL WHERE id = $1 AND removed_at IS NOT NULL",
                &[&id],
            )
            .await
            .context("forgetting a removed phone's pass")?;
        client
            .execute(
                "DELETE FROM desk_phone_passes_over WHERE phone = $1",
                &[&id],
            )
            .await
            .context("forgetting an erased phone's pass")?;
        self.phones.send_replace(());
        Ok(())
    }

    /// Whether any phone of `person` may run things, by their one switch
    /// over them all.
    pub async fn phones_may_run(&self, person: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT may_run FROM desk_phone_switches WHERE person = $1",
                &[&person],
            )
            .await
            .context("reading whether a person's phones may run things")?
            .map(|r| r.try_get(0))
            .transpose()?
            .unwrap_or(true))
    }

    pub async fn set_phones_may_run(&self, person: &str, on: bool) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO desk_phone_switches (person, may_run) VALUES ($1, $2) \
                 ON CONFLICT (person) DO UPDATE SET may_run = excluded.may_run",
                &[&person, &on],
            )
            .await
            .context("keeping whether a person's phones may run things")?;
        self.phones.send_replace(());
        Ok(())
    }

    /// Moves on at every change made here to a phone or what it may do.
    pub fn phones_moved(&self) -> tokio::sync::watch::Receiver<()> {
        self.phones.subscribe()
    }

    /// Lets copy `holder` of the hub hold the connection to the relay for
    /// `lasts` from now, unless another copy does or, but for `sooner`, the
    /// wait of [`Self::phone_link_give_up`] isn't over: whether it holds it.
    pub async fn phone_link_take(
        &self,
        holder: Uuid,
        lasts: Duration,
        sooner: bool,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let taken = client
            .execute(
                "UPDATE desk_phone_link \
                 SET holder = $1, held_until = now() + make_interval(secs => $2), next_try = NULL, \
                   connected = false \
                 WHERE (holder IS NULL OR holder = $1 OR held_until < now()) \
                   AND ($3 OR next_try IS NULL OR next_try <= now())",
                &[&holder, &lasts.as_secs_f64(), &sooner],
            )
            .await
            .context("taking the connection to the relay")?;
        Ok(taken == 1)
    }

    /// Lets `holder` go on holding it for `lasts` from now: whether it still
    /// did.
    pub async fn phone_link_renew(&self, holder: Uuid, lasts: Duration) -> Result<bool> {
        let client = self.pool().get().await?;
        let renewed = client
            .execute(
                "UPDATE desk_phone_link SET held_until = now() + make_interval(secs => $2) \
                 WHERE holder = $1",
                &[&holder, &lasts.as_secs_f64()],
            )
            .await
            .context("holding on to the connection to the relay")?;
        Ok(renewed == 1)
    }

    /// Keeps that `holder` is connected to the relay.
    pub async fn phone_link_connected(&self, holder: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_link SET connected = true, problem = NULL WHERE holder = $1",
                &[&holder],
            )
            .await
            .context("keeping that the relay is connected")?;
        Ok(())
    }

    /// Lets any copy have what `holder` held once `wait` is over, and keeps
    /// what was wrong with it, if anything was.
    pub async fn phone_link_give_up(
        &self,
        holder: Uuid,
        wait: Duration,
        problem: Option<&str>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_link \
                 SET holder = NULL, held_until = NULL, connected = false, problem = $3, \
                   next_try = now() + make_interval(secs => $2) \
                 WHERE holder = $1",
                &[&holder, &wait.as_secs_f64(), &problem],
            )
            .await
            .context("giving up the connection to the relay")?;
        Ok(())
    }

    pub async fn phone_link(&self) -> Result<LinkState> {
        let client = self.pool().get().await?;
        let row = client
            .query_one(
                "SELECT connected AND coalesce(held_until > now(), false), problem, \
                   CASE WHEN next_try > now() \
                     THEN ceil(extract(epoch FROM next_try - now()))::int END \
                 FROM desk_phone_link",
                &[],
            )
            .await
            .context("reading whether the relay is connected")?;
        Ok(LinkState {
            connected: row.try_get(0)?,
            problem: row.try_get(1)?,
            retry_in: row
                .try_get::<_, Option<i32>>(2)?
                .map(u32::try_from)
                .transpose()?,
        })
    }

    /// Clears the keys of offers nobody claimed in time, and forgets old
    /// offers.
    pub(crate) async fn phone_offers_sweep(&self) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_pairings SET offer_key = NULL \
                 WHERE offer_key IS NOT NULL AND expires_at <= now()",
                &[],
            )
            .await
            .context("clearing the keys of expired offers")?;
        client
            .execute(
                "DELETE FROM desk_phone_pairings \
                 WHERE expires_at < now() - make_interval(days => $1)",
                &[&OFFER_KEPT_DAYS],
            )
            .await
            .context("forgetting old offers to pair")?;
        Ok(())
    }

    /// How many phones `person` has paired now.
    pub async fn phones_held(&self, person: &str) -> Result<u64> {
        let client = self.pool().get().await?;
        let held: i64 = client
            .query_one(
                "SELECT count(*) FROM desk_phones WHERE person = $1 AND removed_at IS NULL",
                &[&person],
            )
            .await
            .context("counting a person's phones")?
            .try_get(0)?;
        Ok(u64::try_from(held)?)
    }

    /// Everyone anything is kept of here, and how many phones each has: one
    /// at least, so that who has only a removed phone or an offer is found
    /// too.
    pub async fn phone_people(&self) -> Result<Vec<(String, u64)>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT person, greatest(count(*) FILTER (WHERE paired), 1) FROM ( \
                   SELECT person, removed_at IS NULL AS paired FROM desk_phones \
                   UNION ALL SELECT person, false FROM desk_phone_pairings \
                   UNION ALL SELECT person, false FROM desk_phone_switches) kept \
                 GROUP BY person ORDER BY person",
                &[],
            )
            .await
            .context("counting people's phones")?
            .iter()
            .map(|r| Ok((r.try_get(0)?, u64::try_from(r.try_get::<_, i64>(1)?)?)))
            .collect()
    }

    /// Hands every phone and offer of `from` to `into`, whose phones may run
    /// things only if both had it so. Offers go first, here and in
    /// [`Self::phones_forget`]: a pairing under way holds its offer, so it
    /// is waited for, and the phone it made is there for the next statement.
    pub async fn phones_reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        for hand_on in [
            "UPDATE desk_phone_pairings SET person = $2 WHERE person = $1",
            "UPDATE desk_phones SET person = $2 WHERE person = $1",
            "WITH theirs AS ( \
               DELETE FROM desk_phone_switches WHERE person = $1 RETURNING may_run) \
             INSERT INTO desk_phone_switches AS s (person, may_run) \
             SELECT $2::text, may_run FROM theirs \
             ON CONFLICT (person) DO UPDATE SET may_run = s.may_run AND excluded.may_run",
        ] {
            tx.execute(hand_on, &[&from, &into])
                .await
                .context("handing on a person's phones")?;
        }
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(())
    }

    /// Erases every phone and offer of `person`, removed ones too, and their
    /// switch. Only the phones' ids stay, until the relay has forgotten them.
    pub async fn phones_forget(&self, person: &str) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        for erase in [
            "DELETE FROM desk_phone_pairings WHERE person = $1",
            "WITH gone AS ( \
               DELETE FROM desk_phones WHERE person = $1 RETURNING id, pass_hash) \
             INSERT INTO desk_phone_passes_over (phone) \
             SELECT id FROM gone WHERE pass_hash IS NOT NULL",
            "DELETE FROM desk_phone_switches WHERE person = $1",
        ] {
            tx.execute(erase, &[&person])
                .await
                .context("erasing a person's phones")?;
        }
        tx.commit().await?;
        self.phones.send_replace(());
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;

    /// Keeps `new` as a phone of `person`, as if they had just paired it.
    pub async fn pair(store: &DeskStore, person: &str, new: &NewPhone) -> Phone {
        let mut client = store.pool().get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        let phone = keep_phone(&tx, person, new).await.unwrap();
        tx.commit().await.unwrap();
        store.phones.send_replace(());
        assert!(store.phone_given(phone.id).await.unwrap());
        phone
    }

    /// [`pair`] with a phone that has nothing special to it.
    pub async fn paired(store: &DeskStore, person: &str, may_run: bool) -> Phone {
        let new = NewPhone {
            name: "Pocket".into(),
            link_key: workforce_phone_link::LinkKeys::generate().unwrap().public(),
            approval_key: None,
            pass: Secret::generate(),
            may_run,
        };
        pair(store, person, &new).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use workforce_phone_link::LinkKeys;
    use workforce_postgres::test_support::with_test_pool;

    const PERSON: &str = "person-1";
    const OTHER: &str = "person-2";

    fn new_phone(may_run: bool) -> NewPhone {
        let mut point = [7; 65];
        point[0] = 4;
        NewPhone {
            name: "Pocket".into(),
            link_key: LinkKeys::generate().unwrap().public(),
            approval_key: Some(point.try_into().unwrap()),
            pass: Secret::generate(),
            may_run,
        }
    }

    async fn offered(store: &DeskStore, person: &str) -> Uuid {
        let offer = store.phone_offer_put(person, &Secret::generate()).await;
        offer.unwrap().unwrap().id
    }

    /// The copy of the hub that is connected to the relay.
    const COPY: Uuid = Uuid::from_u128(1);

    async fn connected(store: &DeskStore) {
        let lasts = Duration::from_secs(600);
        if !store.phone_link_renew(COPY, lasts).await.unwrap() {
            assert!(store.phone_link_take(COPY, lasts, false).await.unwrap());
        }
    }

    fn introduced(new: &NewPhone) -> Waiting {
        Waiting {
            name: new.name.clone(),
            link_key: new.link_key,
            approval_key: new.approval_key,
            words: "zoo able zoo".into(),
        }
    }

    async fn claim(store: &DeskStore, offer: Uuid) -> Claimed {
        let phone = introduced(&new_phone(true));
        store.phone_offer_claim(COPY, offer, &phone).await.unwrap()
    }

    /// An offer of `person`'s that `new` waits on.
    async fn claimed(store: &DeskStore, person: &str, new: &NewPhone) -> Uuid {
        connected(store).await;
        let offer = offered(store, person).await;
        let claim = store.phone_offer_claim(COPY, offer, &introduced(new)).await;
        let person = person.into();
        assert_eq!(claim.unwrap(), Claimed::Taken { person });
        offer
    }

    async fn allowed(store: &DeskStore, person: &str, new: &NewPhone) -> Uuid {
        let offer = claimed(store, person, new).await;
        assert_eq!(
            store.phone_allow(person, offer, new.may_run).await.unwrap(),
            Allow::Allowed
        );
        offer
    }

    async fn paired(store: &DeskStore, person: &str, new: &NewPhone) -> Phone {
        testing::pair(store, person, new).await
    }

    async fn state(store: &DeskStore, offer: Uuid) -> OfferState {
        store.phone_offer_state(offer).await.unwrap().unwrap().state
    }

    fn ended(reason: &str) -> OfferState {
        let reason = reason.into();
        OfferState::Ended { reason }
    }

    /// What the connection leaves that the phone which claimed `offer` came by.
    fn left(offer: Uuid) -> Left {
        Left {
            offer,
            claimed: true,
            sent: false,
            reason: "quiet".into(),
        }
    }

    async fn known(store: &DeskStore, id: Uuid) -> Option<Phone> {
        match store.phone(id).await.unwrap() {
            Some(Known::Paired(phone)) => Some(phone),
            _ => None,
        }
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

    async fn keys_kept(store: &DeskStore) -> i64 {
        let client = store.pool().get().await.unwrap();
        let kept = client
            .query_one("SELECT count(offer_key) FROM desk_phone_pairings", &[])
            .await
            .unwrap();
        kept.get(0)
    }

    /// Waits until `n` connections wait on another's lock.
    async fn waiting(client: &tokio_postgres::Client, n: i64) {
        let mut waits = 0;
        for _ in 0..500 {
            waits = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waits == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{waits} connections wait, not {n}");
    }

    #[tokio::test]
    async fn an_offer_is_claimed_once_in_time_and_keeps_no_key_after() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            let other = DeskStore::from_pool(pool);
            let secret = Secret::generate();
            let offer = store.phone_offer_put(PERSON, &secret).await;
            let offer = offer.unwrap().unwrap();
            let left = offer.expires_at - Utc::now();
            assert!(left <= chrono::Duration::seconds(i64::from(OFFER_SECS) + 5));
            assert!(left > chrono::Duration::seconds(i64::from(OFFER_SECS) - 30));
            let read = other.phone_offer(offer.id).await.unwrap().unwrap();
            assert_eq!(
                (read.person.as_str(), read.key.as_bytes(), read.pass_hash),
                (
                    PERSON,
                    secret.offer_key().as_bytes(),
                    secret.offer_pass().hash()
                ),
                "any copy of the hub can make the handshake and register the pass"
            );
            connected(&store).await;
            assert_eq!(claim(&store, Uuid::new_v4()).await, Claimed::Unknown);
            let phone = introduced(&new_phone(true));
            let elsewhere = store.phone_offer_claim(Uuid::new_v4(), offer.id, &phone);
            assert!(
                !matches!(elsewhere.await.unwrap(), Claimed::Taken { .. }),
                "only on the connection to the relay"
            );

            let claims = futures::future::join_all((0..8).map(|n| {
                let copy = if n % 2 == 0 { &store } else { &other };
                copy.phone_offer_claim(COPY, offer.id, &phone)
            }))
            .await;
            let count = |want: fn(&Claimed) -> bool| {
                let of = claims.iter().flatten().filter(|c| want(c));
                of.count()
            };
            assert_eq!(count(|c| matches!(c, Claimed::Taken { .. })), 1);
            assert_eq!(count(|c| *c == Claimed::Used), 7, "{claims:?}");
            assert!(store.phone_offer(offer.id).await.unwrap().is_none());
            assert_eq!(keys_kept(&store).await, 0);
            assert!(
                run(
                    &store,
                    "UPDATE desk_phone_pairings SET offer_key = pass_hash"
                )
                .await
                .is_err(),
                "a claimed offer never holds a key"
            );

            let late = offered(&store, PERSON).await;
            run(
                &store,
                "UPDATE desk_phone_pairings SET expires_at = now() - interval '1 second' \
                 WHERE claimed_at IS NULL",
            )
            .await
            .unwrap();
            assert!(store.phone_offer(late).await.unwrap().is_none());
            assert_eq!(claim(&store, late).await, Claimed::Expired);
            assert_eq!(state(&store, late).await, OfferState::Expired);
            assert_eq!(keys_kept(&store).await, 1);
            store.phone_offers_sweep().await.unwrap();
            assert_eq!(keys_kept(&store).await, 0);
            assert_eq!(claim(&store, late).await, Claimed::Expired);
            assert_eq!(state(&store, late).await, OfferState::Expired);

            run(
                &store,
                "UPDATE desk_phone_pairings SET expires_at = now() - interval '2 days'",
            )
            .await
            .unwrap();
            offered(&store, OTHER).await;
            assert_eq!(
                claim(&store, late).await,
                Claimed::Unknown,
                "an old offer is forgotten when the next is made"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_new_offer_ends_the_persons_unclaimed_ones_alone() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(false);
            let waits = claimed(&store, PERSON, &new).await;
            let theirs = offered(&store, OTHER).await;
            let first = offered(&store, PERSON).await;
            let (a, b) = tokio::join!(offered(&store, PERSON), offered(&store, PERSON));
            assert_eq!(claim(&store, first).await, Claimed::Ended);
            let open = [
                store.phone_offer(a).await.unwrap(),
                store.phone_offer(b).await.unwrap(),
            ];
            assert_eq!(open.iter().flatten().count(), 1, "of two at once, one");
            assert!(store.phone_offer(theirs).await.unwrap().is_some());
            assert_eq!(state(&store, first).await, ended(ANOTHER_CODE));
            assert_eq!(
                store.phone_allow(PERSON, waits, false).await.unwrap(),
                Allow::Allowed,
                "a phone already waiting to be allowed still can be"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_declined_phone_can_never_be_allowed() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let offer = claimed(&store, PERSON, &new).await;
            assert!(!store.phone_offer_decline(OTHER, offer).await.unwrap());
            assert!(store.phone_offer_decline(PERSON, offer).await.unwrap());
            assert!(!store.phone_offer_decline(PERSON, offer).await.unwrap());
            let refused = store.phone_allow(PERSON, offer, true).await;
            assert_eq!(refused.unwrap(), Allow::NotWaiting);
            assert_eq!(state(&store, offer).await, OfferState::Declined);

            let changed_their_mind = allowed(&store, PERSON, &new).await;
            let declined = store.phone_offer_decline(PERSON, changed_their_mind);
            assert!(declined.await.unwrap());
            for none in [offer, changed_their_mind] {
                let made = store.phone_pair(COPY, none, &new.pass).await;
                assert_eq!(made.unwrap(), None);
            }
            assert!(store.phones(PERSON).await.unwrap().is_empty());

            let unscanned = offered(&store, PERSON).await;
            assert!(store.phone_offer_decline(PERSON, unscanned).await.unwrap());
            assert_eq!(claim(&store, unscanned).await, Claimed::Ended);
            assert_eq!(
                store.phone_passes().await.unwrap().withdrawn,
                [unscanned],
                "the relay should forget the one no phone came by"
            );
            assert_eq!(keys_kept(&store).await, 0);

            let late = allowed(&store, PERSON, &new).await;
            store.phone_pair(COPY, late, &new.pass).await.unwrap();
            assert!(!store.phone_offer_decline(PERSON, late).await.unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_is_paired_once_and_only_when_its_person_allowed_it() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let offer = claimed(&store, PERSON, &new).await;
            let scannable = offered(&store, PERSON).await;
            let open = store.phone_offers_open(PERSON).await.unwrap();
            let left: Vec<_> = open.iter().map(|o| (o.id, o.seconds_left)).collect();
            let [(first, to_scan), (second, to_allow)] = left[..] else {
                panic!("{left:?}");
            };
            assert_eq!((first, second), (scannable, offer));
            assert!((100..=120).contains(&to_scan), "{to_scan}");
            assert!((580..=600).contains(&to_allow), "{to_allow}");
            assert!(store.phone_offers_open(OTHER).await.unwrap().is_empty());
            assert_eq!(
                state(&store, offer).await,
                OfferState::Waiting {
                    name: "Pocket".into(),
                    words: "zoo able zoo".into()
                }
            );
            let allow =
                async |person, offer, may| store.phone_allow(person, offer, may).await.unwrap();
            assert_eq!(allow(OTHER, offer, true).await, Allow::NotWaiting);
            for (unseen, back) in [
                ("words = 'zoo able'", "words = 'zoo able zoo'"),
                ("name = NULL", "name = 'Pocket'"),
            ] {
                let set = |to| format!("UPDATE desk_phone_pairings SET {to} WHERE words <> ''");
                run(&store, &set(unseen)).await.unwrap();
                assert!(store.phone_offer_state(offer).await.is_err(), "{unseen}");
                let blind = allow(PERSON, offer, true).await;
                assert_eq!(blind, Allow::NotWaiting, "{unseen}");
                run(&store, &set(back)).await.unwrap();
            }
            let pair = |holder| store.phone_pair(holder, offer, &new.pass);
            assert_eq!(pair(COPY).await.unwrap(), None, "nobody allowed it");
            assert_eq!(allow(PERSON, offer, true).await, Allow::Allowed);
            assert_eq!(allow(PERSON, offer, false).await, Allow::NotWaiting);
            assert_eq!(
                pair(Uuid::new_v4()).await.unwrap(),
                None,
                "only where it waits"
            );
            let (a, b) = tokio::join!(pair(COPY), pair(COPY));
            let made: Vec<Phone> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
            let [phone] = made.as_slice() else {
                panic!("one phone from one offer: {made:?}");
            };
            assert_eq!(
                (phone.person.as_str(), phone.name.as_str(), phone.may_run),
                (PERSON, "Pocket", true)
            );
            assert_eq!(
                (phone.link_key, phone.approval_key, phone.pass_hash),
                (new.link_key, new.approval_key, new.pass.hash())
            );
            assert_eq!(known(&store, phone.id).await.as_ref(), Some(phone));
            let name = "Pocket".to_string();
            assert_eq!(state(&store, offer).await, OfferState::Allowed { name });
            assert!(store.phone_given(phone.id).await.unwrap());
            assert!(!store.phone_given(phone.id).await.unwrap(), "once");
            let paired = OfferState::Paired { phone: phone.id };
            assert_eq!(state(&store, offer).await, paired);

            let stale = claimed(&store, PERSON, &new).await;
            run(
                &store,
                "UPDATE desk_phone_pairings SET claimed_at = now() - interval '11 minutes' \
                 WHERE paired_at IS NULL",
            )
            .await
            .unwrap();
            assert_eq!(allow(PERSON, stale, true).await, Allow::NotWaiting);
            assert!(store.phone_offers_open(PERSON).await.unwrap().is_empty());
            assert_eq!(state(&store, stale).await, OfferState::Expired);
        })
        .await;
    }

    #[tokio::test]
    async fn a_pairing_whose_connection_went_is_lost_unless_the_phone_may_have_its_pass() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = [(); 5].map(|()| new_phone(true));
            let pair = async |offer, new: &NewPhone| {
                let made = store.phone_pair(COPY, offer, &new.pass).await;
                made.unwrap().unwrap().id
            };
            let given = allowed(&store, PERSON, &new[0]).await;
            let has = pair(given, &new[0]).await;
            assert!(store.phone_given(has).await.unwrap());
            let never = allowed(&store, PERSON, &new[1]).await;
            let hasnt = pair(never, &new[1]).await;
            let said_yes = allowed(&store, PERSON, &new[2]).await;
            let waits = claimed(&store, PERSON, &new[3]).await;
            let alone = claimed(&store, OTHER, &new[4]).await;

            let not_its_own = Left {
                claimed: false,
                ..left(alone)
            };
            for (whose, ends) in [(not_its_own, false), (left(alone), true)] {
                store.phone_pairings_left(COPY, Some(&whose)).await.unwrap();
                assert_eq!(state(&store, alone).await == ended("quiet"), ends);
            }
            assert!(matches!(
                state(&store, waits).await,
                OfferState::Waiting { .. }
            ));
            store
                .phone_pairings_left(Uuid::new_v4(), None)
                .await
                .unwrap();
            assert!(
                known(&store, hasnt).await.is_some(),
                "a copy that holds nothing ends nothing"
            );

            store.phone_pairings_left(COPY, None).await.unwrap();
            assert_eq!(
                state(&store, given).await,
                OfferState::Paired { phone: has }
            );
            assert!(known(&store, has).await.is_some(), "it may have its pass");
            for lost in [never, said_yes] {
                assert_eq!(state(&store, lost).await, OfferState::Lost);
            }
            assert_eq!(state(&store, waits).await, ended("lost"));
            assert_eq!(store.phone(hasnt).await.unwrap(), None);
            assert!(!store.phone_given(hasnt).await.unwrap());
            let passes = store.phone_passes().await.unwrap();
            assert_eq!((passes.over, passes.waiting), (vec![hasnt], false));
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_marked_as_given_its_pass_but_surely_never_sent_it_is_lost() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            for sent in [true, false] {
                let new = new_phone(true);
                let offer = allowed(&store, PERSON, &new).await;
                let phone = store.phone_pair(COPY, offer, &new.pass).await;
                let phone = phone.unwrap().unwrap().id;
                assert!(store.phone_given(phone).await.unwrap());
                let left = Left {
                    sent,
                    ..left(offer)
                };
                store.phone_pairings_left(COPY, Some(&left)).await.unwrap();
                let (is, kept) = (state(&store, offer).await, known(&store, phone).await);
                match sent {
                    true => assert!(is == OfferState::Paired { phone } && kept.is_some()),
                    false => assert!(is == OfferState::Lost && kept.is_none()),
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_offer_whose_one_connection_ended_unclaimed_ends_for_good() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            connected(&store).await;
            let offer = offered(&store, PERSON).await;
            store.phone_pairings_left(COPY, None).await.unwrap();
            assert_eq!(
                state(&store, offer).await,
                OfferState::Opening,
                "the next connection has it"
            );
            for claimed in [false, true] {
                let offer = offered(&store, PERSON).await;
                let left = Left {
                    claimed,
                    ..left(offer)
                };
                let other = store.phone_pairings_left(Uuid::new_v4(), Some(&left));
                other.await.unwrap();
                assert_eq!(state(&store, offer).await, OfferState::Opening);
                store.phone_pairings_left(COPY, Some(&left)).await.unwrap();
                assert_eq!(state(&store, offer).await, ended("quiet"));
                assert_eq!(claim(&store, offer).await, Claimed::Ended, "a late claim");
                assert!(!store.phone_passes().await.unwrap().waiting);
            }
        })
        .await;
    }

    /// A pairing stopped halfway when the connection of its phone ends.
    #[tokio::test]
    async fn a_pairing_still_being_kept_when_its_connection_goes_is_lost_too() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let earlier = paired(&store, OTHER, &new).await;
            let offer = allowed(&store, PERSON, &new).await;
            let watch = store.pool().get().await.unwrap();
            let mut holder = store.pool().get().await.unwrap();
            let held = holder.transaction().await.unwrap();
            held.execute(
                "SELECT 1 FROM desk_phones WHERE id = $1 FOR UPDATE",
                &[&earlier.id],
            )
            .await
            .unwrap();
            let gone = left(offer);
            let ends = async {
                waiting(&watch, 1).await;
                store.phone_pairings_left(COPY, Some(&gone)).await
            };
            let let_go = async {
                waiting(&watch, 2).await;
                held.commit().await.unwrap();
            };
            let (made, ended, ()) =
                tokio::join!(store.phone_pair(COPY, offer, &new.pass), ends, let_go);
            ended.unwrap();
            let made = made.unwrap().unwrap();
            assert_eq!(store.phone(made.id).await.unwrap(), None);
            assert!(store.phones(PERSON).await.unwrap().is_empty());
            assert_eq!(state(&store, offer).await, OfferState::Lost);
        })
        .await;
    }

    #[tokio::test]
    async fn a_person_has_so_many_phones_counting_those_being_paired() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let each = usize::try_from(PHONES_EACH).unwrap();
            let mut last = None;
            for _ in 1..each {
                last = Some(paired(&store, PERSON, &new_phone(false)).await.id);
            }
            assert_eq!(store.phones_no_room(PERSON).await.unwrap(), None);
            let a = claimed(&store, PERSON, &new_phone(false)).await;
            let b = claimed(&store, PERSON, &new_phone(false)).await;
            let (first, second) = tokio::join!(
                store.phone_allow(PERSON, a, false),
                store.phone_allow(PERSON, b, false)
            );
            let (first, second) = (first.unwrap(), second.unwrap());
            let full = Allow::NoRoom(NoRoom::Theirs);
            let refused = match (first, second) {
                (Allow::Allowed, second) if second == full => b,
                (first, Allow::Allowed) if first == full => a,
                other => panic!("of two at once, one: {other:?}"),
            };
            let no_room = store.phones_no_room(PERSON).await.unwrap();
            assert_eq!(no_room, Some(NoRoom::Theirs));
            assert_eq!(store.phones_no_room(OTHER).await.unwrap(), None);
            assert!(matches!(
                state(&store, refused).await,
                OfferState::Waiting { .. }
            ));
            assert!(store.phone_remove(PERSON, last.unwrap()).await.unwrap());
            let allowed = store.phone_allow(PERSON, refused, false).await.unwrap();
            assert_eq!(allowed, Allow::Allowed);

            run(
                &store,
                "INSERT INTO desk_phones \
                   (id, person, name, link_key, pass_hash, may_run, paired_at, given_at) \
                 SELECT gen_random_uuid(), 'person-' || n, 'P', sha256(n::text::bytea), \
                   sha256(n::text::bytea), false, now(), now() \
                 FROM generate_series(100, 154) n",
            )
            .await
            .unwrap();
            assert_eq!(
                store.phones_no_room(OTHER).await.unwrap(),
                Some(NoRoom::Hubs),
                "one removed keeps its pass until it is told"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_person_makes_so_many_offers_an_hour() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let mut last = None;
            for _ in 0..OFFERS_AN_HOUR {
                last = Some(offered(&store, PERSON).await);
            }
            let offer = async |person| store.phone_offer_put(person, &Secret::generate()).await;
            assert!(offer(PERSON).await.unwrap().is_none());
            assert_eq!(state(&store, last.unwrap()).await, OfferState::Opening);
            assert!(offer(OTHER).await.unwrap().is_some());
            run(
                &store,
                "UPDATE desk_phone_pairings SET expires_at = expires_at - interval '1 hour'",
            )
            .await
            .unwrap();
            assert!(offer(PERSON).await.unwrap().is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn an_offer_says_whether_the_relay_took_it() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            connected(&store).await;
            let passes = async || store.phone_passes().await.unwrap().offers;
            let offer = offered(&store, PERSON).await;
            let kept = passes().await;
            assert_eq!((kept.len(), kept[0].id, kept[0].ready), (1, offer, false));
            assert!((100..=120).contains(&kept[0].seconds), "{kept:?}");
            store
                .phone_offer_relayed(Uuid::new_v4(), offer, None)
                .await
                .unwrap();
            assert_eq!(state(&store, offer).await, OfferState::Opening);
            store.phone_offer_relayed(COPY, offer, None).await.unwrap();
            assert_eq!(state(&store, offer).await, OfferState::Ready);
            assert!(passes().await[0].ready);

            let refused = offered(&store, OTHER).await;
            store
                .phone_offer_relayed(COPY, refused, Some("full"))
                .await
                .unwrap();
            let reason = "full".to_string();
            assert_eq!(state(&store, refused).await, OfferState::Refused { reason });
            assert!(store.phone_offer(refused).await.unwrap().is_none());
            assert_eq!(passes().await.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn starting_again_ends_every_pairing_and_the_connection() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, PERSON, &new_phone(true)).await;
            let untold = paired(&store, OTHER, &new_phone(true)).await;
            assert!(store.phone_remove(OTHER, untold.id).await.unwrap());
            let waits = claimed(&store, PERSON, &new_phone(true)).await;
            store.phone_link_connected(COPY).await.unwrap();
            assert!(store.phone_link().await.unwrap().connected);
            store.phones_start_again().await.unwrap();
            assert_eq!(store.phone(phone.id).await.unwrap(), None);
            assert_eq!(state(&store, waits).await, ended(STARTED_AGAIN));
            assert!(store.phone_passes().await.unwrap().wanted.is_empty());
            assert!(!store.phone_link().await.unwrap().connected);
            let lasts = Duration::from_secs(30);
            assert!(!store.phone_link_renew(COPY, lasts).await.unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn another_relay_ends_what_is_under_way_and_the_same_one_nothing() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let at = |relay: &str| relay.parse::<RelayAddress>().unwrap();
            let (default, home) = (at("https://relay.example.com"), at("https://relay.home"));
            let own = |relay: &RelayAddress| RelayChoice::Own {
                relay: relay.clone(),
            };
            let choose = async |choice: &RelayChoice| {
                let kept = store.phone_relay_choose(choice, Some(&default)).await;
                kept.unwrap();
                assert_eq!(store.phone_relay().await.unwrap(), *choice);
            };
            let in_all = async || store.phones_in_all().await.unwrap();
            let holds = async || {
                let lasts = Duration::from_secs(600);
                store.phone_link_renew(COPY, lasts).await.unwrap()
            };
            assert_eq!(store.phone_relay().await.unwrap(), RelayChoice::Default);

            let phone = paired(&store, PERSON, &new_phone(true)).await;
            let gone = paired(&store, OTHER, &new_phone(true)).await;
            assert!(store.phone_remove(OTHER, gone.id).await.unwrap());
            let new = new_phone(true);
            let half = allowed(&store, OTHER, &new).await;
            let made = store.phone_pair(COPY, half, &new.pass).await;
            made.unwrap().unwrap();
            let granted = allowed(&store, "person-3", &new_phone(true)).await;
            let waits = claimed(&store, "person-4", &new_phone(true)).await;
            let open = offered(&store, PERSON).await;
            assert_eq!(in_all().await, 4);

            choose(&own(&default)).await;
            assert!(holds().await, "it is the relay it was");
            assert_eq!(state(&store, open).await, OfferState::Opening);
            assert_eq!(in_all().await, 4);

            choose(&own(&home)).await;
            assert!(!holds().await);
            for offer in [open, waits, granted, half] {
                assert_eq!(state(&store, offer).await, ended(RELAY_CHANGED));
            }
            assert!(store.phones(OTHER).await.unwrap().is_empty());
            assert_eq!(store.phones(PERSON).await.unwrap(), [phone]);
            assert_eq!(in_all().await, 1);

            connected(&store).await;
            let lasts = Duration::from_secs(1800);
            let refused = store.phone_link_give_up(COPY, lasts, Some("tooManyNew"));
            refused.await.unwrap();
            choose(&RelayChoice::Off).await;
            let link = store.phone_link().await.unwrap();
            assert_eq!((link.problem, link.retry_in), (None, None));

            store
                .put_setting(RELAY, &json!({ "choice": "own", "relay": "http://a" }))
                .await
                .unwrap();
            assert!(store.phone_relay().await.unwrap_err().is::<RelayUnread>());
            connected(&store).await;
            choose(&RelayChoice::Default).await;
            assert!(!holds().await, "nobody knows which relay that was");
        })
        .await;
    }

    #[tokio::test]
    async fn one_key_is_one_phone_of_whoever_paired_it_last() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let bystander = paired(&store, PERSON, &new_phone(true)).await;
            let first = paired(&store, PERSON, &new).await;
            let again = paired(&store, PERSON, &new).await;
            assert_eq!(store.phone_standing(first.id).await.unwrap(), None);
            let theirs = paired(&store, OTHER, &new).await;
            assert_eq!(
                store.phone(again.id).await.unwrap(),
                None,
                "paired by a second person, it is the first one's no more"
            );
            let mut earlier = [first.id, again.id];
            earlier.sort();
            assert_eq!(
                store.phone_passes().await.unwrap().over,
                earlier,
                "its earlier passes go"
            );
            assert_eq!(
                store.phones(PERSON).await.unwrap(),
                std::slice::from_ref(&bystander)
            );
            assert_eq!(store.phones(OTHER).await.unwrap(), [theirs]);

            let mine = allowed(&store, PERSON, &new).await;
            let others = allowed(&store, OTHER, &new).await;
            let (a, b) = tokio::join!(
                store.phone_pair(COPY, mine, &new.pass),
                store.phone_pair(COPY, others, &new.pass)
            );
            let made = [a.unwrap().unwrap(), b.unwrap().unwrap()];
            let mut standings = Vec::new();
            for phone in &made {
                standings.push(store.phone_standing(phone.id).await.unwrap());
            }
            assert_eq!(
                standings.iter().filter(|s| s.is_none()).count(),
                1,
                "paired twice at once, the second ends the first: {standings:?}"
            );
            assert!(store.phones(PERSON).await.unwrap().contains(&bystander));
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_runs_things_only_while_its_switch_and_its_persons_are_on() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let on = paired(&store, PERSON, &new_phone(true)).await.id;
            let off = paired(&store, PERSON, &new_phone(false)).await.id;
            let theirs = paired(&store, OTHER, &new_phone(true)).await.id;
            assert!(store.phones_may_run(PERSON).await.unwrap());
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(true));
            assert_eq!(store.phone_standing(off).await.unwrap(), standing(false));

            store.set_phones_may_run(PERSON, false).await.unwrap();
            assert!(!store.phones_may_run(PERSON).await.unwrap());
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(false));
            assert!(
                known(&store, on).await.unwrap().may_run,
                "its own switch stays as it was set"
            );
            assert!(store.phones_may_run(OTHER).await.unwrap());
            assert_eq!(
                store.phone_standing(theirs).await.unwrap(),
                Some(Standing::Paired {
                    person: OTHER.into(),
                    may_run: true
                })
            );
            store.set_phones_may_run(PERSON, true).await.unwrap();
            assert_eq!(store.phone_standing(on).await.unwrap(), standing(true));
            assert_eq!(store.phone_standing(off).await.unwrap(), standing(false));
        })
        .await;
    }

    #[tokio::test]
    async fn a_person_changes_and_removes_only_their_own_phone() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, PERSON, &new_phone(true)).await;
            let second = paired(&store, PERSON, &new_phone(true)).await;
            let theirs = paired(&store, OTHER, &new_phone(true)).await;
            assert_eq!(phone.last_seen_at, None);
            store.phone_seen(phone.id).await.unwrap();

            let change = async |name, may_run| {
                let changed = store.phone_change(PERSON, phone.id, name, may_run).await;
                changed.unwrap().unwrap()
            };
            let renamed = change(Some(" Sp\u{202e}are\n"), None).await;
            assert_eq!((renamed.name.as_str(), renamed.may_run), ("Spare", true));
            assert!(renamed.last_seen_at.is_some());
            let held = change(None, Some(false)).await;
            assert_eq!((held.name.as_str(), held.may_run), ("Spare", false));
            assert!(store
                .phone_change(PERSON, phone.id, Some("\u{200b}"), None)
                .await
                .is_err());

            let refused = store.phone_change(OTHER, phone.id, Some("Mine"), Some(true));
            assert_eq!(refused.await.unwrap(), None);
            assert!(!store.phone_remove(OTHER, phone.id).await.unwrap());
            assert_eq!(known(&store, phone.id).await, Some(held));

            assert!(store.phone_remove(PERSON, phone.id).await.unwrap());
            assert!(!store.phone_remove(PERSON, phone.id).await.unwrap());
            let kept = Some(Known::Removed {
                person: PERSON.into(),
                link_key: phone.link_key,
            });
            assert_eq!(store.phone(phone.id).await.unwrap(), kept);
            assert_eq!(
                store.phone_standing(phone.id).await.unwrap(),
                Some(Standing::Removed)
            );
            let back = store.phone_change(PERSON, phone.id, Some("Back"), Some(true));
            assert_eq!(back.await.unwrap(), None);
            store.phone_seen(phone.id).await.unwrap();
            assert_eq!(store.phone(phone.id).await.unwrap(), kept);
            for given_back in [
                "approval_key = '\\x04'::bytea || decode(repeat('07', 64), 'hex')",
                "may_run = true",
            ] {
                let sql =
                    format!("UPDATE desk_phones SET {given_back} WHERE removed_at IS NOT NULL");
                assert!(run(&store, &sql).await.is_err(), "{given_back}");
            }
            assert_eq!(store.phones(PERSON).await.unwrap(), [second]);
            assert_eq!(store.phones(OTHER).await.unwrap(), [theirs]);
            assert_eq!(store.phone_standing(Uuid::new_v4()).await.unwrap(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_removed_phone_keeps_its_pass_until_it_is_told_or_a_month_goes_by() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let paired_still = paired(&store, PERSON, &new_phone(true)).await;
            let told = paired(&store, PERSON, &new_phone(true)).await;
            let lost = paired(&store, PERSON, &new_phone(true)).await;
            let over = async || store.phone_passes().await.unwrap().over;
            for phone in [&told, &lost] {
                assert!(store.phone_remove(PERSON, phone.id).await.unwrap());
            }
            for id in [paired_still.id, Uuid::new_v4()] {
                store.phone_told(id).await.unwrap();
                store.phone_pass_forgotten(id).await.unwrap();
            }
            assert_eq!(
                known(&store, paired_still.id).await.as_ref(),
                Some(&paired_still),
                "one still paired is neither told nor forgotten"
            );
            assert!(over().await.is_empty(), "both may still be told");

            store.phone_told(told.id).await.unwrap();
            assert_eq!(store.phone(told.id).await.unwrap(), None);
            let mut wanted = [&paired_still, &lost].map(|p| (p.id, p.pass_hash));
            wanted.sort();
            assert_eq!(
                store.phone_passes().await.unwrap(),
                Passes {
                    wanted: wanted.into(),
                    over: vec![told.id],
                    ..Passes::default()
                }
            );
            store.phone_pass_forgotten(told.id).await.unwrap();
            assert!(over().await.is_empty());

            run(
                &store,
                "UPDATE desk_phones SET removed_at = now() - interval '31 days' \
                 WHERE told_at IS NULL AND removed_at IS NOT NULL",
            )
            .await
            .unwrap();
            assert_eq!(over().await, [lost.id]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_removed_phone_paired_again_is_never_told_it_was_removed() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let old = paired(&store, PERSON, &new).await;
            assert!(store.phone_remove(PERSON, old.id).await.unwrap());
            let back = paired(&store, PERSON, &new).await;
            assert_eq!(store.phone(old.id).await.unwrap(), None);
            assert_eq!(store.phone_standing(old.id).await.unwrap(), None);
            assert_eq!(known(&store, back.id).await, Some(back));
        })
        .await;
    }

    #[tokio::test]
    async fn a_decision_signed_as_its_phone_is_removed_waits_and_finds_no_key() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, PERSON, &new_phone(true)).await;
            let watch = store.pool().get().await.unwrap();
            let mut remover = store.pool().get().await.unwrap();
            let removing = remover.transaction().await.unwrap();
            removing
                .execute(
                    "UPDATE desk_phones SET removed_at = now(), approval_key = NULL, \
                     may_run = false WHERE id = $1",
                    &[&phone.id],
                )
                .await
                .unwrap();
            let mut client = store.pool().get().await.unwrap();
            let deciding = client.transaction().await.unwrap();
            let removed = async {
                waiting(&watch, 1).await;
                removing.commit().await.unwrap();
            };
            let (signs, ()) = tokio::join!(phone_signs(&deciding, phone.id), removed);
            assert_eq!(signs.unwrap(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_is_removed_before_a_decision_it_signs_or_after_never_during() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = new_phone(true);
            let phone = paired(&store, PERSON, &new).await;
            let watch = store.pool().get().await.unwrap();
            let mut client = store.pool().get().await.unwrap();
            let deciding = client.transaction().await.unwrap();
            assert_eq!(
                phone_signs(&deciding, phone.id).await.unwrap(),
                new.approval_key.map(|key| (PERSON.to_string(), key))
            );
            let decided = async {
                waiting(&watch, 1).await;
                let still = phone_signs(&deciding, phone.id).await.unwrap().is_some();
                deciding.commit().await.unwrap();
                still
            };
            let (removed, still) = tokio::join!(store.phone_remove(PERSON, phone.id), decided);
            assert!(removed.unwrap() && still);
            let after = client.transaction().await.unwrap();
            assert_eq!(phone_signs(&after, phone.id).await.unwrap(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_with_no_passcode_has_no_approval_key() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let new = NewPhone {
                approval_key: None,
                ..new_phone(false)
            };
            assert_eq!(paired(&store, PERSON, &new).await.approval_key, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_persons_phones_are_handed_on_or_erased_whole_and_nobody_elses() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let gone = paired(&store, PERSON, &new_phone(true)).await;
            assert!(store.phone_remove(PERSON, gone.id).await.unwrap());
            assert_eq!(store.phones_held(PERSON).await.unwrap(), 0);
            assert_eq!(
                store.phone_people().await.unwrap(),
                [(PERSON.to_string(), 1)],
                "found by a removed phone alone"
            );
            let phone = paired(&store, PERSON, &new_phone(true)).await;
            let theirs = paired(&store, OTHER, &new_phone(true)).await;
            assert_eq!(store.phones_held(PERSON).await.unwrap(), 1);

            store.set_phones_may_run(PERSON, false).await.unwrap();
            store.set_phones_may_run("person-3", true).await.unwrap();
            store.phones_reassign(PERSON, "person-3").await.unwrap();
            assert!(
                !store.phones_may_run("person-3").await.unwrap(),
                "off for either is off for both"
            );
            assert!(store.phones_may_run(PERSON).await.unwrap());
            let moved = store.phones("person-3").await.unwrap();
            assert_eq!(moved.iter().map(|p| p.id).collect::<Vec<_>>(), [phone.id]);
            assert_eq!(moved[0].approval_key, phone.approval_key);
            assert_eq!(
                store.phone(gone.id).await.unwrap(),
                Some(Known::Removed {
                    person: "person-3".into(),
                    link_key: gone.link_key
                })
            );

            store.phones_forget("person-3").await.unwrap();
            for erased in [phone.id, gone.id] {
                assert_eq!(store.phone(erased).await.unwrap(), None);
            }
            assert_eq!(
                store.phone_people().await.unwrap(),
                [(OTHER.to_string(), 1)]
            );
            let passes = store.phone_passes().await.unwrap();
            assert_eq!(passes.wanted, [(theirs.id, theirs.pass_hash)]);
            assert_eq!(passes.over.len(), 2, "the relay has yet to forget both");
            for erased in [phone.id, gone.id] {
                store.phone_pass_forgotten(erased).await.unwrap();
            }
            assert!(store.phone_passes().await.unwrap().over.is_empty());
            assert_eq!(store.phones(OTHER).await.unwrap(), [theirs]);
        })
        .await;
    }

    /// DW-1311: merging a person and erasing one outlast the statement limit
    /// their pool sets, which holds again after.
    #[tokio::test]
    async fn a_whole_persons_phones_outlast_the_statement_limit() {
        use crate::store::tests::{brief_pool, slowed, still_brief};
        with_test_pool(brief_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            paired(&store, PERSON, &new_phone(true)).await;
            slowed(&pool, "UPDATE", &["desk_phones"]).await;
            slowed(&pool, "DELETE", &["desk_phones"]).await;

            store.phones_reassign(PERSON, OTHER).await.unwrap();
            assert_eq!(store.phones_held(OTHER).await.unwrap(), 1);
            store.phones_forget(OTHER).await.unwrap();
            assert_eq!(store.phones_held(OTHER).await.unwrap(), 0);
            still_brief(&pool).await;
        })
        .await;
    }

    #[tokio::test]
    async fn one_copy_holds_the_relay_until_it_gives_it_up_or_its_time_is_over() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
            let lasts = Duration::from_secs(30);
            let takes = async |copy| store.phone_link_take(copy, lasts, false).await.unwrap();
            let (first, second) = tokio::join!(takes(a), takes(b));
            assert_ne!(first, second, "of two at once, one");
            let (holder, other) = if first { (a, b) } else { (b, a) };
            let renews = async |copy| store.phone_link_renew(copy, lasts).await.unwrap();
            let gives_up = async |copy, wait, problem| {
                store.phone_link_give_up(copy, wait, problem).await.unwrap();
            };
            assert!(renews(holder).await && !renews(other).await);
            assert!(takes(holder).await, "one that may have it already does");
            gives_up(other, lasts, None).await;
            assert!(!takes(other).await, "only its holder gives it up");
            gives_up(holder, Duration::ZERO, Some("lost")).await;
            let state = |connected, problem: Option<&str>| LinkState {
                connected,
                problem: problem.map(str::to_string),
                retry_in: None,
            };
            let link = async || store.phone_link().await.unwrap();
            assert_eq!(link().await, state(false, Some("lost")));
            assert!(takes(other).await);
            store.phone_link_connected(holder).await.unwrap();
            assert!(!link().await.connected, "it holds it no more");
            store.phone_link_connected(other).await.unwrap();
            assert_eq!(link().await, state(true, None));

            gives_up(other, lasts, Some("tooMany")).await;
            let waits = link().await.retry_in.unwrap();
            assert!((1..=30).contains(&waits), "{waits}");
            assert!(
                !takes(holder).await && !takes(other).await,
                "every copy waits"
            );
            assert!(store.phone_link_take(holder, lasts, true).await.unwrap());
            assert!(renews(holder).await, "that wait is over");
            run(
                &store,
                "UPDATE desk_phone_link SET held_until = now() - interval '1 second'",
            )
            .await
            .unwrap();
            assert!(!link().await.connected, "one that died isn't connected");
            assert!(takes(other).await, "one that died is followed");
            assert!(!renews(holder).await);
        })
        .await;
    }

    /// A pairing stopped halfway, holding its offer, when its person is
    /// erased or merged: the phone it makes goes the same way.
    #[tokio::test]
    async fn a_pairing_under_way_is_erased_or_handed_on_with_its_person() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            for merged in [false, true] {
                let new = new_phone(true);
                let earlier = paired(&store, OTHER, &new).await;
                let offer = allowed(&store, PERSON, &new).await;
                let watch = store.pool().get().await.unwrap();
                let mut holder = store.pool().get().await.unwrap();
                let held = holder.transaction().await.unwrap();
                held.execute(
                    "SELECT 1 FROM desk_phones WHERE id = $1 FOR UPDATE",
                    &[&earlier.id],
                )
                .await
                .unwrap();
                let end = async {
                    waiting(&watch, 1).await;
                    match merged {
                        true => store.phones_reassign(PERSON, "person-3").await,
                        false => store.phones_forget(PERSON).await,
                    }
                };
                let let_go = async {
                    waiting(&watch, 2).await;
                    held.commit().await.unwrap();
                };
                let (made, ended, ()) =
                    tokio::join!(store.phone_pair(COPY, offer, &new.pass), end, let_go);
                ended.unwrap();
                drop((watch, holder));
                let made = made.unwrap().unwrap();
                assert!(store.phones(PERSON).await.unwrap().is_empty());
                assert_eq!(
                    known(&store, made.id).await.map(|p| p.person),
                    merged.then(|| "person-3".to_string())
                );
            }
        })
        .await;
    }
}
