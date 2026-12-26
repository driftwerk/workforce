//! A talk's message, taken once. Its sender names it, and sends it again under
//! the same name when it never heard the answer; the session it was kept in
//! tells whether it was taken, so any replica knows, and after a restart.
//!
//! The talk's session is worked out from the talk's id and the person whose
//! key it came with ([`workforce_agent::talk::channel`]), so a repeat of its
//! first message finds the session that message began. The message is looked
//! for and kept under the session's turn claim ([`unsaid`]), before anything
//! runs: a hub that dies sooner leaves nothing, and the repeat runs; one that
//! dies later leaves the message, and the repeat doesn't.

use std::fmt;
use std::str::FromStr;

use eyre::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_common::session::{MessageRole, Session, SessionStore};

/// The most of a talk's messages read for one of them.
const READ: usize = 10_000;

/// The name of a talk's message: the talk, and the message's number in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Said {
    pub talk: Uuid,
    pub number: i32,
}

impl Said {
    pub fn new(talk: Uuid, number: i32) -> Self {
        Self { talk, number }
    }

    /// The id the turn that answers it, for `person` and by `agent`, is
    /// polled by: the same on every replica, and no one else's.
    pub fn turn_id(&self, person: &str, agent: &str) -> String {
        let of = format!("{person}\n{agent}\n{}", self.number);
        Uuid::new_v5(&self.talk, of.as_bytes()).to_string()
    }
}

impl fmt::Display for Said {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.talk, self.number)
    }
}

impl FromStr for Said {
    type Err = &'static str;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        id.split_once(':')
            .and_then(|(talk, number)| Some(Self::new(talk.parse().ok()?, number.parse().ok()?)))
            .ok_or("an id is `<talk>:<number>`: the talk's UUID and the message's number")
    }
}

impl TryFrom<String> for Said {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        id.parse()
    }
}

impl From<Said> for String {
    fn from(said: Said) -> Self {
        said.to_string()
    }
}

/// The message was taken before, so no turn starts for it.
#[derive(Debug, thiserror::Error)]
#[error("this message of the talk was taken already")]
pub struct AlreadySaid;

/// Where a talk's message stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// Never taken.
    Unsaid,
    /// Its turn runs, or waits to be picked up after a restart.
    Running,
    Answered(String),
    /// Its turn ended without a reply.
    CutShort,
}

/// One message as the talk holds it: who said it, under what name, what.
type Line = (MessageRole, Option<String>, String);

/// The reply to the message `id` in `lines`, `None` when it isn't there: the
/// last thing the agent said before the talk's next message.
fn replied(lines: &[Line], id: &str) -> Option<Option<String>> {
    let named = |(role, name, _): &Line| *role == MessageRole::User && name.is_some();
    let at = lines
        .iter()
        .position(|line| named(line) && line.1.as_deref() == Some(id))?;
    Some(
        lines[at + 1..]
            .iter()
            .take_while(|line| !named(line))
            .filter(|(role, _, text)| *role == MessageRole::Assistant && !text.trim().is_empty())
            .last()
            .map(|(_, _, text)| text.clone()),
    )
}

/// [`replied`] over what `session` holds now, else over all that was archived
/// of its talk: a compaction folds the live transcript, never the archive.
fn reply_in(
    sessions: &dyn SessionStore,
    session: &Session,
    id: &str,
) -> Result<Option<Option<String>>> {
    let live: Vec<Line> = session
        .messages
        .iter()
        .map(|m| (m.role.clone(), m.external_id.clone(), m.content.clone()))
        .collect();
    if let Some(reply) = replied(&live, id) {
        return Ok(Some(reply));
    }
    let archived: Vec<Line> = sessions
        .read_thread_page(&session.id, None, None, READ)?
        .messages
        .into_iter()
        .map(|m| (m.role, m.external_id, m.content))
        .collect();
    Ok(replied(&archived, id))
}

/// Whether a turn of `session` runs on any replica, or was cut off by one
/// going away and waits to be picked up.
fn running(sessions: &dyn SessionStore, session: &str) -> Result<bool> {
    Ok(sessions.turn_claim_holder(session)?.is_some()
        || !sessions.live_turns(&[session.to_string()])?.is_empty()
        || sessions
            .interrupted_turns()?
            .iter()
            .any(|turn| turn.session_id == session))
}

/// Where the message `id` of `person`'s talk on `channel` stands, and the
/// session it is in; `here` says whether a turn of the talk starts or runs on
/// this replica, which no store tells of until the message is kept.
pub fn standing(
    sessions: &dyn SessionStore,
    channel: &str,
    person: &str,
    id: &str,
    here: impl Fn() -> bool,
) -> Result<(String, Standing)> {
    let Some(found) = sessions.find(channel, person)? else {
        return Ok((String::new(), Standing::Unsaid));
    };
    let runs = || Ok::<_, eyre::Report>(here() || running(sessions, &found.id)?);
    let kept = || {
        let session = sessions.get(&found.id)?;
        reply_in(sessions, session.as_ref().unwrap_or(&found), id)
    };
    // Asked first: a turn that ends between the two has its reply by then.
    let ran = runs()?;
    let standing = match kept()? {
        None => Standing::Unsaid,
        Some(_) if ran => Standing::Running,
        Some(Some(reply)) => Standing::Answered(reply),
        // Its turn may have begun between the two: it runs now, or is over
        // and has its reply.
        Some(None) if runs()? => Standing::Running,
        Some(None) => kept()?
            .flatten()
            .map_or(Standing::CutShort, Standing::Answered),
    };
    Ok((found.id, standing))
}

/// `session` as it stands now that its turn is claimed, unless it holds the
/// message `id` already or another turn closed it meanwhile.
pub fn unsaid(sessions: &dyn SessionStore, session: Session, id: &str) -> Result<Session> {
    let session = sessions.get(&session.id)?.unwrap_or(session);
    match session.is_sealed() || reply_in(sessions, &session, id)?.is_some() {
        true => Err(AlreadySaid.into()),
        false => Ok(session),
    }
}
