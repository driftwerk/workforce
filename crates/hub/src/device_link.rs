//! Approving a device pairing and connecting the device to its person.
//!
//! A device asks for a code; someone approves the code into an account. Every
//! approval goes through [`approve_and_link`]:
//!
//! - the person signs in on the hub's `/pair` page and approves the code into
//!   their own account (`POST /api/pair/device/approve-self`);
//! - an admin assigns a waiting device to a person they choose
//!   (`POST /api/pair/device/approve`);
//! - an agent's `pairing.approve` approves it into the account of the person
//!   who asked, or, for an admin, of the person named;
//! - the older admin route (`POST /api/pair/approve/{code}`) links by the
//!   `identity_hint` the device sent, as it always has.
//!
//! [`link_existing_device`] connects a device approved without one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use workforce_identity::store::{IdentityStore, PeopleChange, Whom};
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus, ProvisioningSource};
use workforce_pairing::types::{
    ApprovedDevice, DevicePairingRequest, PairingStatus, DEFAULT_DEVICE_KIND, DEVICE_KINDS,
};
use workforce_pairing::{DevicePairingService, Registered, Slot};

/// Whom an approval connects the new device to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LinkChoice {
    /// The pending request's self-asserted `identity_hint`: a UUID or a known
    /// email links, an unknown email auto-provisions, no hint stays anonymous.
    /// Only the older admin route approves this way.
    FromHint,
    /// An identity the approver established — the signed-in person, the
    /// person an agent is talking to, or one an admin chose.
    Identity {
        id: uuid::Uuid,
        /// An admin chose this person. Only an admin may move a device that
        /// already belongs to someone else (a re-pair carrying its
        /// `client_id`); anyone else approving such a code is refused, so a
        /// member can't take over — or revoke — another person's device.
        by_admin: bool,
    },
}

/// Why a code could not be approved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApproveError {
    /// No such code, or it has expired — the same answer for both, so a probe
    /// can't tell an issued code from one that never existed.
    NotFound,
    /// The code was already approved or rejected.
    AlreadyUsed,
    /// The identity to connect to can't take a device.
    Identity(String),
    Failed(String),
}

impl ApproveError {
    /// The plain sentence a person is shown.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NotFound => "This pairing code has expired or doesn't exist. \
                               Ask the device for a new code."
                .to_string(),
            Self::AlreadyUsed => "This pairing code has already been used.".to_string(),
            Self::Identity(why) | Self::Failed(why) => why.clone(),
        }
    }

    pub(crate) fn status(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::AlreadyUsed => StatusCode::CONFLICT,
            Self::Identity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Failed(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// The `linked_ids` key one device is recorded under: `{kind}:{device_id}`.
///
/// `linked_ids` maps a key to one id, and pairing used to key a device by its
/// kind alone — so a person's second Mac or iPad, or a re-pair, silently
/// replaced the first, whose token went on working anonymously. Keying each
/// device by itself lets a person hold any number of each kind, keeps every
/// link findable by `get_by_linked_id`, and lets identity merges move them
/// like any other link.
pub(crate) fn device_link_key(kind: &str, device_id: &str) -> String {
    format!("{kind}:{device_id}")
}

/// Every kind a device may have been linked under, aliases included.
fn lookup_kinds() -> impl Iterator<Item = &'static str> {
    DEVICE_KINDS.iter().copied().chain(
        workforce_pairing::types::DEVICE_KIND_ALIASES
            .iter()
            .map(|(alias, _)| *alias),
    )
}

/// Every key `device_id` may be linked under: its own `{kind}:{device_id}`,
/// or one kind's single slot as pairing used to record it (including the
/// `desk` alias Desk once paired under).
fn lookup_keys(device_id: &str) -> impl Iterator<Item = String> + '_ {
    lookup_kinds()
        .map(move |kind| device_link_key(kind, device_id))
        .chain(lookup_kinds().map(str::to_string))
}

/// Every link that makes someone a holder of `device_id`.
pub(crate) fn links_to(device_id: &str) -> Vec<(String, String)> {
    lookup_keys(device_id)
        .map(|key| (key, device_id.to_string()))
        .collect()
}

/// Whether `device_id` under `key` is a link to a device.
pub(crate) fn is_device_link(key: &str, device_id: &str) -> bool {
    lookup_keys(device_id).any(|known| known == key)
}

/// Whether the hub finds a person by what is linked under `key`: a sign-in, a
/// Slack account, or a device of any kind.
pub(crate) fn finds_a_person(key: &str) -> bool {
    let kind = key.split(':').next().unwrap_or(key);
    lookup_kinds()
        .chain(crate::verified_email::Source::ALL.map(|source| source.link()))
        .any(|known| known.eq_ignore_ascii_case(kind))
}

/// The identity holding `device_id`, under whichever key it was linked:
/// its own `{kind}:{device_id}` key, or one kind's single slot as pairing
/// used to record it (including the `desk` alias Desk once paired under).
fn holder_of(store: &dyn IdentityStore, device_id: &str) -> Option<Identity> {
    try_holder_of(store, device_id).ok().flatten()
}

/// [`holder_of`], telling a store that couldn't answer apart from a device
/// no one holds.
pub(crate) fn try_holder_of(
    store: &dyn IdentityStore,
    device_id: &str,
) -> eyre::Result<Option<Identity>> {
    for key in lookup_keys(device_id) {
        if let Some(identity) = store.get_by_linked_id(&key, device_id)? {
            return Ok(Some(identity));
        }
    }
    Ok(None)
}

/// Resolve the identity that owns `device_id`, whatever kind it paired as and
/// however it was recorded.
pub(crate) fn identity_for_device(store: &dyn IdentityStore, device_id: &str) -> Option<String> {
    holder_of(store, device_id).map(|identity| identity.id.to_string())
}

/// [`identity_for_device`], or the store's error when it couldn't answer,
/// for a caller that must not take "couldn't tell" for "no one".
pub(crate) fn try_identity_for_device(
    store: &dyn IdentityStore,
    device_id: &str,
) -> eyre::Result<Option<String>> {
    Ok(try_holder_of(store, device_id)?.map(|identity| identity.id.to_string()))
}

/// Whether `identity` holds `device_id` as a `kind` device, under any key
/// [`holder_of`] accepts for that kind: its canonical name and aliases
/// (`desk`), per device or in the single slot.
fn held_as(identity: &Identity, kind: &str, device_id: &str) -> bool {
    std::iter::once(kind)
        .chain(
            workforce_pairing::types::DEVICE_KIND_ALIASES
                .iter()
                .filter(|(_, canonical)| *canonical == kind)
                .map(|(alias, _)| *alias),
        )
        .flat_map(|k| [device_link_key(k, device_id), k.to_string()])
        .any(|key| {
            identity
                .linked_ids
                .get(&key)
                .is_some_and(|id| id == device_id)
        })
}

/// Whether `device_id` was paired as a desktop (Desk) device to the person
/// holding it.
pub(crate) fn is_desktop_device(store: &dyn IdentityStore, device_id: &str) -> bool {
    desktop_holder(store, device_id).is_ok_and(|holder| holder.is_some())
}

/// The kind `device_id` is held as when that is no default: someone said so
/// then, the device as it paired or whoever linked it.
pub(crate) fn kind_said(store: &dyn IdentityStore, device_id: &str) -> Option<&'static str> {
    let holder = holder_of(store, device_id)?;
    DEVICE_KINDS
        .iter()
        .copied()
        .filter(|kind| *kind != DEFAULT_DEVICE_KIND)
        .find(|kind| held_as(&holder, kind, device_id))
}

/// The person `device_id` was paired with as a desktop (Desk) device, or the
/// store's error when it couldn't answer.
pub(crate) fn desktop_holder(
    store: &dyn IdentityStore,
    device_id: &str,
) -> eyre::Result<Option<Identity>> {
    Ok(try_holder_of(store, device_id)?
        .filter(|identity| held_as(identity, "desktop_device", device_id)))
}

/// The identity holding `device_id`, for listing who each device belongs to.
pub(crate) fn device_owner(store: &dyn IdentityStore, device_id: &str) -> Option<Identity> {
    holder_of(store, device_id)
}

/// Make `change` to `person` and to everyone `device_id` is linked to, held
/// meanwhile.
fn change_holders(
    store: &dyn IdentityStore,
    device_id: &str,
    person: uuid::Uuid,
    change: PeopleChange<'_>,
) -> eyre::Result<()> {
    let keys: Vec<String> = lookup_keys(device_id).collect();
    let whom = Whom::Linked {
        linked: device_id,
        keys: &keys,
        and: person,
    };
    store.change_people(whom, change)?;
    Ok(())
}

/// Whether one of `people` other than `person` holds `device_id`.
fn is_anothers(people: &[Identity], person: uuid::Uuid, device_id: &str) -> bool {
    people
        .iter()
        .any(|who| who.id != person && who.linked_ids.values().any(|id| id == device_id))
}

/// Record `device_id` on `person`, one of `people`, under its own key, as
/// `kind` and nothing else, and take it off the others: a device has one
/// holder.
fn give(people: &mut [Identity], person: uuid::Uuid, kind: &str, device_id: &str) {
    for who in people {
        let links = who.linked_ids.len();
        who.linked_ids.retain(|_, id| id != device_id);
        if who.id == person {
            who.link_id(device_link_key(kind, device_id), device_id);
        } else if who.linked_ids.len() < links {
            info!(identity_id = %who.id, device_id, "Releasing a device from its earlier holder");
        }
    }
}

/// Link `device_id` to `person`, whom it is refused if it is someone else's.
fn link_new(
    store: &dyn IdentityStore,
    person: uuid::Uuid,
    kind: &str,
    device_id: &str,
) -> eyre::Result<()> {
    change_holders(store, device_id, person, &mut |people| {
        eyre::ensure!(
            people.iter().any(|who| who.id == person),
            "identity {person} not found"
        );
        eyre::ensure!(
            !is_anothers(people, person, device_id),
            "device {device_id} is linked to someone else"
        );
        give(people, person, kind, device_id);
        Ok(true)
    })
}

/// Link `device_id` to `person`, whoever holds it.
#[cfg(test)]
pub(crate) fn link_to_identity(
    store: &dyn IdentityStore,
    person: uuid::Uuid,
    device_id: &str,
    kind: &str,
) -> eyre::Result<()> {
    change_holders(store, device_id, person, &mut |people| {
        eyre::ensure!(people.iter().any(|who| who.id == person), "not found");
        give(people, person, kind, device_id);
        Ok(true)
    })
}

/// A code as a person typed or pasted it: spaces and dashes dropped,
/// upper-cased (codes are drawn from upper-case letters and digits only).
pub(crate) fn normalise_code(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_uppercase()
}

/// The still-pending request behind `code`. An expired code answers
/// [`ApproveError::NotFound`], as an unknown one does.
pub(crate) async fn pending_request(
    pairing: &DevicePairingService,
    code: &str,
) -> Result<DevicePairingRequest, ApproveError> {
    usable(pairing.check_status_async(code.to_string()).await)
}

/// `found`, the request behind a code, while it can be approved.
fn usable(
    found: eyre::Result<Option<DevicePairingRequest>>,
) -> Result<DevicePairingRequest, ApproveError> {
    let req = found
        .map_err(|e| ApproveError::Failed(format!("Reading the pairing code failed: {e}")))?
        .ok_or(ApproveError::NotFound)?;
    match req.status {
        PairingStatus::Pending if req.expires_at < chrono::Utc::now() => {
            Err(ApproveError::NotFound)
        }
        PairingStatus::Pending => Ok(req),
        PairingStatus::Expired => Err(ApproveError::NotFound),
        PairingStatus::Approved | PairingStatus::Rejected => Err(ApproveError::AlreadyUsed),
    }
}

/// What an approval did.
pub(crate) struct DeviceApproval {
    pub device: ApprovedDevice,
    /// The device's bearer token. Only the older admin route returns it; every
    /// other path leaves it for the device to collect from the status poll,
    /// and it never goes into an agent's context.
    pub token: String,
    pub device_kind: String,
    /// `(identity_id, how)` where `how` is `id`, `email` or
    /// `auto_provisioned` (from a hint) or `identity` (named by the
    /// approver). `None` means the device is anonymous.
    pub link: Option<(String, &'static str)>,
}

/// Whom an approval gives its device to.
struct Recipient {
    person: uuid::Uuid,
    /// How they were established: see [`DeviceApproval::link`].
    how: &'static str,
    /// Whether they may be given someone else's device.
    may_take: bool,
}

impl Recipient {
    /// Whether they, one of `people`, can be given `device_id`, which others
    /// of `people` may hold.
    fn can_take(&self, people: &[Identity], device_id: &str) -> Result<(), ApproveError> {
        let who = people
            .iter()
            .find(|who| who.id == self.person)
            .ok_or_else(|| ApproveError::Identity(format!("No account has id {}.", self.person)))?;
        if who.status == IdentityStatus::Suspended {
            return Err(ApproveError::Identity(
                "This account is suspended, so no device can be connected to it.".to_string(),
            ));
        }
        if !self.may_take && is_anothers(people, self.person, device_id) {
            return Err(ApproveError::Identity(
                "This device is already connected to another account. Ask an admin to move it."
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Who approves a device, and by which way.
pub(crate) struct Approver {
    /// How the request notes them.
    pub name: String,
    /// For the audit trail: the way, and the person, if one is known.
    pub via: &'static str,
    pub person: Option<String>,
}

/// [`approve`] on a thread it may block, with its outcome recorded. Once
/// begun it is done whole, even when its caller is gone.
pub(crate) async fn approve_and_link(
    pairing: &DevicePairingService,
    identity_store: Option<Arc<dyn IdentityStore>>,
    code: &str,
    approver: Approver,
    choice: LinkChoice,
) -> Result<DeviceApproval, ApproveError> {
    let (pairing, code) = (pairing.clone(), code.to_string());
    let approving = move || {
        let store = identity_store.as_deref();
        let approved = approve(&pairing, store, &code, &approver.name, choice);
        match &approved {
            Ok(approval) => audit_device_pair(approver.via, approver.person.as_deref(), approval),
            Err(ApproveError::Failed(why)) => {
                warn!(via = approver.via, %why, "Approving a device failed");
            }
            Err(ApproveError::Identity(why)) => {
                info!(via = approver.via, %why, "Approving a device was refused");
            }
            Err(ApproveError::NotFound | ApproveError::AlreadyUsed) => {}
        }
        approved
    };
    heard(tokio::task::spawn_blocking(approving), APPROVER_WAITS).await
}

/// How long whoever approves a device waits to be told: longer than one that
/// succeeds within its own limits takes.
const APPROVER_WAITS: Duration = Duration::from_secs(20);

/// What `approving` comes to, waited for `within` so long. It goes on after.
async fn heard(
    approving: tokio::task::JoinHandle<Result<DeviceApproval, ApproveError>>,
    within: Duration,
) -> Result<DeviceApproval, ApproveError> {
    match tokio::time::timeout(within, approving).await {
        Ok(Ok(approved)) => approved,
        Ok(Err(e)) => {
            warn!(error = %e, "Approving a device ended early");
            Err(ApproveError::Failed(
                "Approving the device failed.".to_string(),
            ))
        }
        Err(_) => {
            warn!("Approving a device goes on without its approver");
            Err(ApproveError::Failed(format!(
                "Approving the device is taking too long. {ASK_AGAIN}"
            )))
        }
    }
}

/// Approve the pending device request `code` and connect the device as
/// `choice` says.
///
/// The request is read first, so its kind (and hint) are known whatever
/// approval does with the row, and an unknown, expired or used code is
/// refused before anything changes. The device is registered while the people
/// it concerns are held ([`register_for`]), and its token is given out once
/// they are saved.
///
/// A hint that matches nobody leaves the device paired and anonymous, as it
/// always has. A device that can't be given to its person whole is revoked
/// again and the approval fails, rather than the person being told it is
/// theirs.
fn approve(
    pairing: &DevicePairingService,
    identity_store: Option<&dyn IdentityStore>,
    code: &str,
    approved_by: &str,
    choice: LinkChoice,
) -> Result<DeviceApproval, ApproveError> {
    let (service, asked) = (pairing.clone(), code.to_string());
    let read = move || service.check_status(&asked);
    let pending = usable(answered(answers_by(), read, drop))?;
    let to = match (choice, &pending.identity_hint, identity_store) {
        (LinkChoice::Identity { id, by_admin }, _, _) => Some(Recipient {
            person: id,
            how: "identity",
            may_take: by_admin,
        }),
        (LinkChoice::FromHint, Some(hint), Some(store)) => hinted(store, hint)?,
        (LinkChoice::FromHint, _, _) => None,
    };
    let approved = approve_for(pairing, identity_store, &pending, approved_by, to.as_ref());
    let made = to.filter(|to| approved.is_err() && to.how == PROVISIONED);
    if let (Some(made), Some(store)) = (made, identity_store) {
        if let Err(e) = store.delete_unused(made.person) {
            warn!(identity_id = %made.person, error = %e, "Removing an unused account failed");
        }
    }
    approved
}

/// Approve `pending`, and give its device to `to`.
fn approve_for(
    pairing: &DevicePairingService,
    identity_store: Option<&dyn IdentityStore>,
    pending: &DevicePairingRequest,
    approved_by: &str,
    to: Option<&Recipient>,
) -> Result<DeviceApproval, ApproveError> {
    let device_kind = pending
        .device_kind
        .clone()
        .unwrap_or_else(|| DEFAULT_DEVICE_KIND.to_string());
    let registered = match identity_store {
        Some(store) => register_for(pairing, store, pending, approved_by, &device_kind, to)?,
        None if to.is_some() => {
            return Err(ApproveError::Failed(
                "No identity store is configured on this hub.".to_string(),
            ))
        }
        None => {
            let slot = slot_for(pairing, pending)?;
            register(pairing, pending, &slot, approved_by, answers_by(), false)?
        }
    };
    if let Err(e) = pairing.hand_over(&registered) {
        return Err(taken_back(pairing, identity_store, to, &registered, &e));
    }

    let Registered { device, token, .. } = registered;
    if let Some(to) = to {
        info!(
            identity_id = %to.person,
            device_id = %device.id,
            device_kind = %device_kind,
            how = to.how,
            "Connected an approved device to its person"
        );
    }
    Ok(DeviceApproval {
        device,
        token,
        device_kind,
        link: to.map(|to| (to.person.to_string(), to.how)),
    })
}

/// How long the store of devices is waited for while people are held: less
/// than others wait for those people.
const DEVICES_ANSWER_WITHIN: Duration = Duration::from_secs(3);

fn answers_by() -> Instant {
    Instant::now() + DEVICES_ANSWER_WITHIN
}

/// What `ask` answers, waited for `until` then. An answer that comes later is
/// `late`'s.
fn answered<T: Send + 'static>(
    until: Instant,
    ask: impl FnOnce() -> eyre::Result<T> + Send + 'static,
    late: impl FnOnce(T) + Send + 'static,
) -> eyre::Result<T> {
    // Without room for an answer, one is either taken or handed back.
    let (answer, answers) = std::sync::mpsc::sync_channel(0);
    tokio::task::spawn_blocking(move || {
        if let Err(std::sync::mpsc::SendError(Ok(unheard))) = answer.send(ask()) {
            late(unheard);
        }
    });
    answers
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .map_err(|_| eyre::eyre!("the store of devices didn't answer in time"))?
}

/// Register the device `pending` asks for, and make it `to`'s as `kind`,
/// while they and whoever holds it are held. Approvals of one device are made
/// one after the other, so each finds the one before it whole: its device
/// registered, and its person holding it. A refusal leaves the code pending.
fn register_for(
    pairing: &DevicePairingService,
    store: &dyn IdentityStore,
    pending: &DevicePairingRequest,
    approved_by: &str,
    kind: &str,
    to: Option<&Recipient>,
) -> Result<Registered, ApproveError> {
    let person = to.map_or(uuid::Uuid::nil(), |to| to.person);
    loop {
        let device_id = slot_for(pairing, pending)?.device_id;
        let mut done = None;
        let saved = change_holders(store, &device_id, person, &mut |people| {
            let until = answers_by();
            let (service, asked) = (pairing.clone(), pending.clone());
            let (slot, now) = answered(
                until,
                move || {
                    Ok((
                        service.slot_for(&asked)?,
                        service.check_status(&asked.code)?,
                    ))
                },
                drop,
            )?;
            // Another approval may have registered it as another device since.
            if slot.device_id != device_id {
                return Ok(false);
            }
            let registered = usable(Ok(now))
                .and_then(|_| match to {
                    Some(to) => to.can_take(people, &device_id),
                    None if is_anothers(people, person, &device_id) => {
                        Err(ApproveError::Identity(NAME_ITS_PERSON.to_string()))
                    }
                    None => Ok(()),
                })
                .and_then(|()| register(pairing, pending, &slot, approved_by, until, true));
            let is_given = registered.is_ok() && to.is_some();
            if is_given {
                give(people, person, kind, &device_id);
            }
            done = Some(registered);
            Ok(is_given)
        });
        match (done, saved) {
            // It may be saved all the same, when only the answer is lost.
            (Some(Ok(registered)), Err(e)) => {
                return Err(taken_back(pairing, Some(store), to, &registered, &e))
            }
            (Some(registered), _) => return registered,
            (None, Err(e)) => {
                return Err(ApproveError::Failed(format!(
                    "Looking up the device's account failed: {e}"
                )))
            }
            (None, Ok(())) => {}
        }
    }
}

/// Ends what a failed approval says: its code may be spent.
const ASK_AGAIN: &str = "If it doesn't connect, ask the device for a new code.";

/// Refuses an approval that names nobody for a device someone has.
const NAME_ITS_PERSON: &str = "This device is already connected to an account. \
                               Use “Approve into…” to choose whose it is.";

fn slot_for(
    pairing: &DevicePairingService,
    pending: &DevicePairingRequest,
) -> Result<Slot, ApproveError> {
    let (service, asked) = (pairing.clone(), pending.clone());
    answered(answers_by(), move || service.slot_for(&asked), drop)
        .map_err(|e| ApproveError::Failed(format!("Looking up the device failed: {e}")))
}

/// Register the device `pending` asks for in `slot`, by `until`, whether or
/// not the caller `holds` off its other approvals. One that is registered
/// later is taken back.
fn register(
    pairing: &DevicePairingService,
    pending: &DevicePairingRequest,
    slot: &Slot,
    approved_by: &str,
    until: Instant,
    holds: bool,
) -> Result<Registered, ApproveError> {
    let (service, asked, slot) = (pairing.clone(), pending.clone(), slot.clone());
    let approved_by = approved_by.to_string();
    let registering = move || {
        service.register(
            &asked,
            &slot,
            &approved_by,
            || Instant::now() < until,
            holds,
        )
    };
    let service = pairing.clone();
    let late = move |registered: Option<Registered>| {
        if let Some(registered) = registered {
            withdrawn(&service, &registered, &eyre::eyre!("it came too late"));
        }
    };
    match answered(until, registering, late) {
        Ok(Some(registered)) => Ok(registered),
        Ok(None) if pending.expires_at < chrono::Utc::now() => Err(ApproveError::NotFound),
        Ok(None) => Err(ApproveError::AlreadyUsed),
        Err(e) => Err(ApproveError::Failed(format!(
            "Approving the pairing code failed: {e}. {ASK_AGAIN}"
        ))),
    }
}

/// Take back `registered`, an approval that `why` ended.
fn withdrawn(
    pairing: &DevicePairingService,
    registered: &Registered,
    why: &eyre::Report,
) -> ApproveError {
    let device_id = &registered.device.id;
    warn!(%device_id, error = %why, "Connecting an approved device failed; revoking it");
    if let Err(e) = pairing.withdraw(registered) {
        warn!(%device_id, error = %e, "Revoking the unconnected device failed");
    }
    ApproveError::Failed(format!(
        "The device couldn't be connected to the account: {why}. {ASK_AGAIN}"
    ))
}

/// [`withdrawn`], and off `to`, who may have it by now.
fn taken_back(
    pairing: &DevicePairingService,
    store: Option<&dyn IdentityStore>,
    to: Option<&Recipient>,
    registered: &Registered,
    why: &eyre::Report,
) -> ApproveError {
    let failed = withdrawn(pairing, registered, why);
    if let (Some(store), Some(to)) = (store, to) {
        unlink_revoked(pairing, store, to.person, &registered.device.id);
    }
    failed
}

/// Take `device_id` off `person` if it is revoked: by now it may be paired
/// again.
fn unlink_revoked(
    pairing: &DevicePairingService,
    store: &dyn IdentityStore,
    person: uuid::Uuid,
    device_id: &str,
) {
    let unlinked = change_holders(store, device_id, person, &mut |people| {
        let (service, id) = (pairing.clone(), device_id.to_string());
        let device = answered(answers_by(), move || service.device(&id), drop)?;
        if device.is_none_or(|device| !device.revoked) {
            return Ok(false);
        }
        for who in people.iter_mut().filter(|who| who.id == person) {
            who.linked_ids.retain(|_, id| id != device_id);
        }
        Ok(true)
    });
    if let Err(e) = unlinked {
        warn!(%device_id, error = %e, "Unlinking a revoked device failed");
    }
}

/// How an account made for a hint was found ([`hinted_person`]).
const PROVISIONED: &str = "auto_provisioned";

/// Whom `hint` gives a device to: no one when it names nobody.
fn hinted(store: &dyn IdentityStore, hint: &str) -> Result<Option<Recipient>, ApproveError> {
    let found = hinted_person(store, hint).map_err(|e| {
        ApproveError::Failed(format!("Looking up whom the device named failed: {e}"))
    })?;
    if found.is_none() {
        warn!(%hint, "Pairing hint did not match any identity; the device stays unlinked");
    }
    Ok(found.map(|(person, how)| Recipient {
        person,
        how,
        may_take: true,
    }))
}

/// Resolve `hint` to the identity a device is linked to. Mirrors the
/// auto-match flow already used by Slack
/// ([`crate::slack_manager::resolve_slack_identity`]) and Keycloak
/// ([`crate::oidc`]).
///
/// Resolution order:
///  1. `hint` parses as a UUID → look up by `Identity.id`.
///  2. `hint` looks like an email → look up by email; if missing,
///     auto-provision a new identity (status=AutoProvisioned) under the
///     provisioning source `IosAuto`. This matches Slack's behaviour:
///     trust the email at the auth boundary, create the row.
///
/// Returns `Ok(Some((identity_id, kind)))` on success where `kind` is
/// `"id"` / `"email"` / `"auto_provisioned"`. `Ok(None)` means the hint
/// did not resolve and no identity was created (e.g. a malformed hint).
pub(crate) fn hinted_person(
    store: &dyn IdentityStore,
    hint: &str,
) -> eyre::Result<Option<(uuid::Uuid, &'static str)>> {
    let not_suspended = |who: &Identity| who.status != IdentityStatus::Suspended;
    if let Ok(uuid) = uuid::Uuid::parse_str(hint) {
        let found = store.get_by_id(uuid)?.filter(not_suspended);
        return Ok(found.map(|who| (who.id, "id")));
    }
    if !hint.contains('@') {
        return Ok(None);
    }
    if let Some(existing) = store.get_by_email(hint)? {
        return Ok(not_suspended(&existing).then_some((existing.id, "email")));
    }

    let identity = Identity::new(hint, IdentityRole::Member)
        .with_email(hint)
        .with_status(IdentityStatus::AutoProvisioned)
        .with_provisioning_source(ProvisioningSource::IosAuto);
    if let Err(e) = store.create(&identity) {
        // Another device's approval may have made the account meanwhile: an
        // email is one account's, so this one goes on it.
        if store.get_by_email(hint)?.is_none() {
            return Err(e);
        }
        return hinted_person(store, hint);
    }
    info!(identity_id = %identity.id, email = hint, "Auto-provisioned identity for device pairing by email");
    Ok(Some((identity.id, PROVISIONED)))
}

/// Resolve an identity an admin named (a UUID or an email) to an existing,
/// non-suspended identity. Unlike a pairing hint this never provisions: a
/// typo must not create an account.
pub(crate) fn resolve_named_identity(
    store: &dyn IdentityStore,
    named: &str,
) -> Result<Identity, String> {
    let named = named.trim();
    let found = if let Ok(uuid) = uuid::Uuid::parse_str(named) {
        store.get_by_id(uuid)
    } else if named.contains('@') {
        store.get_by_email(&named.to_ascii_lowercase())
    } else {
        return Err(format!(
            "'{named}' is neither an identity UUID nor an email address"
        ));
    };
    let identity = found
        .map_err(|e| format!("looking up '{named}' failed: {e}"))?
        .ok_or_else(|| format!("no identity matches '{named}'"))?;
    if identity.status == IdentityStatus::Suspended {
        return Err(format!(
            "identity {} is suspended; a device cannot be connected to it",
            identity.id
        ));
    }
    Ok(identity)
}

/// The account a device was connected to, as a person or a device is shown
/// it: no role, no linked ids.
pub(crate) fn identity_summary(identity: &Identity) -> serde_json::Value {
    serde_json::json!({
        "id": identity.id.to_string(),
        "display_name": identity.display_name,
        "email": identity.email,
    })
}

/// Record an approval on the access audit trail and the `audit.device_pair`
/// log target: who approved, how, which device, into whose account.
fn audit_device_pair(via: &str, approver: Option<&str>, approval: &DeviceApproval) {
    let owner = approval.link.as_ref().map(|(id, _)| id.as_str());
    let resource = format!("device:{}", approval.device.id);
    workforce_memory::access_audit::emit(workforce_memory::access_audit::AccessAuditEvent::new(
        workforce_memory::access_audit::AuditOperation::DevicePair,
        workforce_memory::access_audit::AuditDecision::Allow,
        approver,
        owner,
        Some(&resource),
    ));
    info!(
        target: "audit.device_pair",
        via = via,
        approver = approver.unwrap_or("gateway-token"),
        device_id = %approval.device.id,
        device_name = %approval.device.device_name,
        device_kind = %approval.device_kind,
        identity_id = owner.unwrap_or("-"),
        "Device pairing approved"
    );
}

/// What [`link_existing_device`] did.
#[derive(Debug)]
pub(crate) struct ExistingLink {
    pub identity: Identity,
    pub device_kind: String,
    /// The device was already linked to this person.
    pub already_linked: bool,
}

/// Link an already-approved device to an existing identity under
/// `device_kind`. Refuses an unknown or revoked device, a kind nothing looks
/// up, a device already linked to someone else — moving a device off a
/// person is a deliberate act, not a side effect of linking it elsewhere —
/// and one its person already holds as another kind: what a device is, is
/// settled when it pairs.
pub(crate) async fn link_existing_device(
    pairing: &DevicePairingService,
    store: &dyn IdentityStore,
    device_id: &str,
    identity: &str,
    device_kind: &str,
) -> Result<ExistingLink, String> {
    let kind = workforce_pairing::types::normalise_device_kind(device_kind)
        .filter(|k| DEVICE_KINDS.contains(&k.as_str()))
        .ok_or_else(|| {
            format!(
                "device_kind '{device_kind}' is not one of {}",
                DEVICE_KINDS.join(", ")
            )
        })?;

    let devices = pairing
        .list_devices_async()
        .await
        .map_err(|e| format!("listing devices failed: {e}"))?;
    let device = devices
        .iter()
        .find(|d| d.id == device_id)
        .ok_or_else(|| format!("no approved device has id '{device_id}'"))?;
    if device.revoked {
        return Err(format!("device '{device_id}' is revoked"));
    }

    let target = resolve_named_identity(store, identity)?;
    let target_id = target.id.to_string();

    if let Some(owner) = identity_for_device(store, device_id) {
        if owner != target_id {
            return Err(format!(
                "device '{device_id}' is already linked to identity {owner}; \
                 unlink it there before linking it to {target_id}"
            ));
        }
        if !held_as(&target, &kind, device_id) {
            return Err(format!(
                "device '{device_id}' is already linked to identity {owner} as another kind \
                 of device; pair it again to connect it as {kind}"
            ));
        }
        if target
            .linked_ids
            .get(&device_link_key(&kind, device_id))
            .map(String::as_str)
            == Some(device_id)
        {
            return Ok(ExistingLink {
                identity: target,
                device_kind: kind,
                already_linked: true,
            });
        }
    }

    link_new(store, target.id, &kind, device_id)
        .map_err(|e| format!("saving the link failed: {e}"))?;
    info!(
        identity_id = %target_id,
        device_id = device_id,
        device_kind = %kind,
        "Linked an approved device to an identity"
    );
    Ok(ExistingLink {
        identity: target,
        device_kind: kind,
        already_linked: false,
    })
}

#[cfg(test)]
mod desktop_tests {
    use super::*;
    use workforce_identity::sqlite::SqliteIdentityStore;

    /// An older Desk linked under the `desk` alias, or the legacy single
    /// slot, is a desktop device too; a phone isn't.
    #[test]
    fn a_desktop_is_known_under_every_key_it_was_linked_by() {
        let store = SqliteIdentityStore::in_memory().unwrap();
        for (key, desktop) in [
            ("desktop_device:d1".to_string(), true),
            ("desk:d1".to_string(), true),
            ("desk".to_string(), true),
            ("desktop_device".to_string(), true),
            ("ios_device:d1".to_string(), false),
        ] {
            let mut who = Identity::new("Sam", IdentityRole::Member);
            who.link_id(key.clone(), "d1");
            store.create(&who).unwrap();
            assert_eq!(is_desktop_device(&store, "d1"), desktop, "{key}");
            store.delete(who.id).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meanwhile::{self, Hub, Hubs, Meanwhile};
    use workforce_identity::sqlite::SqliteIdentityStore;
    use workforce_pairing::{PairingConfig, PairingStore, SqlitePairingStore};

    fn pairing_with_ttl(code_ttl_secs: u64) -> DevicePairingService {
        pairing_in(
            Arc::new(SqlitePairingStore::in_memory().unwrap()),
            code_ttl_secs,
        )
    }

    fn pairing_in(devices: Arc<dyn PairingStore>, code_ttl_secs: u64) -> DevicePairingService {
        DevicePairingService::new(
            devices,
            PairingConfig {
                device_pairing_enabled: true,
                code_ttl_secs,
                ..Default::default()
            },
        )
    }

    fn pairing() -> DevicePairingService {
        pairing_with_ttl(900)
    }

    /// [`approve`], as each case has one approval on a hub's own stores.
    async fn approve_and_link(
        pairing: &DevicePairingService,
        people: Option<&dyn IdentityStore>,
        code: &str,
        approved_by: &str,
        choice: LinkChoice,
    ) -> Result<DeviceApproval, ApproveError> {
        approve(pairing, people, code, approved_by, choice)
    }

    async fn request(
        pairing: &DevicePairingService,
        hint: Option<&str>,
        kind: Option<&str>,
        client_id: Option<&str>,
    ) -> String {
        pairing
            .initiate_async(workforce_pairing::DeviceAsk {
                device_name: "Test device".to_string(),
                scopes: vec!["chat".to_string()],
                client_id: client_id.map(str::to_string),
                identity_hint: hint.map(str::to_string),
                device_kind: kind.map(str::to_string),
                ..Default::default()
            })
            .await
            .unwrap()
            .code
    }

    async fn pending(
        pairing: &DevicePairingService,
        hint: Option<&str>,
        kind: Option<&str>,
    ) -> String {
        request(pairing, hint, kind, None).await
    }

    fn person(store: &dyn IdentityStore, email: &str) -> Identity {
        let identity = Identity::new(email, IdentityRole::Member).with_email(email);
        store.create(&identity).unwrap();
        identity
    }

    /// A store in which another device's approval makes the account just after
    /// this one has looked for it.
    struct MadeMeanwhile {
        inner: SqliteIdentityStore,
        looked: std::sync::atomic::AtomicBool,
    }

    impl IdentityStore for MadeMeanwhile {
        fn create(&self, identity: &Identity) -> eyre::Result<()> {
            self.inner.create(identity)
        }
        fn get_by_id(&self, id: uuid::Uuid) -> eyre::Result<Option<Identity>> {
            self.inner.get_by_id(id)
        }
        fn get_by_email(&self, email: &str) -> eyre::Result<Option<Identity>> {
            let found = self.inner.get_by_email(email)?;
            if !self.looked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let (person, _) = hinted_person(&self.inner, email)?.expect("made");
                link_to_identity(&self.inner, person, "first", "desktop_device")?;
            }
            Ok(found)
        }
        fn get_by_linked_id(&self, platform: &str, id: &str) -> eyre::Result<Option<Identity>> {
            self.inner.get_by_linked_id(platform, id)
        }
        fn change_people(
            &self,
            whom: Whom<'_>,
            change: workforce_identity::store::PeopleChange<'_>,
        ) -> eyre::Result<Vec<Identity>> {
            self.inner.change_people(whom, change)
        }
        fn delete(&self, id: uuid::Uuid) -> eyre::Result<()> {
            self.inner.delete(id)
        }
        fn list(
            &self,
            filter: &workforce_identity::store::IdentityFilter,
        ) -> eyre::Result<Vec<Identity>> {
            self.inner.list(filter)
        }
        fn count_filtered(
            &self,
            filter: &workforce_identity::store::IdentityFilter,
        ) -> eyre::Result<usize> {
            self.inner.count_filtered(filter)
        }
    }

    #[test]
    fn two_first_devices_of_one_email_are_one_persons() {
        let store = MadeMeanwhile {
            inner: SqliteIdentityStore::in_memory().unwrap(),
            looked: Default::default(),
        };
        let (id, _) = hinted_person(&store, "sam@example.com")
            .unwrap()
            .expect("found");
        link_to_identity(&store, id, "second", "ios_device").unwrap();

        let sam = store.inner.get_by_id(id).unwrap().unwrap();
        for (kind, device) in [("desktop_device", "first"), ("ios_device", "second")] {
            let key = device_link_key(kind, device);
            assert_eq!(
                sam.linked_ids.get(&key).map(String::as_str),
                Some(device),
                "{:?}",
                sam.linked_ids
            );
        }
    }

    #[test]
    fn many_devices_of_one_person() {
        let store = SqliteIdentityStore::in_memory().unwrap();
        let sam = person(&store, "sam@example.com");
        let devices: Vec<_> = (0..24).map(|n| format!("d{n}")).collect();
        std::thread::scope(|scope| {
            for device in &devices {
                let store = &store;
                scope.spawn(move || link_to_identity(store, sam.id, device, "ios_device").unwrap());
            }
        });
        let linked = store.get_by_id(sam.id).unwrap().unwrap().linked_ids;
        for device in &devices {
            let key = device_link_key("ios_device", device);
            assert_eq!(linked.get(&key), Some(device), "{linked:?}");
        }
    }

    async fn linking_one_device_to_many(hubs: Hubs) {
        let store = hubs[0].people.as_ref();
        let people: Vec<_> = (0..8)
            .map(|n| person(store, &format!("p{n}@example.com")))
            .collect();
        for _ in 0..8 {
            let linking: Vec<_> = people
                .iter()
                .enumerate()
                .map(|(n, who)| {
                    let (store, id) = (Arc::clone(&hubs[n % 2].people), who.id);
                    tokio::task::spawn_blocking(move || {
                        link_to_identity(store.as_ref(), id, "d", "ios_device")
                    })
                })
                .collect();
            for linked in linking {
                linked.await.unwrap().unwrap();
            }
            let holds = |who: &&Identity| holds(store, who, "ios_device", "d");
            assert_eq!(people.iter().filter(holds).count(), 1);
        }
        let refused = |who: &&Identity| link_new(store, who.id, "ios_device", "d").is_err();
        assert_eq!(people.iter().filter(refused).count(), 7);
    }

    /// Another hub links the device to Alex just before this one links it to
    /// Sam.
    async fn linking_one_device_after_another([here, there]: Hubs) {
        let [sam, alex] = ["sam@example.com", "alex@example.com"]
            .map(|email| person(here.people.as_ref(), email));
        let store = Meanwhile::new(Arc::clone(&here.people), move |_| {
            link_to_identity(there.people.as_ref(), alex.id, "d", "ios_device").unwrap();
        });
        link_to_identity(&store, sam.id, "d", "ios_device").unwrap();
        let holds = |who| holds(&store, who, "ios_device", "d");
        assert_eq!([holds(&sam), holds(&alex)], [true, false]);
    }

    /// Whom the token a device collects with `code` signs in: none when it
    /// gets none, or one that signs in nothing.
    async fn collected(
        pairing: &DevicePairingService,
        people: &dyn IdentityStore,
        code: &str,
    ) -> Option<String> {
        let asked = pairing.check_status_async(code.to_string()).await;
        let id = asked.unwrap().unwrap().id;
        let token = pairing.take_pending_token_async(id).await.unwrap()?;
        let device = pairing.validate_token_async(token).await.unwrap()?;
        Some(identity_for_device(people, &device.id).unwrap_or_default())
    }

    /// When Alex's code is approved: before Sam's is, or while it is.
    #[derive(Clone, Copy, PartialEq)]
    enum Alexs {
        First,
        During,
    }

    /// Two codes of one device: Sam approves one on one hub, and Alex, who
    /// may be an admin, the other on the other. The device `is_known` when it
    /// was paired before, to nobody.
    async fn approving_two_codes(
        [here, there]: Hubs,
        is_known: bool,
        alexs: Alexs,
        is_admin: bool,
    ) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let [sam, alex] =
            ["sam@example.com", "alex@example.com"].map(|email| person(store.as_ref(), email));
        let code = async || request(&pairing, None, None, Some("client-1")).await;
        if is_known {
            let known = code().await;
            let hint = LinkChoice::FromHint;
            approve_and_link(&pairing, Some(store.as_ref()), &known, "admin", hint)
                .await
                .unwrap();
        }
        let codes = [code().await, code().await];

        let (hub, alexs_code) = (tokio::runtime::Handle::current(), codes[1].clone());
        let choice = LinkChoice::Identity {
            id: alex.id,
            by_admin: is_admin,
        };
        let Hub {
            people, devices, ..
        } = there;
        let approving = move || {
            let pairing = pairing_in(devices, 900);
            let people = Some(people.as_ref());
            hub.block_on(approve_and_link(
                &pairing,
                people,
                &alexs_code,
                "alex",
                choice,
            ))
            .err()
        };
        let (started, alexs_approval) = std::sync::mpsc::channel();
        // Alex's goes on beside Sam's when it isn't done within `most`.
        let begin = move |most: Duration| {
            let approval = std::thread::spawn(approving);
            let since = Instant::now();
            tokio::task::block_in_place(|| {
                while !approval.is_finished() && since.elapsed() < most {
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            started.send(approval).unwrap();
        };
        let meanwhile = match alexs {
            Alexs::First => Meanwhile::new(Arc::clone(&store), move |_| {
                begin(Duration::from_secs(60));
            }),
            Alexs::During => Meanwhile::during(Arc::clone(&store), move || {
                begin(Duration::from_secs(2));
                Ok(())
            }),
        };

        let choice = signed_in(sam.id);
        let sams = approve_and_link(&pairing, Some(&meanwhile), &codes[0], "sam", choice)
            .await
            .err();
        let alexs_approval = alexs_approval.recv().unwrap();
        let theirs = tokio::task::spawn_blocking(|| alexs_approval.join().unwrap());
        let refused = [sams, theirs.await.unwrap()];

        let is_alexs = is_admin || alexs == Alexs::First;
        let expected = [alexs == Alexs::First, alexs == Alexs::During && !is_admin];
        for (code, (refused, is_expected)) in codes.iter().zip(refused.iter().zip(expected)) {
            let is_refused = matches!(refused, Some(ApproveError::Identity(_)));
            assert_eq!(is_refused, is_expected, "refused: {refused:?}");
            assert_eq!(pending_request(&pairing, code).await.is_ok(), is_expected);
        }
        let signed_in = [
            collected(&pairing, store.as_ref(), &codes[0]).await,
            collected(&pairing, store.as_ref(), &codes[1]).await,
        ];
        let expected = match is_alexs {
            true => [None, Some(alex.id.to_string())],
            false => [Some(sam.id.to_string()), None],
        };
        assert_eq!(signed_in, expected, "signed in");
        let holders = [&sam, &alex].map(|who| store.get_by_id(who.id).unwrap().unwrap());
        assert_eq!(
            holders.map(|who| who.linked_ids.len()),
            [usize::from(!is_alexs), usize::from(is_alexs)]
        );
    }

    /// A device of Sam's an admin moves to Alex, who can't be saved.
    async fn approving_unsaved([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let [sam, alex] =
            ["sam@example.com", "alex@example.com"].map(|email| person(store.as_ref(), email));
        let code = async || request(&pairing, None, None, Some("client-1")).await;
        let first = code().await;
        approve_and_link(
            &pairing,
            Some(store.as_ref()),
            &first,
            "sam",
            signed_in(sam.id),
        )
        .await
        .unwrap();

        let again = code().await;
        let unsaved = Meanwhile::during(Arc::clone(&store), || eyre::bail!("no"));
        let to_alex = LinkChoice::Identity {
            id: alex.id,
            by_admin: true,
        };
        let failed = approve_and_link(&pairing, Some(&unsaved), &again, "admin", to_alex)
            .await
            .err();
        assert!(matches!(failed, Some(ApproveError::Failed(_))));
        for code in [&first, &again] {
            assert_eq!(collected(&pairing, store.as_ref(), code).await, None);
        }
        assert!(pairing.list_devices().unwrap().iter().all(|d| d.revoked));
        let alex = store.get_by_id(alex.id).unwrap().unwrap();
        assert!(alex.linked_ids.is_empty());

        let named = request(&pairing, Some("new@example.com"), None, None).await;
        let unsaved = Meanwhile::during(Arc::clone(&store), || eyre::bail!("no"));
        let hint = LinkChoice::FromHint;
        let failed = approve_and_link(&pairing, Some(&unsaved), &named, "admin", hint).await;
        assert!(matches!(failed.err(), Some(ApproveError::Failed(_))));
        let made = store.get_by_email("new@example.com").unwrap();
        assert!(made.is_none(), "an account for nothing");
    }

    /// Every device: its id, the hash of its token, and whether it is revoked.
    fn devices(pairing: &DevicePairingService) -> Vec<(String, String, bool)> {
        let devices = pairing.list_devices().unwrap().into_iter();
        devices
            .map(|device| (device.id, device.token_hash, device.revoked))
            .collect()
    }

    /// The store of devices takes no writes for a while, as an admin moves
    /// Sam's device to Alex.
    async fn approving_unanswered([here, there]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let [sam, alex] =
            ["sam@example.com", "alex@example.com"].map(|email| person(store.as_ref(), email));
        let code = async || request(&pairing, None, None, Some("client-1")).await;
        let (first, again) = (code().await, code().await);
        let choice = signed_in(sam.id);
        approve_and_link(&pairing, Some(store.as_ref()), &first, "sam", choice)
            .await
            .unwrap();
        let before = devices(&pairing);

        let approving = |code: &str| {
            let (pairing, people, code) = (pairing.clone(), Arc::clone(&store), code.to_string());
            let to_alex = LinkChoice::Identity {
                id: alex.id,
                by_admin: true,
            };
            tokio::task::spawn_blocking(move || {
                approve(&pairing, Some(people.as_ref()), &code, "admin", to_alex).err()
            })
        };
        here.raw.hold_requests();
        let unanswered = approving(&again);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let people = there.people;
        let another = tokio::task::spawn_blocking(move || {
            link_to_identity(people.as_ref(), sam.id, "d", "ios_device")
        });
        let another = another.await.unwrap();
        here.raw.let_go();
        let failed = unanswered.await.unwrap();
        assert!(another.is_ok(), "another change: {another:?}");
        let Some(ApproveError::Failed(why)) = failed else {
            panic!("{failed:?}");
        };
        assert!(why.ends_with(ASK_AGAIN), "{why}");
        assert_eq!(devices(&pairing), before);

        assert_eq!(approving(&again).await.unwrap(), None);
        let signed_in = collected(&pairing, store.as_ref(), &again).await;
        assert_eq!(signed_in, Some(alex.id.to_string()));
    }

    /// The store of devices can't even be read for a while.
    async fn approving_unread([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        let code = request(&pairing, None, None, None).await;
        let approving = || {
            let (pairing, people, code) = (pairing.clone(), Arc::clone(&store), code.clone());
            tokio::task::spawn_blocking(move || {
                approve(
                    &pairing,
                    Some(people.as_ref()),
                    &code,
                    "sam",
                    signed_in(sam.id),
                )
                .err()
            })
        };
        here.raw.hold_all();
        let failed = tokio::time::timeout(Duration::from_secs(20), approving()).await;
        here.raw.let_go();
        let failed = failed.expect("it still waits").unwrap();
        let Some(ApproveError::Failed(why)) = failed else {
            panic!("{failed:?}");
        };
        assert!(why.contains("didn't answer in time"), "{why}");
        assert_eq!(approving().await.unwrap(), None);
    }

    /// Whom a device is given to is saved, and the answer that they are lost.
    async fn approving_unheard([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        for (hint, choice) in [
            (None, signed_in(sam.id)),
            (Some("new@example.com"), LinkChoice::FromHint),
        ] {
            let code = request(&pairing, hint, None, None).await;
            let unheard = Meanwhile::unheard(Arc::clone(&store));
            let failed = approve_and_link(&pairing, Some(&unheard), &code, "a", choice).await;
            assert!(matches!(failed.err(), Some(ApproveError::Failed(_))));
        }
        let devices = devices(&pairing);
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().all(|(_, _, is_revoked)| *is_revoked));
        let sam = store.get_by_id(sam.id).unwrap().unwrap();
        assert!(sam.linked_ids.is_empty(), "linked to a revoked device");
        let made = store.get_by_email("new@example.com").unwrap();
        assert!(made.is_none(), "an account for nothing");
    }

    /// The store of devices keeps no token to collect.
    async fn approving_without_a_token([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        here.raw.keep_no_token();
        for (hint, choice) in [
            (None, signed_in(sam.id)),
            (Some("new@example.com"), LinkChoice::FromHint),
        ] {
            let code = request(&pairing, hint, None, None).await;
            let failed = approve_and_link(&pairing, Some(store.as_ref()), &code, "a", choice).await;
            assert!(matches!(failed.err(), Some(ApproveError::Failed(_))));
            assert_eq!(collected(&pairing, store.as_ref(), &code).await, None);
        }
        let devices = devices(&pairing);
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().all(|(_, _, is_revoked)| *is_revoked));
        let sam = store.get_by_id(sam.id).unwrap().unwrap();
        assert!(sam.linked_ids.is_empty(), "linked to a revoked device");
        let made = store.get_by_email("new@example.com").unwrap();
        assert!(made.is_none(), "an account for nothing");
    }

    /// An approval that names nobody, of a device Sam has.
    async fn approving_for_nobody([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        let code = async |hint| request(&pairing, hint, None, Some("client-1")).await;
        let (first, choice) = (code(None).await, signed_in(sam.id));
        approve_and_link(&pairing, Some(store.as_ref()), &first, "sam", choice)
            .await
            .unwrap();
        for hint in [None, Some("nobody")] {
            let before = devices(&pairing);
            let again = code(hint).await;
            let choice = LinkChoice::FromHint;
            let refused =
                approve_and_link(&pairing, Some(store.as_ref()), &again, "admin", choice).await;
            assert_eq!(
                refused.err(),
                Some(ApproveError::Identity(NAME_ITS_PERSON.to_string()))
            );
            assert_eq!(devices(&pairing), before);
            let choice = signed_in(sam.id);
            let named = approve_and_link(&pairing, Some(store.as_ref()), &again, "sam", choice);
            assert!(named.await.is_ok(), "the code stays good");
            assert_eq!(devices(&pairing).len(), 1);
            let again = code(Some("sam@example.com")).await;
            let choice = LinkChoice::FromHint;
            let hinted = approve_and_link(&pairing, Some(store.as_ref()), &again, "admin", choice);
            assert!(hinted.await.is_ok());
        }
    }

    /// A device registered after its approval was given up.
    #[cfg(feature = "postgres")]
    async fn approving_late([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        let code = request(&pairing, None, None, None).await;
        here.raw.hold_devices();
        let choice = signed_in(sam.id);
        let failed = approve_and_link(&pairing, Some(store.as_ref()), &code, "sam", choice).await;
        assert!(matches!(failed.err(), Some(ApproveError::Failed(_))));
        here.raw.let_go();
        let since = Instant::now();
        while !matches!(devices(&pairing)[..], [(_, _, true)]) {
            let devices = devices(&pairing);
            assert!(since.elapsed().as_secs() < 20, "it stays: {devices:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(collected(&pairing, store.as_ref(), &code).await, None);
        let sam = store.get_by_id(sam.id).unwrap().unwrap();
        assert!(sam.linked_ids.is_empty());
    }

    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_registered_late_in_postgres() {
        meanwhile::with_postgres(approving_late).await;
    }

    #[tokio::test]
    async fn an_answer_that_comes_late() {
        let (late, lates) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let until = Instant::now() + Duration::from_millis(20);
        let ask = move || {
            let _ = gone.recv();
            Ok(7)
        };
        let answer = answered(until, ask, move |it| late.send(it).unwrap());
        assert!(answer.is_err());
        drop(go);
        assert_eq!(lates.recv_timeout(Duration::from_secs(20)).unwrap(), 7);
        assert_eq!(answered(answers_by(), || Ok(7), drop).unwrap(), 7);
    }

    /// Whoever asked for an approval goes while it is under way.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_nobody_waits_for() {
        let store: Arc<dyn IdentityStore> = Arc::new(SqliteIdentityStore::in_memory().unwrap());
        let pairing = pairing();
        let sam = person(store.as_ref(), "sam@example.com");
        let code = pending(&pairing, None, None).await;
        let (begin, begun) = tokio::sync::oneshot::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let people = Meanwhile::during(Arc::clone(&store), move || {
            begin.send(()).unwrap();
            let _ = gone.recv();
            Ok(())
        });
        let approving = {
            let (pairing, code) = (pairing.clone(), code.clone());
            let approver = Approver {
                name: "sam".to_string(),
                via: "self",
                person: None,
            };
            tokio::spawn(async move {
                let people: Arc<dyn IdentityStore> = Arc::new(people);
                super::approve_and_link(&pairing, Some(people), &code, approver, signed_in(sam.id))
                    .await
                    .is_ok()
            })
        };
        begun.await.unwrap();
        approving.abort();
        assert!(approving.await.unwrap_err().is_cancelled());
        drop(go);
        let signed_in = collected_once_kept(&pairing, store.as_ref(), &code).await;
        assert_eq!(signed_in, Some(sam.id.to_string()));
    }

    /// [`collected`], once there is a token to collect.
    async fn collected_once_kept(
        pairing: &DevicePairingService,
        people: &dyn IdentityStore,
        code: &str,
    ) -> Option<String> {
        let since = Instant::now();
        loop {
            let asked = pairing.check_status(code).unwrap().unwrap();
            if asked.collectable_token(chrono::Utc::now()).is_some() {
                return collected(pairing, people, code).await;
            }
            assert!(since.elapsed().as_secs() < 20, "it wasn't done");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The store of devices takes no writes for a while, once Sam has his: his
    /// approver is told so, and it is done after all.
    async fn approving_slowly([here, _]: Hubs) {
        let store = here.people;
        let pairing = pairing_in(here.devices, 900);
        let sam = person(store.as_ref(), "sam@example.com");
        let code = request(&pairing, None, None, None).await;
        let (begin, begun) = tokio::sync::oneshot::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let people = Meanwhile::during(Arc::clone(&store), move || {
            begin.send(()).unwrap();
            let _ = gone.recv();
            Ok(())
        });
        let approving = {
            let (pairing, code) = (pairing.clone(), code.clone());
            let choice = signed_in(sam.id);
            tokio::task::spawn_blocking(move || {
                approve(&pairing, Some(&people), &code, "sam", choice)
            })
        };
        begun.await.unwrap();
        here.raw.hold_requests();
        drop(go);
        let told = heard(approving, Duration::from_millis(200));
        let told = tokio::time::timeout(Duration::from_secs(20), told).await;
        here.raw.let_go();
        let Some(ApproveError::Failed(why)) = told.expect("it still waits").err() else {
            panic!("it was approved");
        };
        assert!(why.contains("taking too long"), "{why}");
        let signed_in = collected_once_kept(&pairing, store.as_ref(), &code).await;
        assert_eq!(signed_in, Some(sam.id.to_string()));
    }

    #[tokio::test]
    async fn a_hint_that_cannot_be_looked_up() {
        let store: Arc<dyn IdentityStore> = Arc::new(SqliteIdentityStore::in_memory().unwrap());
        let sam = person(store.as_ref(), "sam@example.com");
        let pairing = pairing();
        let unread = crate::boss_links::tests::Flaky {
            inner: Arc::clone(&store),
            fail: Arc::default(),
            fails_by_id: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
        };
        let code = pending(&pairing, Some(&sam.id.to_string()), None).await;
        let approve = async || {
            let choice = LinkChoice::FromHint;
            approve_and_link(&pairing, Some(&unread), &code, "admin", choice).await
        };
        assert!(matches!(
            approve().await.err(),
            Some(ApproveError::Failed(_))
        ));
        assert!(devices(&pairing).is_empty());
        let link = approve().await.unwrap().link;
        assert_eq!(link, Some((sam.id.to_string(), "id")));
    }

    /// Each case with two hubs on one store of either kind.
    macro_rules! on_two_hubs {
        ($($name:ident, $in_postgres:ident: $case:expr;)*) => {$(
            #[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                meanwhile::with_sqlite($case).await;
            }

            #[cfg(feature = "postgres")]
            #[tokio::test(flavor = "multi_thread")]
            async fn $in_postgres() {
                meanwhile::with_postgres($case).await;
            }
        )*};
    }

    on_two_hubs! {
        one_device_linked_to_many_people, one_device_linked_to_many_people_in_postgres:
            linking_one_device_to_many;
        one_device_linked_after_another, one_device_linked_after_another_in_postgres:
            linking_one_device_after_another;
        two_codes_of_a_new_device, two_codes_of_a_new_device_in_postgres:
            |hubs| approving_two_codes(hubs, false, Alexs::First, false);
        two_codes_of_a_new_device_at_once, two_codes_of_a_new_device_at_once_in_postgres:
            |hubs| approving_two_codes(hubs, false, Alexs::During, false);
        two_codes_of_a_known_device, two_codes_of_a_known_device_in_postgres:
            |hubs| approving_two_codes(hubs, true, Alexs::First, false);
        two_codes_of_a_known_device_at_once, two_codes_of_a_known_device_at_once_in_postgres:
            |hubs| approving_two_codes(hubs, true, Alexs::During, false);
        two_codes_one_by_an_admin, two_codes_one_by_an_admin_in_postgres:
            |hubs| approving_two_codes(hubs, true, Alexs::During, true);
        a_person_who_is_not_saved, a_person_who_is_not_saved_in_postgres: approving_unsaved;
        devices_that_do_not_answer, devices_that_do_not_answer_in_postgres: approving_unanswered;
        devices_that_cannot_be_read, devices_that_cannot_be_read_in_postgres: approving_unread;
        devices_that_answer_slowly, devices_that_answer_slowly_in_postgres: approving_slowly;
        a_person_whose_saving_is_unheard, a_person_whose_saving_is_unheard_in_postgres:
            approving_unheard;
        a_token_that_is_not_kept, a_token_that_is_not_kept_in_postgres: approving_without_a_token;
        a_device_of_someones_for_nobody, a_device_of_someones_for_nobody_in_postgres:
            approving_for_nobody;
    }

    fn signed_in(id: uuid::Uuid) -> LinkChoice {
        LinkChoice::Identity {
            id,
            by_admin: false,
        }
    }

    fn holds(store: &dyn IdentityStore, who: &Identity, kind: &str, device: &str) -> bool {
        store
            .get_by_id(who.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .get(&device_link_key(kind, device))
            == Some(&device.to_string())
    }

    #[tokio::test]
    async fn a_hinted_email_links_its_person() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let code = pending(&pairing, Some("kings@example.com"), Some("desktop_device")).await;

        let approval =
            approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                .await
                .unwrap();

        assert_eq!(approval.link, Some((kings.id.to_string(), "email")));
        assert!(holds(&store, &kings, "desktop_device", &approval.device.id));
        assert_eq!(
            identity_for_device(&store, &approval.device.id),
            Some(kings.id.to_string())
        );
    }

    #[tokio::test]
    async fn a_hinted_uuid_links_its_person() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let code = pending(&pairing, Some(&kings.id.to_string()), None).await;

        let approval =
            approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                .await
                .unwrap();

        assert_eq!(approval.link, Some((kings.id.to_string(), "id")));
        assert_eq!(approval.device_kind, DEFAULT_DEVICE_KIND);
        assert!(holds(
            &store,
            &kings,
            DEFAULT_DEVICE_KIND,
            &approval.device.id
        ));
    }

    #[tokio::test]
    async fn an_unknown_hinted_email_provisions_its_person() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let code = pending(&pairing, Some("new@example.com"), None).await;

        let approval =
            approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                .await
                .unwrap();

        let (id, how) = approval.link.unwrap();
        assert_eq!(how, "auto_provisioned");
        let created = store.get_by_email("new@example.com").unwrap().unwrap();
        assert_eq!(created.id.to_string(), id);
        assert_eq!(created.status, IdentityStatus::AutoProvisioned);
        assert!(holds(
            &store,
            &created,
            DEFAULT_DEVICE_KIND,
            &approval.device.id
        ));
    }

    #[tokio::test]
    async fn no_hint_links_nobody() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        person(&store, "kings@example.com");
        let code = pending(&pairing, None, None).await;

        let approval =
            approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                .await
                .unwrap();

        assert!(approval.link.is_none());
        assert!(identity_for_device(&store, &approval.device.id).is_none());
    }

    #[tokio::test]
    async fn the_signed_in_person_wins_over_the_hint() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let other = person(&store, "other@example.com");
        let code = pending(&pairing, Some("other@example.com"), Some("desktop_device")).await;

        let approval = approve_and_link(&pairing, Some(&store), &code, "self", signed_in(kings.id))
            .await
            .unwrap();

        assert_eq!(approval.link, Some((kings.id.to_string(), "identity")));
        assert!(holds(&store, &kings, "desktop_device", &approval.device.id));
        assert!(store
            .get_by_id(other.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .is_empty());
    }

    #[tokio::test]
    async fn a_person_holds_several_devices_of_one_kind() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let mut devices = Vec::new();
        for _ in 0..2 {
            let code = pending(&pairing, None, Some("desktop_device")).await;
            let approval =
                approve_and_link(&pairing, Some(&store), &code, "self", signed_in(kings.id))
                    .await
                    .unwrap();
            devices.push(approval.device.id);
        }

        for device in &devices {
            assert_eq!(
                identity_for_device(&store, device),
                Some(kings.id.to_string()),
                "every Mac stays theirs"
            );
        }
    }

    #[tokio::test]
    async fn desk_pairs_as_a_desktop_device_and_old_desk_links_resolve() {
        assert_eq!(
            workforce_pairing::types::normalise_device_kind("desk").as_deref(),
            Some("desktop_device")
        );
        let store = SqliteIdentityStore::in_memory().unwrap();
        let kings = Identity::new("Kings", IdentityRole::Member).with_linked_id("desk", "old-desk");
        store.create(&kings).unwrap();

        assert_eq!(
            identity_for_device(&store, "old-desk"),
            Some(kings.id.to_string())
        );
    }

    #[tokio::test]
    async fn a_member_cannot_take_over_anothers_device_by_repairing_it() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let owner = person(&store, "owner@example.com");
        let thief = person(&store, "thief@example.com");
        let first = request(&pairing, None, Some("desktop_device"), Some("client-1")).await;
        let device = approve_and_link(&pairing, Some(&store), &first, "self", signed_in(owner.id))
            .await
            .unwrap()
            .device;

        let again = request(&pairing, None, Some("desktop_device"), Some("client-1")).await;
        let refused = approve_and_link(&pairing, Some(&store), &again, "self", signed_in(thief.id))
            .await
            .err();

        assert!(matches!(refused, Some(ApproveError::Identity(_))));
        assert_eq!(
            identity_for_device(&store, &device.id),
            Some(owner.id.to_string())
        );
        assert!(
            !pairing.list_devices_async().await.unwrap()[0].revoked,
            "the owner's device keeps working"
        );
    }

    #[tokio::test]
    async fn an_admin_moves_a_repaired_device_and_its_old_holder_lets_go() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let before = person(&store, "before@example.com");
        let after = person(&store, "after@example.com");
        let first = request(&pairing, None, None, Some("client-1")).await;
        let device = approve_and_link(&pairing, Some(&store), &first, "self", signed_in(before.id))
            .await
            .unwrap()
            .device;

        let again = request(&pairing, None, None, Some("client-1")).await;
        let moved = approve_and_link(
            &pairing,
            Some(&store),
            &again,
            "admin",
            LinkChoice::Identity {
                id: after.id,
                by_admin: true,
            },
        )
        .await
        .unwrap();

        assert_eq!(moved.device.id, device.id, "a re-pair keeps the device id");
        assert_eq!(
            identity_for_device(&store, &device.id),
            Some(after.id.to_string())
        );
        assert!(store
            .get_by_id(before.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .is_empty());
    }

    #[tokio::test]
    async fn a_person_repairs_their_own_device() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        for _ in 0..2 {
            let code = request(&pairing, None, None, Some("client-1")).await;
            approve_and_link(&pairing, Some(&store), &code, "self", signed_in(kings.id))
                .await
                .unwrap();
        }
        assert_eq!(
            store.get_by_id(kings.id).unwrap().unwrap().linked_ids.len(),
            1
        );
    }

    #[tokio::test]
    async fn a_device_paired_again_is_the_kind_it_now_pairs_as() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        for (kind, desktop) in [
            ("desktop_device", true),
            ("ios_device", false),
            ("desktop_device", true),
        ] {
            let code = request(&pairing, None, Some(kind), Some("client-1")).await;
            let device =
                approve_and_link(&pairing, Some(&store), &code, "self", signed_in(kings.id))
                    .await
                    .unwrap()
                    .device;
            assert!(holds(&store, &kings, kind, &device.id), "{kind}");
            assert_eq!(is_desktop_device(&store, &device.id), desktop, "{kind}");
            assert_eq!(
                store.get_by_id(kings.id).unwrap().unwrap().linked_ids.len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn a_device_held_as_two_kinds_is_one_once_paired_again() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let pair = async || {
            let code = request(&pairing, None, Some("ios_device"), Some("client-1")).await;
            approve_and_link(&pairing, Some(&store), &code, "self", signed_in(kings.id))
                .await
                .unwrap()
                .device
                .id
        };
        let device = pair().await;
        let mut both = store.get_by_id(kings.id).unwrap().unwrap();
        both.link_id(device_link_key("desktop_device", &device), device.as_str());
        store.update(&both).unwrap();

        assert_eq!(pair().await, device, "a re-pair keeps the device id");
        assert!(holds(&store, &kings, "ios_device", &device));
        assert!(!holds(&store, &kings, "desktop_device", &device));
        assert!(!is_desktop_device(&store, &device));
    }

    #[tokio::test]
    async fn a_code_is_approved_once() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let other = person(&store, "other@example.com");
        let code = pending(&pairing, None, None).await;

        approve_and_link(&pairing, Some(&store), &code, "a", signed_in(kings.id))
            .await
            .unwrap();
        let again = approve_and_link(&pairing, Some(&store), &code, "b", signed_in(other.id))
            .await
            .err();

        assert_eq!(again, Some(ApproveError::AlreadyUsed));
        assert!(store
            .get_by_id(other.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .is_empty());
    }

    #[tokio::test]
    async fn an_expired_or_unknown_code_is_not_found() {
        let (pairing, store) = (
            pairing_with_ttl(0),
            SqliteIdentityStore::in_memory().unwrap(),
        );
        let kings = person(&store, "kings@example.com");
        let code = pending(&pairing, None, None).await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        for code in [code.as_str(), "NOSUCHCODE01"] {
            let refused = approve_and_link(&pairing, Some(&store), code, "a", signed_in(kings.id))
                .await
                .err();
            assert_eq!(refused, Some(ApproveError::NotFound), "{code}");
        }
        assert!(store
            .get_by_id(kings.id)
            .unwrap()
            .unwrap()
            .linked_ids
            .is_empty());
    }

    #[tokio::test]
    async fn a_suspended_identity_takes_no_device() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let mut kings = person(&store, "kings@example.com");
        kings.status = IdentityStatus::Suspended;
        store.update(&kings).unwrap();
        let code = pending(&pairing, None, None).await;

        let refused = approve_and_link(&pairing, Some(&store), &code, "a", signed_in(kings.id))
            .await
            .err();

        assert!(matches!(refused, Some(ApproveError::Identity(_))));
        assert!(
            pending_request(&pairing, &code).await.is_ok(),
            "the code stays pending"
        );
    }

    #[test]
    fn a_typed_code_is_normalised() {
        assert_eq!(normalise_code(" abcd-efgh 2345 "), "ABCDEFGH2345");
    }

    #[tokio::test]
    async fn an_existing_device_links_to_a_named_person() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let code = pending(&pairing, None, Some("desktop_device")).await;
        let device = approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
            .await
            .unwrap()
            .device;

        let linked =
            link_existing_device(&pairing, &store, &device.id, &kings.id.to_string(), "desk")
                .await
                .unwrap();
        assert_eq!(linked.identity.id, kings.id);
        assert_eq!(linked.device_kind, "desktop_device");
        assert!(!linked.already_linked);
        assert_eq!(
            identity_for_device(&store, &device.id),
            Some(kings.id.to_string())
        );

        let again = link_existing_device(
            &pairing,
            &store,
            &device.id,
            "KINGS@example.com",
            "desktop_device",
        )
        .await
        .unwrap();
        assert!(again.already_linked, "linking twice is a no-op");
    }

    #[tokio::test]
    async fn an_existing_device_keeps_the_kind_it_was_linked_as() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        for (paired_as, others) in [
            ("ios_device", ["desktop_device", "desk", "voice_device"]),
            ("voice_device", ["desktop_device", "desk", "ios_device"]),
            (
                "desktop_device",
                ["ios_device", "voice_device", "ios-device"],
            ),
        ] {
            let code = pending(&pairing, Some("kings@example.com"), Some(paired_as)).await;
            let device =
                approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                    .await
                    .unwrap()
                    .device;
            let links = || store.get_by_id(kings.id).unwrap().unwrap().linked_ids;
            let before = links();

            for other in others {
                let refused = link_existing_device(
                    &pairing,
                    &store,
                    &device.id,
                    &kings.id.to_string(),
                    other,
                )
                .await
                .unwrap_err();
                assert!(refused.contains("another kind"), "{refused}");
            }
            assert_eq!(links(), before);
            assert_eq!(
                is_desktop_device(&store, &device.id),
                paired_as == "desktop_device"
            );

            let same = link_existing_device(
                &pairing,
                &store,
                &device.id,
                &kings.id.to_string(),
                paired_as,
            )
            .await
            .unwrap();
            assert!(same.already_linked, "{paired_as}");
        }
    }

    /// A link under a kind's alias or in its single slot is that kind's:
    /// linking the device as it gives it its own key.
    #[tokio::test]
    async fn an_existing_device_linked_under_an_older_key_links_as_its_kind() {
        for (key, kind) in [
            ("desk", "desktop_device"),
            ("desktop_device", "desktop_device"),
            ("ios_device", "ios_device"),
        ] {
            let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
            let mut kings = person(&store, "kings@example.com");
            let code = pending(&pairing, None, None).await;
            let device =
                approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
                    .await
                    .unwrap()
                    .device;
            kings.link_id(key, device.id.as_str());
            store.update(&kings).unwrap();

            link_existing_device(&pairing, &store, &device.id, &kings.id.to_string(), kind)
                .await
                .unwrap();
            assert!(holds(&store, &kings, kind, &device.id), "{key}");
        }
    }

    #[tokio::test]
    async fn an_existing_device_is_not_taken_from_its_person() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        person(&store, "kings@example.com");
        let other = person(&store, "other@example.com");
        let code = pending(&pairing, Some("kings@example.com"), None).await;
        let device = approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
            .await
            .unwrap()
            .device;

        let refused = link_existing_device(
            &pairing,
            &store,
            &device.id,
            &other.id.to_string(),
            DEFAULT_DEVICE_KIND,
        )
        .await
        .unwrap_err();
        assert!(refused.contains("already linked"), "{refused}");
    }

    #[tokio::test]
    async fn an_existing_device_link_refuses_bad_input() {
        let (pairing, store) = (pairing(), SqliteIdentityStore::in_memory().unwrap());
        let kings = person(&store, "kings@example.com");
        let code = pending(&pairing, None, None).await;
        let device = approve_and_link(&pairing, Some(&store), &code, "admin", LinkChoice::FromHint)
            .await
            .unwrap()
            .device;
        let kings_id = kings.id.to_string();

        for (device_id, identity, kind, says) in [
            (
                device.id.as_str(),
                kings_id.as_str(),
                "laptop",
                "not one of",
            ),
            (
                "no-such-device",
                kings_id.as_str(),
                "desktop_device",
                "no approved device",
            ),
            (
                device.id.as_str(),
                "nobody@example.com",
                "desktop_device",
                "no identity matches",
            ),
            (device.id.as_str(), "kings", "desktop_device", "neither"),
        ] {
            let refused = link_existing_device(&pairing, &store, device_id, identity, kind)
                .await
                .unwrap_err();
            assert!(refused.contains(says), "{refused}");
        }
        assert!(
            store.get_by_email("nobody@example.com").unwrap().is_none(),
            "naming an unknown email never provisions"
        );
    }
}
