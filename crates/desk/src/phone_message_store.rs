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

const MESSAGE: &str = "id, state, kept, replies, at < now() - interval '1 minute'";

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
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM desk_phone_messages \
                 WHERE phone = $1 AND said_at < now() - make_interval(days => $2)",
                &[&phone, &KEPT_DAYS],
            )
            .await
            .context("forgetting a phone's old messages")?;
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

    /// Has a turn with `agent` begin on message `of`: not when it was
    /// stopped.
    pub async fn phone_message_begins(&self, agent: &str, of: Named) -> Result<bool> {
        let client = self.pool().get().await?;
        let begun = client
            .execute(
                "UPDATE desk_phone_messages SET state = 'answering', at = now() \
                 WHERE phone = $1 AND agent = $2 AND id = $3 AND state <> 'stopped'",
                &[&of.0, &agent, &of.1],
            )
            .await
            .context("keeping that a phone's message has its turn")?;
        if begun == 1 {
            return Ok(true);
        }
        let there = client
            .query_opt(
                "SELECT 1 FROM desk_phone_messages WHERE phone = $1 AND agent = $2 AND id = $3",
                &[&of.0, &agent, &of.1],
            )
            .await?;
        Ok(there.is_none())
    }

    /// Has message `of` wait for its turn again: the one it was to have
    /// didn't take it.
    pub async fn phone_message_waits(&self, agent: &str, of: Named) -> Result<()> {
        self.phone_message_set(
            "state = 'waiting', at = now()",
            "state = 'answering'",
            agent,
            of,
        )
        .await
    }

    /// Keeps that `agent`'s conversation holds message `of`.
    pub async fn phone_message_kept(&self, agent: &str, of: Named) -> Result<()> {
        self.phone_message_set("kept = TRUE", "NOT kept", agent, of)
            .await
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
                     WHERE phone = $1 AND agent = $2 AND id = $3 RETURNING {MESSAGE}"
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
    /// `state`, answered by `reply` when it was.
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
            "m.state IN ('waiting', 'answering')",
            agent,
            messages,
            &[&state.as_str(), &reply],
        )
        .await
    }

    /// Keeps that `agent`'s message `reply` answers `messages`, those whose
    /// turn ended without one too.
    pub async fn phone_messages_replied(
        &self,
        agent: &str,
        messages: &[Named],
        reply: &str,
    ) -> Result<()> {
        self.phone_messages_set(
            "replies = array_append(m.replies, $4), at = now(), \
             state = CASE WHEN m.state = 'unanswered' THEN 'answered' ELSE m.state END",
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

    /// Takes message `of` back while it waits for its turn with `agent`, or
    /// before it came: whether it is stopped, and none answers it.
    pub async fn phone_message_stops(&self, agent: &str, (phone, id): Named) -> Result<bool> {
        let client = self.pool().get().await?;
        let stopped = client
            .execute(
                "INSERT INTO desk_phone_messages AS m (phone, agent, id, state) \
                 VALUES ($1, $2, $3, 'stopped') \
                 ON CONFLICT (phone, agent, id) DO UPDATE SET state = 'stopped', at = now() \
                 WHERE m.state = 'waiting' OR (m.state = 'failed' AND NOT m.kept)",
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
                    "SELECT {MESSAGE} FROM ( \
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
            assert!(store.phone_message_begins("scout", first).await.unwrap());
            assert_eq!(said(first).await, MessageState::Answering, "said once");
            assert!(!store.phone_message_stops("scout", first).await.unwrap());
            store.phone_message_waits("scout", first).await.unwrap();
            store.phone_message_failed("scout", first).await.unwrap();
            assert_eq!(said(first).await, MessageState::Waiting, "never kept");
            store.phone_message_kept("scout", first).await.unwrap();

            said(second).await;
            assert!(store.phone_message_stops("scout", second).await.unwrap());
            assert!(!store.phone_message_begins("scout", second).await.unwrap());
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
}
