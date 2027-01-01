//! A connected phone, as Desk's routes know it: who it is, and what it may
//! do now. The hub builds the routes afresh for each phone that connects,
//! with that phone as their [`Authorize`], and serves them over its link
//! alone. So nothing a request carries can make it a phone's, and nothing
//! a phone sends can make it anyone else's.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::api::{Authorize, Signed};
use crate::line::LineMessage;
use crate::model::{Decision, PendingApproval, Request};
use crate::needs_you::hide_in_items;
use crate::phone_store::Standing;
use crate::service::{Desk, DeskError, ALREADY_ANSWERED};
use crate::shown_request::{hide_in, Hide};

tokio::task_local! {
    /// The phone whose words or doing what runs here carries out, if one's.
    static SPEAKING: Option<Uuid>;
}

/// Runs `f` as what `phone` asked for; with none, as no phone's, whatever it
/// runs within. What it spawns carries that on only when run under this too.
pub async fn speaking<F: Future>(phone: Option<Uuid>, f: F) -> F::Output {
    SPEAKING.scope(phone, f).await
}

/// The phone that asked for what runs here, if one did: whatever keeps the
/// person's words keeps it with them.
pub fn speaker() -> Option<Uuid> {
    SPEAKING.try_with(|phone| *phone).ok().flatten()
}

/// How often a connected phone's standing is read again, for a change made
/// through another copy of the hub.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How long one reading of it may take.
const LOOK_WITHIN: Duration = Duration::from_secs(2);
/// How long a phone whose standing can't be read is still let look on.
const UNREAD_FOR: Duration = Duration::from_secs(if cfg!(test) { 4 } else { 30 });

/// How long a phone's standing is read for a sentence its agent is to say,
/// while it was read well not long ago: its person waits in silence.
const SPEAKS_WITHIN: Duration = Duration::from_millis(500);

/// The most views one connected phone has open at once: a terminal's screen,
/// or what changes on Desk. Each begins with all there is to show.
pub const VIEWS_MAX: usize = 6;

/// The most one phone has open at once of what a speech provider is asked for,
/// over all of its links.
const VOICED_MAX: usize = 2;

/// How many of something each phone has open, over all of its links.
#[derive(Clone, Default)]
pub(crate) struct Rooms(Arc<Mutex<HashMap<Uuid, usize>>>);

/// One of a phone's [`Rooms`], given back when dropped.
pub struct Room {
    rooms: Rooms,
    phone: Uuid,
}

impl Rooms {
    /// One more for `phone`; None when it has `most` already.
    pub(crate) fn take(&self, phone: Uuid, most: usize) -> Option<Room> {
        let mut taken = self.0.lock();
        let open = taken.entry(phone).or_default();
        (*open < most).then(|| {
            *open += 1;
            Room {
                rooms: self.clone(),
                phone,
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if let Entry::Occupied(mut open) = self.rooms.0.lock().entry(self.phone) {
            *open.get_mut() -= 1;
            if *open.get() == 0 {
                open.remove();
            }
        }
    }
}

/// Why a phone is refused, as its app is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneRefused {
    Removed,
    NotAllowed,
    MayNotRun,
    /// It may not run things, and the agent isn't one of its person's bosses.
    BossesOnly,
    NeedsFaceId,
    /// What it asks can't be shown whole on the phone, or its app didn't say
    /// it showed it.
    NotShown,
    /// It asks something else than the phone was shown.
    AskedAnew,
    Unavailable,
}

impl PhoneRefused {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Removed => "phone_removed",
            Self::NotAllowed => "phone_not_allowed",
            Self::MayNotRun => "phone_may_not_run",
            Self::BossesOnly => "phone_bosses_only",
            Self::NeedsFaceId => "phone_needs_face_id",
            Self::NotShown => "phone_request_not_shown",
            Self::AskedAnew => "phone_request_changed",
            Self::Unavailable => "phone_unavailable",
        }
    }

    pub const fn status(self) -> StatusCode {
        match self {
            Self::Removed
            | Self::NotAllowed
            | Self::MayNotRun
            | Self::BossesOnly
            | Self::NeedsFaceId
            | Self::NotShown => StatusCode::FORBIDDEN,
            Self::AskedAnew => StatusCode::CONFLICT,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// What the person is told.
    pub const fn said(self) -> &'static str {
        match self {
            Self::Removed => "This phone was removed from this computer.",
            Self::NotAllowed => "A phone can't do that. Do it in Desk on your computer.",
            Self::MayNotRun => {
                "This phone may not start work, run commands, open files or type in terminals. \
                 Desk's Settings, Phones turns it on."
            }
            Self::BossesOnly => {
                "This phone may message and stop only your bosses. Letting it run things, in \
                 Desk's Settings, Phones, opens your other agents to it too."
            }
            Self::NeedsFaceId => {
                "This can't be undone, or Desk can't tell what it does, so it can't be allowed \
                 from a phone yet. Allow it in Desk on your computer."
            }
            Self::NotShown => {
                "The phone didn't show all of what this does, so it can't be allowed from there. \
                 Read it whole and allow it in Desk on your computer."
            }
            Self::AskedAnew => "This changed since you read it: read it again, then answer.",
            Self::Unavailable => "Desk couldn't check this phone just now. Try again.",
        }
    }
}

impl IntoResponse for PhoneRefused {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.said(), "code": self.code() });
        (self.status(), Json(body)).into_response()
    }
}

/// Whether a person still holds the hub, by their identity; an error when
/// that can't be read.
pub type HoldsHub = Arc<dyn Fn(&str) -> eyre::Result<bool> + Send + Sync>;

/// What a phone needs for something it sends on an open socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    MayRun,
}

/// A phone let in: whose it is, and whether it may run things.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    pub person: String,
    pub may_run: bool,
}

/// What an open socket goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    MayRun,
    LooksOn,
    /// What it may do can't be read: it looks on until it can.
    Unread,
    Out,
}

impl Now {
    fn of(looked: &Result<Allowed, PhoneRefused>) -> Self {
        match looked {
            Ok(Allowed { may_run: true, .. }) => Self::MayRun,
            Ok(Allowed { may_run: false, .. }) => Self::LooksOn,
            Err(PhoneRefused::Unavailable) => Self::Unread,
            Err(_) => Self::Out,
        }
    }

    /// Whether it may run things, where that was read.
    const fn runs(self) -> Option<bool> {
        match self {
            Self::MayRun => Some(true),
            Self::LooksOn => Some(false),
            Self::Unread | Self::Out => None,
        }
    }
}

/// What a connected phone was last read to be: let in, or not. Each of its
/// links reads for itself: what changed in another copy of the hub, one may
/// know of before the other, which goes by [`UNREAD_FOR`] at most.
#[derive(Clone, Default)]
struct LastRead(Arc<Mutex<Option<Read>>>);

struct Read {
    /// When reading it let in began, or when it was known not to be.
    at: Instant,
    /// While let in: whether any phone was changed here since.
    moved: Option<watch::Receiver<()>>,
}

impl LastRead {
    /// [`look`], remembered.
    async fn look(&self, desk: &Desk, id: Uuid, holds: &HoldsHub) -> Result<Allowed, PhoneRefused> {
        let (at, moved) = (Instant::now(), desk.store().phones_moved());
        let looked = look(desk, id, holds).await;
        let mut last = self.0.lock();
        match &looked {
            Ok(_) if last.as_ref().is_none_or(|last| last.at <= at) => {
                *last = Some(Read {
                    at,
                    moved: Some(moved),
                });
            }
            Ok(_) | Err(PhoneRefused::Unavailable) => {}
            Err(_) => {
                *last = Some(Read {
                    at: Instant::now(),
                    moved: None,
                });
            }
        }
        looked
    }

    /// Whether it was let in when last read, less than [`UNREAD_FOR`] ago,
    /// with no phone changed here since.
    fn lets_in(&self) -> bool {
        self.0.lock().as_ref().is_some_and(|last| {
            let moved = last.moved.as_ref().map(watch::Receiver::has_changed);
            matches!(moved, Some(Ok(false))) && last.at.elapsed() < UNREAD_FOR
        })
    }
}

/// How a phone was let in to have a sentence spoken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LetIn {
    /// As read just now.
    Now,
    /// As last read: it couldn't be in time.
    AsLastRead,
}

/// One connected phone.
#[derive(Clone)]
pub struct Phone {
    id: Uuid,
    desk: Desk,
    holds: HoldsHub,
    last: LastRead,
    /// The reading of it for a sentence that goes on, and since when.
    reading: Arc<Mutex<Option<(Instant, AbortHandle)>>>,
    now: watch::Receiver<Now>,
    views: Arc<Semaphore>,
}

/// Where Desk's sessions are read and acted on.
const SESSIONS: &str = "/api/desk/sessions";

/// What of a session's is given as it is: its line's messages, as they were
/// written, and its conversation, which hides its own secrets.
const AS_IT_IS: [&str; 2] = ["/line", "/conversation"];

/// Where the person's Needs you list is read and acted on.
const NEEDS_YOU: &str = "/api/desk/needs-you";

/// What hides the secrets in what Desk answers a phone at `path`; none for
/// what is given as it is.
fn hiding(path: &str) -> Option<Hide> {
    let of_sessions = path
        .strip_prefix(SESSIONS)
        .is_some_and(|rest| !AS_IT_IS.iter().any(|end| rest.ends_with(end)));
    if of_sessions {
        Some(hide_in)
    } else if path.starts_with(NEEDS_YOU) {
        Some(hide_in_items)
    } else {
        None
    }
}

impl Phone {
    /// Phone `id`, for as long as it is connected; why not, when it isn't
    /// paired or its person no longer holds the hub.
    pub async fn connect(desk: Desk, id: Uuid, holds: HoldsHub) -> Result<Self, PhoneRefused> {
        let moved = desk.store().phones_moved();
        let last = LastRead::default();
        let looked = last.look(&desk, id, &holds).await;
        let (tx, now) = watch::channel(Now::of(&looked));
        looked?;
        let (followed, held) = (desk.clone(), Arc::clone(&holds));
        tokio::spawn(follow(followed, id, held, last.clone(), moved, tx));
        Ok(Self {
            id,
            desk,
            holds,
            last,
            reading: Arc::default(),
            now,
            views: Arc::new(Semaphore::new(VIEWS_MAX)),
        })
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub async fn standing(&self) -> Result<Allowed, PhoneRefused> {
        self.last.look(&self.desk, self.id, &self.holds).await
    }

    /// Whether it is let in to have a sentence of its agent's spoken, and for
    /// nothing else: as [`Self::standing`] reads it, or as it was last read
    /// where that takes longer than [`SPEAKS_WITHIN`]. While one that took
    /// longer goes on, no other is begun: Desk has few connections to read
    /// with.
    pub(crate) async fn let_in_to_hear(&self) -> Result<LetIn, PhoneRefused> {
        if !self.last.lets_in() {
            return self.standing().await.map(|_| LetIn::Now);
        }
        let is_late = |(since, read): &(Instant, AbortHandle)| {
            !read.is_finished() && since.elapsed() >= SPEAKS_WITHIN
        };
        if self.reading.lock().as_ref().is_some_and(is_late) {
            return Ok(LetIn::AsLastRead);
        }
        let phone = self.clone();
        // It reads on when no longer waited for. Dropped, it would hand the
        // next one to use its connection a query to wait for; only what takes
        // longer than LOOK_WITHIN still does.
        let mut reads = tokio::spawn(async move { phone.standing().await });
        {
            let mut reading = self.reading.lock();
            if reading.as_ref().is_none_or(|(_, read)| read.is_finished()) {
                *reading = Some((Instant::now(), reads.abort_handle()));
            }
        }
        let read = match tokio::time::timeout(SPEAKS_WITHIN, &mut reads).await {
            Ok(read) => read,
            Err(_) if self.last.lets_in() => return Ok(LetIn::AsLastRead),
            Err(_) => reads.await,
        };
        read.unwrap_or(Err(PhoneRefused::Unavailable))
            .map(|_| LetIn::Now)
    }

    /// Whether it may run things, as last read.
    pub fn may_run(&self) -> bool {
        *self.now.borrow() == Now::MayRun
    }

    /// [`Self::may_run`], or None while that can't be read.
    pub fn runs(&self) -> Option<bool> {
        self.now.borrow().runs()
    }

    /// Whether it has what it `needs`, as last read.
    pub fn has(&self, needs: Needs) -> bool {
        match needs {
            Needs::Nothing => true,
            Needs::MayRun => self.may_run(),
        }
    }

    /// Room for one more view, held while it is open; None when it has
    /// [`VIEWS_MAX`] already.
    pub fn view(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.views).try_acquire_owned().ok()
    }

    /// Room to ask a speech provider for something, held until it answers;
    /// None when it has [`VOICED_MAX`] open already.
    pub(crate) fn voiced(&self) -> Option<Room> {
        self.desk.voiced().take(self.id, VOICED_MAX)
    }

    /// Room for one more sound of a learner's, held from before it is sent
    /// until it is answered; None when it has as many as may be asked of.
    pub fn sound(&self) -> Option<Room> {
        self.desk.sounds().take(self.id, VOICED_MAX)
    }

    /// Waits until it is let in no longer.
    pub async fn gone(&self) {
        let _ = self.now.clone().wait_for(|n| *n == Now::Out).await;
    }

    /// Waits until what it may do changes; whether it is still let in.
    pub async fn changed(&mut self) -> bool {
        self.now.changed().await.is_ok() && *self.now.borrow_and_update() != Now::Out
    }

    /// Whether it may send `m`: words its session would do more with than
    /// read are typing in its terminal ([`LineMessage::acts`]).
    pub async fn may_send(&self, m: &LineMessage) -> Result<(), PhoneRefused> {
        match m.acts() && !self.standing().await?.may_run {
            true => Err(PhoneRefused::MayNotRun),
            false => Ok(()),
        }
    }
}

/// Waits until `phone` is let in no longer; forever for anyone else.
pub async fn gone(phone: Option<&Phone>) {
    match phone {
        Some(phone) => phone.gone().await,
        None => std::future::pending().await,
    }
}

/// Waits until `phone` is read to run things, or not to, other than was
/// `known`: which it is now. Forever for anyone else.
pub async fn switched(phone: Option<&Phone>, known: Option<bool>) -> bool {
    let read = match phone {
        Some(phone) => {
            let mut now = phone.now.clone();
            let other = |now: &Now| now.runs().is_some_and(|runs| known != Some(runs));
            let read = now.wait_for(other).await.map(|now| now.runs());
            read.ok().flatten()
        }
        None => None,
    };
    match read {
        Some(runs) => runs,
        None => std::future::pending().await,
    }
}

/// What phone `id` may do, read now, for what goes on without its link.
pub async fn allowed(desk: &Desk, id: Uuid, holds: &HoldsHub) -> Result<Allowed, PhoneRefused> {
    look(desk, id, holds).await
}

async fn look(desk: &Desk, id: Uuid, holds: &HoldsHub) -> Result<Allowed, PhoneRefused> {
    let read = tokio::time::timeout(LOOK_WITHIN, read_standing(desk, id, holds)).await;
    let why = match read {
        Ok(Ok(looked)) => return looked,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => format!("no answer in {LOOK_WITHIN:?}"),
    };
    tracing::warn!(phone = %id, error = %why, "what a phone may do couldn't be read: it may run nothing until it can");
    Err(PhoneRefused::Unavailable)
}

async fn read_standing(
    desk: &Desk,
    id: Uuid,
    holds: &HoldsHub,
) -> eyre::Result<Result<Allowed, PhoneRefused>> {
    let (person, may_run) = match desk.store().phone_standing(id).await? {
        Some(Standing::Paired { person, may_run }) => (person, may_run),
        Some(Standing::Removed) => return Ok(Err(PhoneRefused::Removed)),
        None => return Ok(Err(PhoneRefused::NotAllowed)),
    };
    let (holds, whose) = (Arc::clone(holds), person.clone());
    let held = tokio::task::spawn_blocking(move || holds(&whose)).await??;
    Ok(match held {
        true => Ok(Allowed { person, may_run }),
        false => Err(PhoneRefused::NotAllowed),
    })
}

/// Keeps `tx` as phone `id` stands: read again at once when this copy of
/// the hub changes a phone, and every [`LOOK_EVERY`] for the others, until
/// it is removed or nothing goes by it. One that can't be read for
/// [`UNREAD_FOR`] is out until it can.
async fn follow(
    desk: Desk,
    id: Uuid,
    holds: HoldsHub,
    last: LastRead,
    mut moved: watch::Receiver<()>,
    tx: watch::Sender<Now>,
) {
    let mut read_at = Instant::now();
    loop {
        tokio::select! {
            () = tx.closed() => return,
            _ = moved.changed() => {}
            () = tokio::time::sleep(LOOK_EVERY) => {}
        }
        let looked = last.look(&desk, id, &holds).await;
        if looked != Err(PhoneRefused::Unavailable) {
            read_at = Instant::now();
        }
        let now = match read_at.elapsed() < UNREAD_FOR {
            true => Now::of(&looked),
            false => Now::Out,
        };
        tx.send_if_modified(|was| std::mem::replace(was, now) != now);
        if looked == Err(PhoneRefused::Removed) {
            return;
        }
    }
}

impl Phone {
    /// `answer`, Desk's to a request of this phone's at `path`, as the phone
    /// reads it: under [`SESSIONS`] and [`NEEDS_YOU`], with the secrets in it
    /// hidden. Every answer goes through here, so a route added to either
    /// later is hidden too, unless [`AS_IT_IS`] names it; what others say is
    /// left as it is.
    pub async fn reads(&self, path: &str, answer: Response) -> Response {
        let json = answer
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|of| of.as_bytes().starts_with(b"application/json"));
        let Some(hide) = hiding(path).filter(|_| json) else {
            return answer;
        };
        let (mut parts, body) = answer.into_parts();
        let hidden = async {
            let body = to_bytes(body, usize::MAX)
                .await
                .map_err(eyre::Report::from)?;
            let said = move || serde_json::from_slice(&body);
            self.desk.told_to_phone(said, hide).await
        };
        match hidden.await {
            Ok(said) => {
                parts.headers.remove(header::CONTENT_LENGTH);
                Response::from_parts(parts, said.into())
            }
            Err(e) => e.into_response(),
        }
    }
}

#[async_trait]
impl Authorize for Phone {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        self.standing()
            .await
            .map(|a| Some(a.person))
            .map_err(PhoneRefused::status)
    }

    /// What only the person who holds the hub may do is done on their
    /// computer, never from a phone.
    async fn authorize_holder(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Err(PhoneRefused::NotAllowed.status())
    }

    async fn authorize_own(&self, _: &HeaderMap, _: Option<&str>) -> Result<Signed, StatusCode> {
        self.standing()
            .await
            .map(|a| Signed::Phone {
                phone: self.id,
                person: a.person,
                may_run: a.may_run,
            })
            .map_err(PhoneRefused::status)
    }

    fn is_hub_token(&self, _: &HeaderMap) -> bool {
        false
    }

    fn phone(&self) -> Option<&Phone> {
        Some(self)
    }
}

impl Desk {
    /// Whether a phone may give `decision` to session `id`'s request
    /// `approval` with no signature. What Desk reads in full and judges
    /// safe, as it would for a boss it granted nothing (so never a push to
    /// a protected branch), it may; anything else, and allowing more than
    /// the one request, it may not. A question's Allow only shows it in its
    /// terminal.
    ///
    /// It allows only what it was shown whole: `revision` is that of what its
    /// app showed ([`crate::shown_request`]); without one, its app shows no
    /// more than the approval's one line. Given back is the request judged,
    /// for [`Self::decide_judged`].
    pub async fn phone_may_decide(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        revision: Option<&str>,
    ) -> Result<Result<Option<Request>, PhoneRefused>, DeskError> {
        match decision {
            Decision::Deny | Decision::Cancel | Decision::Terminal => return Ok(Ok(None)),
            Decision::AllowForSession => return Ok(Err(PhoneRefused::NeedsFaceId)),
            Decision::Allow => {}
        }
        let pending = self
            .pending_of(id, approval)
            .ok_or_else(|| DeskError::Conflict(ALREADY_ANSWERED.into()))?;
        if pending.options.is_some() {
            return Ok(Ok(None));
        }
        let (desk, revision) = (self.clone(), revision.map(str::to_owned));
        tokio::task::spawn_blocking(move || desk.judged(id, pending, revision.as_deref()))
            .await
            .unwrap_or(Ok(Err(PhoneRefused::NeedsFaceId)))
    }

    /// `pending`, session `id`'s request, if a phone that read it at
    /// `revision` may allow it. Off the async threads: it is looked through
    /// for secrets, and judged with git.
    fn judged(
        &self,
        id: Uuid,
        pending: PendingApproval,
        revision: Option<&str>,
    ) -> Result<Result<Option<Request>, PhoneRefused>, DeskError> {
        let view = self.view(id)?;
        let shown = self.shown_request(&view, &pending);
        let refused = match revision {
            Some(read) if read != shown.revision => Some(PhoneRefused::AskedAnew),
            _ if !shown.whole => Some(PhoneRefused::NotShown),
            None if !shown.said_by(&pending.detail, &view.cwd) => Some(PhoneRefused::NotShown),
            _ => None,
        };
        Ok(match refused {
            Some(refused) => Err(refused),
            None if self.safe_unsigned(id, pending.id) => Ok(pending.request),
            None => Err(PhoneRefused::NeedsFaceId),
        })
    }

    /// Whether Desk judges session `id`'s request `approval` safe for a boss
    /// it granted nothing. Reads the repository with git.
    pub(crate) fn safe_unsigned(&self, id: Uuid, approval: Uuid) -> bool {
        self.boss_answerable(id, approval, UNGRANTED).is_ok()
            && self.risk_why(id, approval, UNGRANTED).is_none()
    }
}

/// A boss that is no one's, and so was granted nothing.
const UNGRANTED: &str = "";
