//! What became of each message a person sent an agent from a phone
//! (`desk_phone_messages`): any copy of the hub may run its turn, and any
//! may be asked. A message is known by its phone, its agent and the id the
//! phone gave it; what it says isn't kept here.

use eyre::{Context, Result};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::model::text_enum;
use crate::store::DeskStore;

/// How long what became of a message is kept.
const KEPT_DAYS: i32 = 30;
/// The most messages of one phone's kept as taken back that no agent had.
const TAKEN_BACK_MAX: i64 = 200;
/// How long one that is over is still told unasked.
const RECENT_SECS: i32 = 60 * 60;
/// The most messages read at once.
const READ_MAX: i64 = 200;

text_enum!(MessageState {
    Waiting => "waiting",
    Answering => "answering",
    Answered => "answered",
    Unanswered => "unanswered",
    Failed => "failed",
    Stopped => "stopped",
});

impl MessageState {
    /// Whether its turn is over, or it will have none.
    pub fn over(self) -> bool {
        !matches!(self, Self::Waiting | Self::Answering)
    }
}

/// Whether a turn begins on a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begun {
    /// It does, now, known by this.
    Now(Uuid),
    /// One has before, known by this until a turn has the message, or the
    /// message isn't one kept here.
    Already(Option<Uuid>),
    /// The person stopped it.
    Stopped,
}

impl Begun {
    /// What the turn that begins is known by.
    pub fn known_by(self) -> Option<Uuid> {
        match self {
            Self::Now(begun) => Some(begun),
            Self::Already(begun) => begun,
            Self::Stopped => None,
        }
    }
}

/// A phone's message, by the phone and the id it gave it.
pub type Named = (Uuid, Uuid);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneMessage {
    pub id: Uuid,
    pub state: MessageState,
    /// Whether the agent's conversation holds it.
    pub kept: bool,
    /// The conversation's messages that answer it.
    pub replies: Vec<String>,
    /// Whether nothing has said for a while that it still stands so.
    pub quiet: bool,
}

const QUIET: &str = "at < now() - interval '1 minute'";
const MESSAGE: &str = "id, state, kept, replies";

fn message(r: &Row) -> Result<PhoneMessage> {
    Ok(PhoneMessage {
        id: r.try_get(0)?,
        state: MessageState::parse(r.try_get(1)?)?,
        kept: r.try_get(2)?,
        replies: r.try_get(3)?,
        quiet: r.try_get(4)?,
    })
}

impl DeskStore {
    /// Keeps that `phone` sent `agent` its message `id`, waiting for its
    /// turn: where it stands, when it was sent before. One that failed
    /// before the agent had it waits again.
    pub async fn phone_message_said(
        &self,
        phone: Uuid,
        agent: &str,
        id: Uuid,
    ) -> Result<MessageState> {
        self.phone_messages_tidied(phone).await?;
        let client = self.pool().get().await?;
        let said = client
            .query_one(
                "INSERT INTO desk_phone_messages AS m (phone, agent, id, state) \
                 VALUES ($1, $2, $3, 'waiting') \
                 ON CONFLICT (phone, agent, id) DO UPDATE SET \
                   state = CASE WHEN m.state = 'failed' AND NOT m.kept \
                     THEN 'waiting' ELSE m.state END, \
                   at = CASE WHEN m.state = 'failed' AND NOT m.kept THEN now() ELSE m.at END \
                 RETURNING state",
                &[&phone, &agent, &id],
            )
            .await
            .context("keeping that a phone sent a message")?;
        MessageState::parse(said.try_get(0)?)
    }

    /// Forgets what became of `phone`'s old messages, and of the oldest it
    /// took back before an agent had them past the most kept.
    async fn phone_messages_tidied(&self, phone: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM desk_phone_messages WHERE phone = $1 AND ( \
                   said_at < now() - make_interval(days => $2) \
                   OR (agent, id) IN (SELECT agent, id FROM desk_phone_messages \
                     WHERE phone = $1 AND state = 'stopped' AND NOT kept \
                     ORDER BY at DESC, id OFFSET $3))",
                &[&phone, &KEPT_DAYS, &TAKEN_BACK_MAX],
            )
            .await
            .context("forgetting a phone's old messages")?;
        Ok(())
    }

    /// Has a turn with `agent` begin on message `of`, waiting for one or
    /// failed until now, or left by a copy of the hub that never gave it.
    /// Copies that begin one on it before a turn has it know it by the same.
    pub async fn phone_message_begins(&self, agent: &str, of: Named) -> Result<Begun> {
        let client = self.pool().get().await?;
        let begun = client
            .query_opt(
                &format!(
                    "UPDATE desk_phone_messages SET state = 'answering', at = now(), \
                       begun = COALESCE(begun, gen_random_uuid()) \
                     WHERE phone = $1 AND agent = $2 AND id = $3 \
                       AND (state IN ('waiting', 'failed') \
                         OR (state = 'answering' AND NOT kept AND {QUIET})) \
                     RETURNING begun"
                ),
                &[&of.0, &agent, &of.1],
            )
            .await
            .context("keeping that a phone's message has its turn")?;
        if let Some(row) = begun {
            return Ok(Begun::Now(row.try_get(0)?));
        }
        let before = client
            .query_opt(
                "SELECT state = 'stopped', begun FROM desk_phone_messages \
                 WHERE phone = $1 AND agent = $2 AND id = $3",
                &[&of.0, &agent, &of.1],
            )
            .await?;
        let Some(row) = before else {
            return Ok(Begun::Already(None));
        };
        Ok(match row.try_get(0)? {
            true => Begun::Stopped,
            false => Begun::Already(row.try_get(1)?),
        })
    }

    /// Has message `of` wait for its turn again: the one it was to have,
    /// known by `begun`, didn't take it, and none has it since.
    pub async fn phone_message_waits(&self, agent: &str, of: Named, begun: Uuid) -> Result<()> {
        self.phone_messages_set(
            "state = 'waiting', at = now()",
            "m.state = 'answering' AND NOT m.kept AND m.begun = $4",
            agent,
            &[of],
            &[&begun],
        )
        .await
    }

    /// Has `messages` wait for their turn again: the one that had them is
    /// over without having read them, whoever says yet that it has them.
    pub async fn phone_messages_unread(&self, agent: &str, messages: &[Named]) -> Result<()> {
        self.phone_messages_set(
            "begun = NULL, \
             state = CASE WHEN m.state = 'answering' THEN 'waiting' ELSE m.state END, \
             at = CASE WHEN m.state = 'answering' THEN now() ELSE m.at END",
            "NOT m.kept",
            agent,
            messages,
            &[],
        )
        .await
    }

    /// Keeps that `agent`'s conversation holds message `of`.
    pub async fn phone_message_kept(&self, agent: &str, of: Named) -> Result<()> {
        self.phone_message_set("kept = TRUE", "NOT kept", agent, of)
            .await
    }

    /// Keeps that a turn with `agent` has message `of`, whatever kept it
    /// waiting, or failed, until now: one the agent's conversation `holds` it
    /// in, or one it was offered as `begun`. Where it stands then; none once
    /// a turn was said to have it, or that turn is over.
    pub async fn phone_message_has_turn(
        &self,
        agent: &str,
        (phone, id): Named,
        begun: Option<Uuid>,
        holds: bool,
    ) -> Result<Option<MessageState>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "UPDATE desk_phone_messages SET kept = $4, at = now(), begun = NULL, \
                   state = CASE WHEN state IN ('waiting', 'failed') THEN 'answering' \
                     ELSE state END \
                 WHERE phone = $1 AND agent = $2 AND id = $3 AND NOT kept \
                   AND ($4 OR begun = $5) RETURNING state",
                &[&phone, &agent, &id, &holds, &begun],
            )
            .await
            .context("keeping that a turn has a phone's message")?
            .map(|row| MessageState::parse(row.try_get(0)?))
            .transpose()
    }

    /// Keeps that message `of` failed before `agent` had it.
    pub async fn phone_message_failed(&self, agent: &str, of: Named) -> Result<()> {
        self.phone_message_set(
            "state = 'failed', at = now()",
            "state IN ('waiting', 'answering') AND NOT kept",
            agent,
            of,
        )
        .await
    }

    /// Notes that message `of` still stands as it does, while it isn't over.
    pub async fn phone_message_stands(&self, agent: &str, of: Named) -> Result<()> {
        self.phone_message_set("at = now()", "state IN ('waiting', 'answering')", agent, of)
            .await
    }

    /// Where message `of` stands now that the turn `agent` was given it in
    /// is over: answered when anything replied to it.
    pub async fn phone_message_over(&self, agent: &str, of: Named) -> Result<Option<PhoneMessage>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "UPDATE desk_phone_messages SET \
                       state = CASE WHEN state NOT IN ('waiting', 'answering') THEN state \
                         WHEN cardinality(replies) > 0 THEN 'answered' ELSE 'unanswered' END, \
                       at = CASE WHEN state IN ('waiting', 'answering') THEN now() ELSE at END \
                     WHERE phone = $1 AND agent = $2 AND id = $3 RETURNING {MESSAGE}, {QUIET}"
                ),
                &[&of.0, &agent, &of.1],
            )
            .await
            .context("keeping that a phone's message had its turn")?
            .as_ref()
            .map(message)
            .transpose()
    }

    async fn phone_message_set(
        &self,
        set: &str,
        of: &str,
        agent: &str,
        (phone, id): Named,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                &format!(
                    "UPDATE desk_phone_messages SET {set} \
                     WHERE phone = $1 AND agent = $2 AND id = $3 AND {of}"
                ),
                &[&phone, &agent, &id],
            )
            .await
            .context("keeping where a phone's message stands")?;
        Ok(())
    }

    /// Keeps that the turn `messages` were in with `agent` ended for them as
    /// `state`, answered by `reply` when it was: one that failed until then
    /// too.
    pub async fn phone_messages_ended(
        &self,
        agent: &str,
        messages: &[Named],
        state: MessageState,
        reply: Option<&str>,
    ) -> Result<()> {
        self.phone_messages_set(
            "state = $4, at = now(), kept = TRUE, \
             replies = CASE WHEN $5::text IS NULL OR $5 = ANY(m.replies) THEN m.replies \
               ELSE array_append(m.replies, $5) END",
            "(m.state IN ('waiting', 'answering') \
               OR (m.state = 'failed' AND $4 = 'answered'))",
            agent,
            messages,
            &[&state.as_str(), &reply],
        )
        .await
    }

    /// Keeps that the conversation shows `agent`'s message `reply` answering
    /// `of`, whose turn nothing said the end of: one that failed until then
    /// too. With it, in the one write, those of `with` that aren't over.
    pub async fn phone_messages_answered(
        &self,
        agent: &str,
        of: Named,
        with: &[Named],
        reply: &str,
    ) -> Result<()> {
        let messages: Vec<Named> = std::iter::once(of).chain(with.iter().copied()).collect();
        self.phone_messages_set(
            "state = 'answered', at = now(), kept = TRUE, \
             replies = CASE WHEN $4 = ANY(m.replies) THEN m.replies \
               ELSE array_append(m.replies, $4) END",
            "(m.state IN ('waiting', 'answering') \
               OR (m.state = 'failed' AND m.phone = $5 AND m.id = $6))",
            agent,
            &messages,
            &[&reply, &of.0, &of.1],
        )
        .await
    }

    /// Keeps that `agent`'s message `reply` answers `messages`, those whose
    /// turn failed or ended without one too.
    pub async fn phone_messages_replied(
        &self,
        agent: &str,
        messages: &[Named],
        reply: &str,
    ) -> Result<()> {
        self.phone_messages_set(
            "replies = array_append(m.replies, $4), at = now(), \
             state = CASE WHEN m.state IN ('unanswered', 'failed') THEN 'answered' \
               ELSE m.state END",
            "NOT $4 = ANY(m.replies)",
            agent,
            messages,
            &[&reply],
        )
        .await
    }

    async fn phone_messages_set(
        &self,
        set: &str,
        only: &str,
        agent: &str,
        messages: &[Named],
        with: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let (phones, ids): (Vec<Uuid>, Vec<Uuid>) = messages.iter().copied().unzip();
        let of: [&(dyn tokio_postgres::types::ToSql + Sync); 3] = [&agent, &phones, &ids];
        let client = self.pool().get().await?;
        client
            .execute(
                &format!(
                    "UPDATE desk_phone_messages m SET {set} \
                     FROM unnest($2::uuid[], $3::uuid[]) AS of (phone, id) \
                     WHERE m.agent = $1 AND m.phone = of.phone AND m.id = of.id AND {only}"
                ),
                &[&of, with].concat(),
            )
            .await
            .context("keeping what became of a phone's messages")?;
        Ok(())
    }

    /// Keeps that `agent`'s message `reply` answers none after all: it was
    /// never said.
    pub async fn phone_reply_unsaid(&self, agent: &str, reply: &str) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_messages SET at = now(), \
                   replies = array_remove(replies, $2::text), \
                   state = CASE WHEN state = 'answered' AND replies = ARRAY[$2::text] \
                     THEN 'unanswered' ELSE state END \
                 WHERE agent = $1 AND $2 = ANY(replies)",
                &[&agent, &reply],
            )
            .await
            .context("keeping that a reply to a phone's message was never said")?;
        Ok(())
    }

    /// The messages from phones that `agent`'s message `reply` answers, by
    /// the ids their phones gave them, oldest first.
    pub async fn phone_messages_answered_by(&self, agent: &str, reply: &str) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        let answered = client
            .query(
                "SELECT id FROM desk_phone_messages \
                 WHERE agent = $1 AND $2 = ANY(replies) ORDER BY said_at, id",
                &[&agent, &reply],
            )
            .await
            .context("reading which phones' messages a reply answers")?;
        Ok(answered.iter().map(|row| row.get(0)).collect())
    }

    /// Whether `agent`'s message `reply` answers a message the phone sent it
    /// after `of`.
    pub async fn phone_reply_is_a_laters(
        &self,
        agent: &str,
        (phone, id): Named,
        reply: &str,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let later = client
            .query_opt(
                "SELECT 1 FROM desk_phone_messages m \
                 JOIN desk_phone_messages later USING (phone, agent) \
                 WHERE phone = $1 AND agent = $2 AND m.id = $3 \
                   AND later.said_at > m.said_at AND $4 = ANY(later.replies) LIMIT 1",
                &[&phone, &agent, &id, &reply],
            )
            .await
            .context("reading what a reply answers")?;
        Ok(later.is_some())
    }

    /// Takes message `of` back while it waits for its turn with `agent`,
    /// whose conversation doesn't hold it, or before it came: whether it is
    /// stopped, and none answers it.
    pub async fn phone_message_stops(&self, agent: &str, of: Named) -> Result<bool> {
        self.phone_message_taken(agent, of, "m.state IN ('waiting', 'failed') AND NOT m.kept")
            .await
    }

    /// Takes message `of` back, whose words were taken from what `agent` is
    /// to be given: whether it is stopped.
    pub async fn phone_message_withdrawn(&self, agent: &str, of: Named) -> Result<bool> {
        let only = "m.state = 'waiting' OR (m.state = 'failed' AND NOT m.kept)";
        self.phone_message_taken(agent, of, only).await
    }

    async fn phone_message_taken(
        &self,
        agent: &str,
        (phone, id): Named,
        only: &str,
    ) -> Result<bool> {
        self.phone_messages_tidied(phone).await?;
        let client = self.pool().get().await?;
        let stopped = client
            .execute(
                &format!(
                    "INSERT INTO desk_phone_messages AS m (phone, agent, id, state) \
                     VALUES ($1, $2, $3, 'stopped') \
                     ON CONFLICT (phone, agent, id) DO UPDATE SET state = 'stopped', at = now() \
                     WHERE {only}"
                ),
                &[&phone, &agent, &id],
            )
            .await
            .context("taking a phone's message back")?;
        Ok(stopped == 1)
    }

    /// Of the messages `phone` sent `agent`, oldest first: those `named`,
    /// those not over, and those over lately.
    pub async fn phone_messages(
        &self,
        phone: Uuid,
        agent: &str,
        named: &[Uuid],
    ) -> Result<Vec<PhoneMessage>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {MESSAGE}, {QUIET} FROM ( \
                       SELECT * FROM desk_phone_messages \
                       WHERE phone = $1 AND agent = $2 AND (id = ANY($3) \
                         OR state IN ('waiting', 'answering') \
                         OR at > now() - make_interval(secs => $4::int)) \
                       ORDER BY id = ANY($3) DESC, said_at DESC LIMIT $5) m \
                     ORDER BY said_at, id"
                ),
                &[&phone, &agent, &named, &RECENT_SECS, &READ_MAX],
            )
            .await
            .context("reading what became of a phone's messages")?
            .iter()
            .map(message)
            .collect()
    }

    /// The ids of all the messages `phone` sent `agent` that are kept here.
    pub async fn phone_message_ids(&self, phone: Uuid, agent: &str) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        let ids = client
            .query(
                "SELECT id FROM desk_phone_messages WHERE phone = $1 AND agent = $2",
                &[&phone, &agent],
            )
            .await
            .context("reading which messages a phone sent")?;
        Ok(ids.iter().map(|row| row.get(0)).collect())
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::phone_store::testing::paired;

    #[tokio::test]
    async fn a_message_is_followed_to_its_end_and_one_taken_back_never_begins() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, "person-1", true).await.id;
            let ids = [(); 3].map(|()| Uuid::new_v4());
            let [first, second, early] = ids.map(|id| (phone, id));
            let said = async |of: Named| {
                store
                    .phone_message_said(phone, "scout", of.1)
                    .await
                    .unwrap()
            };
            let read = async |of: Named| {
                let all = store.phone_messages(phone, "scout", &[]).await.unwrap();
                all.into_iter().find(|m| m.id == of.1).unwrap()
            };
            assert_eq!(said(first).await, MessageState::Waiting);
            let begins = async |of| store.phone_message_begins("scout", of).await.unwrap();
            let begun = begins(first).await.known_by().unwrap();
            assert_eq!(begins(first).await, Begun::Already(Some(begun)));
            assert_eq!(said(first).await, MessageState::Answering, "said once");
            assert!(!store.phone_message_stops("scout", first).await.unwrap());
            let waits = store.phone_message_waits("scout", first, begun);
            waits.await.unwrap();
            store.phone_message_failed("scout", first).await.unwrap();
            assert_eq!(said(first).await, MessageState::Waiting, "never kept");
            store.phone_message_kept("scout", first).await.unwrap();

            said(second).await;
            assert!(store.phone_message_stops("scout", second).await.unwrap());
            assert_eq!(begins(second).await, Begun::Stopped);
            assert_eq!(begins((phone, Uuid::new_v4())).await, Begun::Already(None));
            assert!(store.phone_message_stops("scout", early).await.unwrap());
            assert_eq!(said(early).await, MessageState::Stopped);

            let both = [first, second];
            store
                .phone_messages_replied("scout", &[first], "r1")
                .await
                .unwrap();
            for _ in 0..2 {
                let ended =
                    store.phone_messages_ended("scout", &both, MessageState::Answered, Some("r2"));
                ended.await.unwrap();
            }
            let kept = read(first).await;
            assert_eq!((kept.state, kept.kept), (MessageState::Answered, true));
            assert_eq!(kept.replies, ["r1", "r2"]);
            assert_eq!(read(second).await.state, MessageState::Stopped);
            store.phone_message_failed("scout", first).await.unwrap();
            assert_eq!(said(first).await, MessageState::Answered);

            let silent = (phone, Uuid::new_v4());
            said(silent).await;
            let over = store.phone_message_over("scout", silent).await.unwrap();
            assert_eq!(over.unwrap().state, MessageState::Unanswered);
            store
                .phone_messages_replied("scout", &[silent], "r3")
                .await
                .unwrap();
            let late = read(silent).await;
            assert_eq!((late.state, late.quiet), (MessageState::Answered, false));
            assert_eq!(late.replies, ["r3"]);
            for (agent, answered) in [("scout", vec![silent.1]), ("other", Vec::new())] {
                let read = store.phone_messages_answered_by(agent, "r3").await;
                assert_eq!(read.unwrap(), answered);
            }
            for (of, reply) in [(silent, "r3"), (first, "r2")] {
                store.phone_reply_unsaid("scout", reply).await.unwrap();
                let left = read(of).await;
                let expected = match of == silent {
                    true => (MessageState::Unanswered, vec![]),
                    false => (MessageState::Answered, vec!["r1".to_string()]),
                };
                assert_eq!((left.state, left.replies), expected);
            }

            let other = paired(&store, "person-1", true).await.id;
            assert_eq!(
                store.phone_messages(other, "scout", &ids).await.unwrap(),
                []
            );
            assert_eq!(
                store.phone_messages(phone, "other", &ids).await.unwrap(),
                []
            );
            store.phones_forget("person-1").await.unwrap();
            assert_eq!(
                store.phone_messages(phone, "scout", &ids).await.unwrap(),
                []
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_message_the_conversation_holds_is_its_turns_until_that_ends() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            let phone = paired(&store, "person-1", true).await.id;
            let of = (phone, Uuid::new_v4());
            let state = async || {
                let all = store.phone_messages(phone, "scout", &[of.1]).await;
                all.unwrap()[0].state
            };
            let begins = async || store.phone_message_begins("scout", of).await.unwrap();
            let ages = async || {
                let long_ago = "UPDATE desk_phone_messages SET at = now() - interval '2 minutes'";
                let client = pool.get().await.unwrap();
                client.execute(long_ago, &[]).await.unwrap();
            };
            store
                .phone_message_said(phone, "scout", of.1)
                .await
                .unwrap();
            let begun = begins().await.known_by().unwrap();
            ages().await;
            assert_eq!(
                begins().await,
                Begun::Now(begun),
                "the copy that began it is gone"
            );
            store.phone_message_kept("scout", of).await.unwrap();
            ages().await;
            assert_eq!(begins().await, Begun::Already(Some(begun)));
            let waits = store.phone_message_waits("scout", of, begun);
            waits.await.unwrap();
            assert_eq!(state().await, MessageState::Answering);
            assert!(!store.phone_message_stops("scout", of).await.unwrap());

            let ends = async |state, reply| {
                let of = [of];
                let ended = store.phone_messages_ended("scout", &of, state, reply);
                ended.await.unwrap();
            };
            ends(MessageState::Failed, None).await;
            ends(MessageState::Stopped, None).await;
            assert_eq!(state().await, MessageState::Failed);
            assert!(!store.phone_message_stops("scout", of).await.unwrap());
            ends(MessageState::Answered, Some("r1")).await;
            assert_eq!(state().await, MessageState::Answered, "it came after all");
            assert!(matches!(begins().await, Begun::Already(_)));
            assert_eq!(state().await, MessageState::Answered);
            let (before, after) = (Uuid::new_v4(), Uuid::new_v4());
            for id in [before, after] {
                store.phone_message_said(phone, "scout", id).await.unwrap();
            }
            let sooner = "UPDATE desk_phone_messages SET said_at = said_at - interval '1 minute' \
                 WHERE id = $1";
            let client = pool.get().await.unwrap();
            client.execute(sooner, &[&before]).await.unwrap();
            for (id, laters) in [(before, true), (of.1, false), (after, false)] {
                let is = store.phone_reply_is_a_laters("scout", (phone, id), "r1");
                assert_eq!(is.await.unwrap(), laters);
            }
        })
        .await;
    }

    /// Of two copies of the hub that begin a turn on a message, the one whose
    /// turn has it says where it stands, however late the other gives up.
    #[tokio::test]
    async fn a_message_a_turn_has_is_answering_whoever_had_it_wait() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, "person-1", true).await.id;
            for (holds, before) in [(true, true), (true, false), (false, true), (false, false)] {
                let of = (phone, Uuid::new_v4());
                let stands = async || {
                    let read = store.phone_messages(phone, "scout", &[of.1]).await;
                    let read = read.unwrap().into_iter().find(|m| m.id == of.1);
                    read.map(|m| (m.state, m.kept)).unwrap()
                };
                let begins = async || store.phone_message_begins("scout", of).await.unwrap();
                let said = store.phone_message_said(phone, "scout", of.1);
                said.await.unwrap();
                let first = begins().await.known_by().unwrap();
                let other = begins().await;
                assert_eq!(other, Begun::Already(Some(first)));
                let gives_up = async || {
                    let waits = store.phone_message_waits("scout", of, first);
                    waits.await.unwrap();
                };
                let has = async || {
                    let begun = other.known_by();
                    let has = store.phone_message_has_turn("scout", of, begun, holds);
                    has.await.unwrap()
                };
                if before {
                    gives_up().await;
                    assert_eq!(stands().await, (MessageState::Waiting, false));
                }
                assert_eq!(has().await, Some(MessageState::Answering));
                gives_up().await;
                assert_eq!(stands().await, (MessageState::Answering, holds));

                let one = [of];
                let ended = store.phone_messages_ended("scout", &one, MessageState::Failed, None);
                ended.await.unwrap();
                assert_eq!(has().await, None, "that turn is over");
                assert_eq!(stands().await.0, MessageState::Failed);
            }
        })
        .await;
    }

    /// A message whose turn was over without having read it waits for
    /// another, though it is said only then that the turn had it. One taken
    /// back meanwhile stays so.
    #[tokio::test]
    async fn a_message_a_turn_never_read_isnt_that_turns_once_it_is_over() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let phone = paired(&store, "person-1", true).await.id;
            let of = (phone, Uuid::new_v4());
            let state = async || {
                let read = store.phone_messages(phone, "scout", &[of.1]).await;
                read.unwrap()[0].state
            };
            let begins = async || {
                let begun = store.phone_message_begins("scout", of).await.unwrap();
                begun.known_by().unwrap()
            };
            let has = async |begun| {
                let has = store.phone_message_has_turn("scout", of, Some(begun), false);
                has.await.unwrap()
            };
            let waits = async |begun| {
                let waits = store.phone_message_waits("scout", of, begun);
                waits.await.unwrap();
            };
            let unread = async || {
                store.phone_messages_unread("scout", &[of]).await.unwrap();
            };
            let said = store.phone_message_said(phone, "scout", of.1);
            said.await.unwrap();
            let first = begins().await;
            unread().await;
            assert_eq!(has(first).await, None);
            assert_eq!(state().await, MessageState::Waiting);

            let next = begins().await;
            waits(first).await;
            assert_eq!(
                state().await,
                MessageState::Answering,
                "it isn't the first's"
            );
            assert_eq!(has(next).await, Some(MessageState::Answering));
            unread().await;
            assert_eq!(state().await, MessageState::Waiting);

            let last = begins().await;
            waits(last).await;
            assert!(store.phone_message_stops("scout", of).await.unwrap());
            assert_eq!(has(last).await, Some(MessageState::Stopped));
            unread().await;
            assert_eq!(state().await, MessageState::Stopped);
        })
        .await;
    }

    #[tokio::test]
    async fn only_so_many_messages_are_kept_as_taken_back_before_they_came() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            let phone = paired(&store, "person-1", true).await.id;
            let other = paired(&store, "person-1", true).await.id;
            let count = async |phone: Uuid| -> i64 {
                let counted = "SELECT count(*) FROM desk_phone_messages WHERE phone = $1";
                let client = pool.get().await.unwrap();
                client.query_one(counted, &[&phone]).await.unwrap().get(0)
            };
            let had = Uuid::new_v4();
            store.phone_message_said(phone, "scout", had).await.unwrap();
            let of = [(phone, had)];
            let ended = store.phone_messages_ended("scout", &of, MessageState::Stopped, None);
            ended.await.unwrap();
            let long_ago = "INSERT INTO desk_phone_messages (phone, agent, id, state, at) \
                 SELECT p, 'scout', gen_random_uuid(), 'stopped', now() - interval '1 hour' \
                 FROM unnest($1::uuid[]) p, generate_series(1, 300)";
            let client = pool.get().await.unwrap();
            client
                .execute(long_ago, &[&vec![phone, other]])
                .await
                .unwrap();
            drop(client);
            for _ in 0..3 {
                let id = Uuid::new_v4();
                assert!(store
                    .phone_message_stops("scout", (phone, id))
                    .await
                    .unwrap());
                let state = store.phone_message_said(phone, "scout", id).await.unwrap();
                assert_eq!(state, MessageState::Stopped, "the latest are kept");
            }
            assert_eq!(count(phone).await, TAKEN_BACK_MAX + 1);
            assert_eq!(count(other).await, 300, "another phone's are its own");
            let kept = store.phone_messages(phone, "scout", &[had]).await.unwrap();
            assert!(kept.iter().any(|m| m.id == had), "one an agent had");
        })
        .await;
    }
}
