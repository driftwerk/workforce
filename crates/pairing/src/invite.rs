//! A person's device letting another in: the first invites whoever holds a
//! secret, by the secret's hash, and the second joins with the secret itself.
//! What a join does is decided here, from what the store read in one
//! transaction, so both stores decide alike.

use chrono::{DateTime, Duration, Utc};

use crate::types::{ApprovedDevice, LetIn};

/// How long an invitation lasts.
pub const INVITE_TTL_SECS: i64 = 120;
/// The most devices a person's own devices may have let in at once.
pub const MOST_LET_IN: usize = 8;
/// How long a finished invitation is kept, so its hash is never given again.
pub(crate) const INVITE_KEPT_SECS: i64 = 24 * 60 * 60;

/// When an invitation closed now is said to have run out: as it began at the
/// latest, so none is open to a join under way, or to a clock a little behind.
pub(crate) fn closed_at() -> DateTime<Utc> {
    Utc::now() - Duration::seconds(INVITE_TTL_SECS)
}

/// An invitation, by the hash of the secret whoever is invited holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInvite {
    pub secret_hash: String,
    /// What the device that joins is let in as.
    pub let_in: LetIn,
    /// The person whose device gave it, and whose the one that joins is.
    pub person: String,
    pub expires_at: DateTime<Utc>,
    /// The `client_id` that joined with it, and the device it became.
    pub joined: Option<(String, String)>,
}

impl DeviceInvite {
    /// Whether inviting again as `again` is the same invitation, still open.
    pub(crate) fn still(&self, again: &Self, now: DateTime<Utc>) -> bool {
        self.let_in == again.let_in
            && self.person == again.person
            && self.joined.is_none()
            && self.expires_at > now
    }
}

/// A device joining with a secret, as the hub vouches for its person.
#[derive(Debug, Clone)]
pub struct InvitedJoin {
    pub secret_hash: String,
    pub client_id: String,
    pub device_name: String,
    pub scopes: Vec<String>,
    pub token_hash: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub person: JoiningPerson,
    pub now: DateTime<Utc>,
}

/// The person whose device invited, from the identity store.
#[derive(Debug, Clone, Default)]
pub struct JoiningPerson {
    /// Joins are made one at a time for each.
    pub id: String,
    /// Every device of theirs.
    pub devices: Vec<String>,
    /// Those of the kind that joins.
    pub phones: Vec<String>,
}

/// Why a join was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinRefused {
    /// No such invitation, or it ran out, was used, or the device that gave
    /// it is no longer let in, or no longer that person's: never said which.
    NotInvited,
    /// The device is connected already as someone else's, or another kind.
    NotYours,
    /// The person's devices have let in [`MOST_LET_IN`].
    TooMany,
}

/// What the store read for a join, in the join's transaction.
pub(crate) struct Standing {
    pub(crate) invite: Option<DeviceInvite>,
    /// The device that invited.
    pub(crate) inviter: Option<ApprovedDevice>,
    /// The approved device that has the joining one's `client_id`.
    pub(crate) same_client: Option<ApprovedDevice>,
    /// Whether the joining one was revoked since it was invited.
    pub(crate) was_revoked: bool,
    /// The approved devices the person's own let in.
    pub(crate) let_in: Vec<ApprovedDevice>,
}

/// What a join writes.
#[derive(Debug)]
pub(crate) struct Joining {
    pub(crate) device: ApprovedDevice,
    /// The devices it replaces, revoked.
    pub(crate) replaces: Vec<String>,
}

pub(crate) fn decide(join: &InvitedJoin, standing: Standing) -> Result<Joining, JoinRefused> {
    let live = |device: &ApprovedDevice| {
        !device.revoked && device.expires_at.is_none_or(|at| at > join.now)
    };
    let theirs = |id: &str, among: &[String]| among.iter().any(|each| each == id);

    let invite = standing
        .invite
        .filter(|_| !standing.was_revoked)
        .filter(|invite| invite.expires_at > join.now && invite.person == join.person.id)
        .filter(|invite| {
            let still_in = |id: &str| standing.let_in.iter().any(|d| d.id == id && live(d));
            let used = invite.joined.as_ref();
            used.is_none_or(|(client, device)| *client == join.client_id && still_in(device))
        })
        .ok_or(JoinRefused::NotInvited)?;
    standing
        .inviter
        .filter(|by| live(by) && by.let_in.is_none() && theirs(&by.id, &join.person.devices))
        .ok_or(JoinRefused::NotInvited)?;

    let joined = invite.joined.as_ref().map(|(_, device)| device);
    let known = |device: &ApprovedDevice| {
        theirs(&device.id, &join.person.phones) || joined == Some(&device.id)
    };
    if standing
        .same_client
        .as_ref()
        .is_some_and(|device| live(device) && !known(device))
    {
        return Err(JoinRefused::NotYours);
    }
    let id = standing
        .same_client
        .filter(known)
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), |device| device.id);

    let (replaces, others): (Vec<_>, Vec<_>) = standing
        .let_in
        .into_iter()
        .filter(|device| live(device) && device.id != id)
        .partition(|device| {
            device
                .let_in
                .as_ref()
                .is_some_and(|l| l.key == invite.let_in.key)
        });
    if others.len() >= MOST_LET_IN {
        return Err(JoinRefused::TooMany);
    }
    Ok(Joining {
        device: ApprovedDevice {
            id,
            device_name: join.device_name.clone(),
            client_id: Some(join.client_id.clone()),
            scopes: join.scopes.clone(),
            token_hash: join.token_hash.clone(),
            created_at: join.now,
            last_used: None,
            revoked: false,
            expires_at: join.expires_at,
            let_in: Some(invite.let_in),
        },
        replaces: replaces.into_iter().map(|device| device.id).collect(),
    })
}
