//! The files a phone gives an agent of its person's (`desk_phone_files`): in
//! pieces, each to whichever copy of the hub its link reaches, then whole in
//! the agent's store, and on one message of the phone's. One is known by its
//! phone, its agent and the id the phone gave it.
//!
//! Until its agent is `given` it, a file goes with its message or its phone:
//! that is marked on the file just before the agent is handed it, so what an
//! agent has is never let go of here. One that is let go of waits in
//! `desk_phone_files_gone` until it is deleted from the agent's store.

use std::collections::HashMap;

use eyre::{Context, Result};
use tokio_postgres::{Row, Transaction};
use uuid::Uuid;

use crate::attachments::Attachment;
use crate::phone_message_store::Named;
use crate::store::DeskStore;

/// How long a file is kept here once nothing more came of it. A phone gives a
/// message back to its person a day after they sent it.
pub const KEPT_DAYS: i32 = 2;
/// The most files of one person's that no agent was given, and the most bytes
/// they come to.
const LOOSE_MAX: i64 = 60;
const LOOSE_BYTES_MAX: i64 = 1024 * 1024 * 1024;
/// How long a copy of the hub that puts a file together has it to itself
/// without saying so again.
const STAGING: &str = "f.staging_at > now() - interval '1 minute'";
/// Whether an agent has the file `f`, by its mark or its message's.
const HAD: &str = "(f.given OR EXISTS (SELECT 1 FROM desk_phone_messages m \
     WHERE m.phone = f.phone AND m.agent = f.agent AND m.id = f.message AND m.kept))";
/// Whether the message that `f` is on won't be given to its agent as it is.
const MESSAGE_OVER: &str = "EXISTS (SELECT 1 FROM desk_phone_messages m \
     WHERE m.phone = f.phone AND m.agent = f.agent AND m.id = f.message \
       AND m.state IN ('stopped', 'failed') AND NOT m.kept)";
/// The most files deleted from their stores at once.
const GONE_MAX: i64 = 200;

/// A piece of a file, beginning `at` that many of its `size` bytes.
#[derive(Debug, Clone, Copy)]
pub struct Piece<'a> {
    pub name: &'a str,
    pub size: i64,
    pub at: i64,
    pub bytes: &'a [u8],
}

/// How a file stands once it was given a piece.
#[derive(Debug, Clone, PartialEq)]
pub enum Came {
    /// It has this many of its bytes: the next piece begins there.
    Has(i64),
    Staged(Attachment),
    /// The piece is of another file than the one of that id.
    Another,
    /// Too many of the person's files wait to be given.
    Full,
}

/// A file in `agent`'s store that nothing has any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LetGo {
    pub agent: String,
    pub artifact: String,
}

fn staged(row: &Row, at: usize) -> Result<Option<Attachment>> {
    let staged: Option<serde_json::Value> = row.try_get(at)?;
    staged
        .map(|file| serde_json::from_value(file).context("reading a phone's file"))
        .transpose()
}

impl DeskStore {
    /// Keeps `piece` of the file `of` for `agent`, when it is the next one:
    /// one that came before changes nothing.
    pub async fn phone_file_piece(
        &self,
        agent: &str,
        (phone, id): Named,
        piece: Piece<'_>,
    ) -> Result<Came> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let new = tx
            .execute(
                "INSERT INTO desk_phone_files (phone, agent, id, name, size) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                &[&phone, &agent, &id, &piece.name, &piece.size],
            )
            .await
            .context("keeping a phone's file")?;
        if new == 1 {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('desk_phone_files:' || person)) \
                 FROM desk_phones WHERE id = $1",
                &[&phone],
            )
            .await?;
            let loose = tx
                .query_one(
                    "SELECT count(*) <= $2 AND sum(f.size) <= $3::bigint \
                     FROM desk_phone_files f JOIN desk_phones p ON p.id = f.phone \
                     WHERE NOT f.given \
                       AND p.person = (SELECT person FROM desk_phones WHERE id = $1)",
                    &[&phone, &LOOSE_MAX, &LOOSE_BYTES_MAX],
                )
                .await?;
            if !loose.try_get::<_, bool>(0)? {
                return Ok(Came::Full);
            }
        }
        let is = tx
            .query_one(
                "SELECT name, size, had, staged FROM desk_phone_files \
                 WHERE phone = $1 AND agent = $2 AND id = $3 FOR UPDATE",
                &[&phone, &agent, &id],
            )
            .await
            .context("reading a phone's file")?;
        if let Some(file) = staged(&is, 3)? {
            return Ok(Came::Staged(file));
        }
        let (name, size, had): (String, i64, i64) =
            (is.try_get(0)?, is.try_get(1)?, is.try_get(2)?);
        let ends = piece.at.saturating_add(piece.bytes.len() as i64);
        if name != piece.name || size != piece.size || ends > size {
            return Ok(Came::Another);
        }
        if piece.at != had || piece.bytes.is_empty() {
            tx.commit().await?;
            return Ok(Came::Has(had));
        }
        tx.execute(
            "INSERT INTO desk_phone_file_pieces (phone, agent, file, at, bytes) \
             VALUES ($1, $2, $3, $4, $5)",
            &[&phone, &agent, &id, &piece.at, &piece.bytes],
        )
        .await
        .context("keeping a piece of a phone's file")?;
        tx.execute(
            "UPDATE desk_phone_files SET had = $4, at = now() \
             WHERE phone = $1 AND agent = $2 AND id = $3",
            &[&phone, &agent, &id, &ends],
        )
        .await?;
        tx.commit().await?;
        Ok(Came::Has(ends))
    }

    /// The piece of the file `of` that begins `at`; none past its end.
    pub async fn phone_file_bytes(
        &self,
        agent: &str,
        (phone, id): Named,
        at: i64,
    ) -> Result<Option<Vec<u8>>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT bytes FROM desk_phone_file_pieces \
                 WHERE phone = $1 AND agent = $2 AND file = $3 AND at = $4",
                &[&phone, &agent, &id, &at],
            )
            .await
            .context("reading a piece of a phone's file")?
            .map(|row| Ok(row.try_get(0)?))
            .transpose()
    }

    /// Has `by` put the file `of` together, all of whose pieces are here, or
    /// go on doing so: whether no other does.
    pub async fn phone_file_staging(
        &self,
        agent: &str,
        (phone, id): Named,
        by: Uuid,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let its = client
            .execute(
                &format!(
                    "UPDATE desk_phone_files f SET staging = $4, staging_at = now() \
                     WHERE phone = $1 AND agent = $2 AND id = $3 AND had = size \
                       AND staged IS NULL AND (staging IS NULL OR staging = $4 OR NOT {STAGING})"
                ),
                &[&phone, &agent, &id, &by],
            )
            .await
            .context("beginning to put a phone's file together")?;
        Ok(its == 1)
    }

    /// Keeps that `by` didn't put the file `of` together after all.
    pub async fn phone_file_unstaged(
        &self,
        agent: &str,
        (phone, id): Named,
        by: Uuid,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_files SET staging = NULL, staging_at = NULL \
                 WHERE phone = $1 AND agent = $2 AND id = $3 AND staging = $4",
                &[&phone, &agent, &id, &by],
            )
            .await
            .context("keeping that a phone's file wasn't put together")?;
        Ok(())
    }

    /// Keeps that the file `of`, whole, is `file` in `agent`'s store, and lets
    /// go of its pieces. What it is there: another copy of the hub may have
    /// been first. None when it was let go of meanwhile.
    pub async fn phone_file_staged(
        &self,
        agent: &str,
        (phone, id): Named,
        file: &Attachment,
    ) -> Result<Option<Attachment>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let is = tx
            .query_opt(
                "UPDATE desk_phone_files SET staged = COALESCE(staged, $4), at = now(), \
                   staging = NULL, staging_at = NULL \
                 WHERE phone = $1 AND agent = $2 AND id = $3 AND had = size RETURNING staged",
                &[&phone, &agent, &id, &serde_json::to_value(file)?],
            )
            .await
            .context("keeping where a phone's file is")?;
        let Some(is) = is else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM desk_phone_file_pieces WHERE phone = $1 AND agent = $2 AND file = $3",
            &[&phone, &agent, &id],
        )
        .await
        .context("letting go of a phone's file in pieces")?;
        let file = staged(&is, 0)?;
        tx.commit().await?;
        Ok(file)
    }

    /// Puts the files `ids` of the message `on`'s phone on that message, and
    /// no others, and gives them in that order: none when one isn't whole,
    /// isn't here, or is on another message that is still to be given. One an
    /// agent was given stays on the message it was given on, and a message
    /// given before takes no more on.
    pub async fn phone_files_on(
        &self,
        agent: &str,
        (phone, message): Named,
        ids: &[Uuid],
    ) -> Result<Option<Vec<(Uuid, Attachment)>>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let given: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM desk_phone_files \
                 WHERE phone = $1 AND agent = $2 AND message = $3 AND given)",
                &[&phone, &agent, &message],
            )
            .await
            .context("reading whether a phone's message was given")?
            .try_get(0)?;
        if !given {
            tx.execute(
                "UPDATE desk_phone_files SET message = NULL \
                 WHERE phone = $1 AND agent = $2 AND message = $3 AND NOT id = ANY($4)",
                &[&phone, &agent, &message, &ids],
            )
            .await
            .context("taking a phone's files off its message")?;
        }
        let found = tx
            .query(
                &format!(
                    "UPDATE desk_phone_files f SET at = now(), \
                       message = CASE WHEN f.given THEN f.message ELSE $3 END \
                     WHERE f.phone = $1 AND f.agent = $2 AND f.id = ANY($4) \
                       AND f.staged IS NOT NULL AND (f.given OR f.message = $3 \
                         OR (NOT $5 AND (f.message IS NULL OR {MESSAGE_OVER}))) \
                     RETURNING f.id, f.staged"
                ),
                &[&phone, &agent, &message, &ids, &given],
            )
            .await
            .context("putting a phone's files on its message")?;
        let mut found = by_id(&found)?;
        let files: Option<Vec<_>> = ids.iter().map(|id| found.remove_entry(id)).collect();
        if files.is_some() {
            tx.commit().await?;
        }
        Ok(files)
    }

    /// Keeps that `agent` is about to be given the files `ids` with the
    /// message `on`, in the attempt `giving`: whether they are all here
    /// still, and so stay its.
    pub async fn phone_files_given(
        &self,
        agent: &str,
        (phone, message): Named,
        ids: &[Uuid],
        giving: Uuid,
    ) -> Result<bool> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let given = tx
            .execute(
                "UPDATE desk_phone_files SET given = TRUE, at = now(), \
                   giving = CASE WHEN given THEN NULL ELSE $5::uuid END \
                 WHERE phone = $1 AND agent = $2 AND id = ANY($4) \
                   AND (given OR message = $3)",
                &[&phone, &agent, &message, &ids, &giving],
            )
            .await
            .context("keeping that an agent is given a phone's files")?;
        let all = given == ids.len() as u64;
        if all {
            tx.commit().await?;
        }
        Ok(all)
    }

    /// Keeps that the attempt `giving` didn't give `agent` its files of
    /// `phone`'s after all: those that no other gives, or gave before.
    pub async fn phone_files_ungiven(&self, agent: &str, phone: Uuid, giving: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_files SET given = FALSE, giving = NULL \
                 WHERE phone = $1 AND agent = $2 AND giving = $3",
                &[&phone, &agent, &giving],
            )
            .await
            .context("keeping that an agent wasn't given a phone's files")?;
        Ok(())
    }

    /// Lets go of the file `of`: whether it is gone, which it isn't while a
    /// message that is still to be given carries it, or once an agent has it.
    pub async fn phone_file_dropped(&self, agent: &str, (phone, id): Named) -> Result<bool> {
        let client = self.pool().get().await?;
        let stays = client
            .query_one(
                &format!(
                    "WITH dropped AS (DELETE FROM desk_phone_files f \
                       WHERE f.phone = $1 AND f.agent = $2 AND f.id = $3 AND NOT {HAD} \
                         AND (f.message IS NULL OR {MESSAGE_OVER}) \
                       RETURNING f.agent, f.staged ->> 'artifact_id' AS artifact), \
                     gone AS (INSERT INTO desk_phone_files_gone (agent, artifact) \
                       SELECT agent, artifact FROM dropped WHERE artifact IS NOT NULL \
                       ON CONFLICT DO NOTHING) \
                     SELECT NOT EXISTS (SELECT 1 FROM dropped) AND EXISTS ( \
                       SELECT 1 FROM desk_phone_files \
                       WHERE phone = $1 AND agent = $2 AND id = $3)"
                ),
                &[&phone, &agent, &id],
            )
            .await
            .context("letting go of a phone's file")?;
        Ok(!stays.try_get::<_, bool>(0)?)
    }

    /// Lets go of the files that are over: those no agent was given, once
    /// their message was taken back, their phone was removed or nothing came
    /// of them for [`KEPT_DAYS`], and what is kept here of the ones an agent
    /// has, which stay in its store.
    pub async fn phone_files_over(&self) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                &format!(
                    "WITH over AS (DELETE FROM desk_phone_files f USING desk_phones p \
                       WHERE p.id = f.phone AND ( \
                         (NOT {HAD} AND (p.removed_at IS NOT NULL \
                           OR EXISTS (SELECT 1 FROM desk_phone_messages m \
                             WHERE m.phone = f.phone AND m.agent = f.agent AND m.id = f.message \
                               AND m.state = 'stopped'))) \
                         OR (f.at < now() - make_interval(days => $1) \
                           AND NOT EXISTS (SELECT 1 FROM desk_phone_messages m \
                             WHERE m.phone = f.phone AND m.agent = f.agent AND m.id = f.message \
                               AND m.state IN ('waiting', 'answering') \
                               AND m.at >= now() - make_interval(days => $1)))) \
                       RETURNING f.agent, \
                         CASE WHEN NOT {HAD} THEN f.staged ->> 'artifact_id' END AS artifact) \
                     INSERT INTO desk_phone_files_gone (agent, artifact) \
                     SELECT agent, artifact FROM over WHERE artifact IS NOT NULL \
                     ON CONFLICT DO NOTHING"
                ),
                &[&KEPT_DAYS],
            )
            .await
            .context("letting go of phones' files that are over")?;
        Ok(())
    }

    /// The files let go of that are still to be deleted from their stores.
    pub async fn phone_files_gone(&self) -> Result<Vec<LetGo>> {
        let client = self.pool().get().await?;
        let gone = client
            .query(
                "SELECT agent, artifact FROM desk_phone_files_gone ORDER BY at LIMIT $1",
                &[&GONE_MAX],
            )
            .await
            .context("reading which of phones' files are to be deleted")?;
        gone.iter()
            .map(|row| {
                Ok(LetGo {
                    agent: row.try_get(0)?,
                    artifact: row.try_get(1)?,
                })
            })
            .collect()
    }

    /// Has the file `gone`, which couldn't be deleted, tried again after the
    /// others.
    pub async fn phone_file_undeleted(&self, gone: &LetGo) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE desk_phone_files_gone SET at = now() WHERE agent = $1 AND artifact = $2",
                &[&gone.agent, &gone.artifact],
            )
            .await
            .context("keeping that a phone's file is still to be deleted")?;
        Ok(())
    }

    /// Forgets the file `gone`, deleted from its store: its thumbnail, to be
    /// deleted next, when it had one.
    pub async fn phone_file_deleted(&self, gone: &LetGo) -> Result<Option<LetGo>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let shown = tx
            .query_opt(
                "DELETE FROM attachments WHERE artifact_id = $1 AND agent_id = $2 \
                 RETURNING thumbnail_id",
                &[&gone.artifact, &gone.agent],
            )
            .await
            .context("forgetting a phone's file")?;
        let thumbnail: Option<String> = shown.map(|row| row.try_get(0)).transpose()?.flatten();
        if let Some(thumbnail) = &thumbnail {
            tx.execute(
                "INSERT INTO desk_phone_files_gone (agent, artifact) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
                &[&gone.agent, thumbnail],
            )
            .await?;
        }
        tx.execute(
            "DELETE FROM desk_phone_files_gone WHERE agent = $1 AND artifact = $2",
            &[&gone.agent, &gone.artifact],
        )
        .await?;
        tx.commit().await?;
        Ok(thumbnail.map(|artifact| LetGo {
            agent: gone.agent.clone(),
            artifact,
        }))
    }
}

fn by_id(rows: &[Row]) -> Result<HashMap<Uuid, Attachment>> {
    rows.iter()
        .filter_map(|row| match (row.try_get(0), staged(row, 1)) {
            (Ok(id), Ok(file)) => file.map(|file| Ok((id, file))),
            (Err(e), _) => Some(Err(e.into())),
            (_, Err(e)) => Some(Err(e)),
        })
        .collect()
}

/// Lets go of the files of `person`'s phones that no agent was given, which
/// are about to be erased.
pub(crate) async fn phones_files_go(tx: &Transaction<'_>, person: &str) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO desk_phone_files_gone (agent, artifact) \
             SELECT f.agent, f.staged ->> 'artifact_id' \
             FROM desk_phone_files f JOIN desk_phones p ON p.id = f.phone \
             WHERE p.person = $1 AND f.staged IS NOT NULL AND NOT {HAD} \
             ON CONFLICT DO NOTHING"
        ),
        &[&person],
    )
    .await
    .context("letting go of the files of a person's phones")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::phone_message_store::MessageState;
    use crate::phone_store::testing::paired;

    const AGENT: &str = "scout";

    fn file(artifact: &str) -> Attachment {
        Attachment {
            artifact_id: artifact.into(),
            media_type: "image/jpeg".into(),
            filename: "Dog.jpeg".into(),
            size: 6,
            width: Some(4),
            height: Some(3),
            duration: None,
            thumbnail_url: None,
            hub: None,
            agent: None,
        }
    }

    fn piece(at: i64, bytes: &[u8]) -> Piece<'_> {
        Piece {
            name: "Dog.jpeg",
            size: 6,
            at,
            bytes,
        }
    }

    /// Two copies of the hub's stores, and a phone.
    async fn copies(pool: workforce_postgres::PostgresPool) -> ([DeskStore; 2], Uuid) {
        let one = DeskStore::with_pool(pool.clone()).await.unwrap();
        let other = DeskStore::with_pool(pool).await.unwrap();
        let phone = paired(&one, "person-1", true).await.id;
        ([one, other], phone)
    }

    async fn whole(store: &DeskStore, of: Named, artifact: &str) {
        let came = store.phone_file_piece(AGENT, of, piece(0, b"abcdef")).await;
        assert_eq!(came.unwrap(), Came::Has(6));
        let staged = store.phone_file_staged(AGENT, of, &file(artifact)).await;
        assert_eq!(staged.unwrap(), Some(file(artifact)));
    }

    #[tokio::test]
    async fn a_file_comes_in_pieces_to_any_copy_of_the_hub_and_is_whole_once() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([one, other], phone) = copies(pool).await;
            let of = (phone, Uuid::new_v4());
            let came = async |store: &DeskStore, piece: Piece<'_>| {
                store.phone_file_piece(AGENT, of, piece).await.unwrap()
            };
            assert_eq!(came(&one, piece(0, b"abc")).await, Came::Has(3));
            assert_eq!(came(&other, piece(0, b"abc")).await, Came::Has(3), "again");
            assert_eq!(came(&other, piece(5, b"f")).await, Came::Has(3), "a gap");
            assert_eq!(came(&other, piece(3, b"defg")).await, Came::Another);
            let renamed = Piece {
                name: "Cat.jpeg",
                ..piece(3, b"def")
            };
            assert_eq!(came(&other, renamed).await, Came::Another);
            assert_eq!(came(&other, piece(3, b"def")).await, Came::Has(6));
            assert_eq!(came(&one, piece(6, b"")).await, Came::Has(6));

            let read = async |at| one.phone_file_bytes(AGENT, of, at).await.unwrap();
            assert_eq!(read(0).await.as_deref(), Some(b"abc".as_slice()));
            assert_eq!(read(3).await.as_deref(), Some(b"def".as_slice()));
            assert_eq!(read(6).await, None);

            let staged = async |store: &DeskStore, artifact| {
                let staged = store.phone_file_staged(AGENT, of, &file(artifact)).await;
                staged.unwrap()
            };
            assert_eq!(staged(&one, "a1").await, Some(file("a1")));
            assert_eq!(staged(&other, "a2").await, Some(file("a1")), "the first");
            assert_eq!(read(0).await, None);
            assert_eq!(
                came(&other, piece(3, b"def")).await,
                Came::Staged(file("a1"))
            );
        })
        .await;
    }

    fn gone(artifact: &str) -> LetGo {
        LetGo {
            agent: AGENT.into(),
            artifact: artifact.into(),
        }
    }

    /// Lets go of what is over: what is then to be deleted, and is.
    async fn over(store: &DeskStore) -> Vec<LetGo> {
        store.phone_files_over().await.unwrap();
        let gone = store.phone_files_gone().await.unwrap();
        for gone in &gone {
            assert_eq!(store.phone_file_deleted(gone).await.unwrap(), None);
        }
        gone
    }

    /// A message sent that carries `file`.
    async fn said(store: &DeskStore, phone: Uuid, file: Uuid) -> Named {
        let of = (phone, Uuid::new_v4());
        let state = store.phone_message_said(phone, AGENT, of.1).await;
        assert_eq!(state.unwrap(), MessageState::Waiting);
        let on = store.phone_files_on(AGENT, of, &[file]).await;
        assert_eq!(on.unwrap().map(|files| files.len()), Some(1));
        of
    }

    #[tokio::test]
    async fn one_copy_of_the_hub_at_a_time_puts_a_file_together() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([one, other], phone) = copies(pool).await;
            let of = (phone, Uuid::new_v4());
            let [a, b] = [(); 2].map(|()| Uuid::new_v4());
            let begins = async |store: &DeskStore, by| {
                store.phone_file_staging(AGENT, of, by).await.unwrap()
            };
            let came = one.phone_file_piece(AGENT, of, piece(0, b"abc")).await;
            assert_eq!(came.unwrap(), Came::Has(3));
            assert!(!begins(&one, a).await, "it isn't all here");
            let kept = one.phone_file_staged(AGENT, of, &file("a1")).await;
            assert_eq!(kept.unwrap(), None);
            let came = one.phone_file_piece(AGENT, of, piece(3, b"def")).await;
            assert_eq!(came.unwrap(), Came::Has(6));

            assert!(begins(&one, a).await);
            assert!(!begins(&other, b).await);
            assert!(begins(&one, a).await, "it goes on");
            one.phone_file_unstaged(AGENT, of, a).await.unwrap();
            assert!(begins(&other, b).await);
            let client = one.pool().get().await.unwrap();
            let stopped = "UPDATE desk_phone_files SET staging_at = now() - interval '2 minutes'";
            client.execute(stopped, &[]).await.unwrap();
            assert!(begins(&one, a).await, "the other stopped");
            let kept = one.phone_file_staged(AGENT, of, &file("a1")).await;
            assert_eq!(kept.unwrap(), Some(file("a1")));
            assert!(!begins(&other, b).await);
        })
        .await;
    }

    #[tokio::test]
    async fn files_are_on_one_message_and_all_there_or_none_are() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let [a, b, half, first, second, third] = [(); 6].map(|()| Uuid::new_v4());
            whole(&store, (phone, a), "a1").await;
            whole(&store, (phone, b), "b1").await;
            let came = store.phone_file_piece(AGENT, (phone, half), piece(0, b"abc"));
            assert_eq!(came.await.unwrap(), Came::Has(3));

            let on = async |agent, message, ids: &[Uuid]| {
                let files = store.phone_files_on(agent, (phone, message), ids);
                files.await.unwrap()
            };
            let given = async |message, ids: &[Uuid]| {
                let of = (phone, message);
                let given = store.phone_files_given(AGENT, of, ids, Uuid::new_v4());
                given.await.unwrap()
            };
            let dropped = async |file| {
                let dropped = store.phone_file_dropped(AGENT, (phone, file));
                dropped.await.unwrap()
            };
            assert_eq!(on(AGENT, first, &[a, half]).await, None);
            assert_eq!(on("ledger", first, &[a]).await, None, "another agent's");
            for _ in 0..2 {
                let files = on(AGENT, first, &[b, a]).await;
                assert_eq!(files, Some(vec![(b, file("b1")), (a, file("a1"))]));
            }
            assert_eq!(on(AGENT, second, &[a]).await, None, "on the first");
            assert!(!dropped(a).await, "a message carries it");

            assert_eq!(on(AGENT, first, &[a]).await, Some(vec![(a, file("a1"))]));
            assert!(!given(first, &[a, b]).await, "it carries but one now");
            assert!(given(first, &[a]).await);
            assert_eq!(
                on(AGENT, second, &[b, a]).await,
                Some(vec![(b, file("b1")), (a, file("a1"))]),
                "one an agent has goes with another message too"
            );
            assert_eq!(on(AGENT, first, &[a, b]).await, None, "one wasn't given");
            assert_eq!(on(AGENT, first, &[a]).await, Some(vec![(a, file("a1"))]));
            assert!(!dropped(a).await, "its agent has it");

            store
                .phone_message_said(phone, AGENT, second)
                .await
                .unwrap();
            let failed = store.phone_message_failed(AGENT, (phone, second)).await;
            failed.unwrap();
            assert_eq!(on(AGENT, third, &[b]).await, Some(vec![(b, file("b1"))]));
            assert!(!given(second, &[b]).await, "it is on the third");
            assert!(!dropped(b).await);
            store.phone_message_said(phone, AGENT, third).await.unwrap();
            let failed = store.phone_message_failed(AGENT, (phone, third)).await;
            failed.unwrap();
            assert!(dropped(b).await, "its message failed");
            assert!(dropped(b).await, "again");
            assert_eq!(store.phone_files_gone().await.unwrap(), [gone("b1")]);
        })
        .await;
    }

    #[tokio::test]
    async fn files_no_agent_was_given_go_with_their_message_and_their_phone() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, other], phone) = copies(pool).await;
            let ids = [(); 6].map(|()| Uuid::new_v4());
            let [taken_back, given, kept, untaken, waits, _loose] = ids;
            for (id, artifact) in ids.iter().zip(["a1", "a2", "a3", "a4", "a5", "a6"]) {
                whole(&store, (phone, *id), artifact).await;
            }
            let hands = async |of, file| {
                let giving = Uuid::new_v4();
                let given = store.phone_files_given(AGENT, of, &[file], giving).await;
                assert!(given.unwrap());
                giving
            };
            let back = said(&store, phone, taken_back).await;
            // The hub stopped, or failed to write, before it kept that the
            // agent has the message.
            hands(said(&store, phone, given).await, given).await;
            let message = said(&store, phone, kept).await;
            store.phone_message_kept(AGENT, message).await.unwrap();
            let message = said(&store, phone, untaken).await;
            let giving = hands(message, untaken).await;
            let ungiven = store.phone_files_ungiven(AGENT, phone, giving).await;
            ungiven.unwrap();
            said(&store, phone, waits).await;

            assert_eq!(over(&store).await, []);
            assert!(store.phone_message_stops(AGENT, back).await.unwrap());
            assert_eq!(over(&other).await, [gone("a1")]);
            assert_eq!(over(&other).await, [], "once");

            assert!(store.phone_remove("person-1", phone).await.unwrap());
            let mut went = over(&other).await;
            went.sort_by(|a, b| a.artifact.cmp(&b.artifact));
            assert_eq!(went, [gone("a4"), gone("a5"), gone("a6")]);
            let client = store.pool().get().await.unwrap();
            for of in ["files", "messages"] {
                let aged = format!("UPDATE desk_phone_{of} SET at = now() - interval '3 days'");
                assert!(client.execute(&aged, &[]).await.unwrap() >= 2);
            }
            assert_eq!(over(&store).await, [], "their agent's");
            let left = client.query_one("SELECT count(*) FROM desk_phone_files", &[]);
            assert_eq!(left.await.unwrap().get::<_, i64>(0), 0);
        })
        .await;
    }

    /// Given with two messages, or by two copies of the hub at once, a file
    /// stays its agent's whichever of them comes to nothing.
    #[tokio::test]
    async fn an_attempt_takes_off_no_mark_but_its_own() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([one, other], phone) = copies(pool).await;
            let id = Uuid::new_v4();
            whole(&one, (phone, id), "a1").await;
            let gives = async |store: &DeskStore, of, ids: &[Uuid]| {
                let giving = Uuid::new_v4();
                let given = store.phone_files_given(AGENT, of, ids, giving).await;
                assert!(given.unwrap());
                giving
            };
            let is_given = async || {
                let client = one.pool().get().await.unwrap();
                let is = "SELECT given FROM desk_phone_files WHERE id = $1";
                let is = client.query_one(is, &[&id]).await.unwrap();
                is.get::<_, bool>(0)
            };
            let ungiven = async |giving| {
                let ungiven = one.phone_files_ungiven(AGENT, phone, giving).await;
                ungiven.unwrap();
            };

            let first = said(&one, phone, id).await;
            ungiven(gives(&one, first, &[id]).await).await;
            assert!(!is_given().await);

            let attempts = [
                gives(&one, first, &[id]).await,
                gives(&other, first, &[id]).await,
            ];
            for giving in attempts {
                ungiven(giving).await;
                assert!(is_given().await, "the other copy gives it");
            }

            let client = one.pool().get().await.unwrap();
            let unmarked = "UPDATE desk_phone_files SET given = FALSE, giving = NULL";
            client.execute(unmarked, &[]).await.unwrap();
            let cut_short = gives(&one, first, &[id]).await;
            let second = said(&other, phone, id).await;
            gives(&other, second, &[id]).await;
            let again = gives(&one, first, &[id]).await;
            for giving in [cut_short, again] {
                ungiven(giving).await;
            }
            assert!(one.phone_message_stops(AGENT, first).await.unwrap());
            assert!(one.phone_remove("person-1", phone).await.unwrap());
            assert_eq!(over(&one).await, [], "the second carries it");
        })
        .await;
    }

    #[tokio::test]
    async fn a_message_goes_again_though_another_was_given_one_of_its_files() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let [a, b, first, second] = [(); 4].map(|()| Uuid::new_v4());
            whole(&store, (phone, a), "a1").await;
            whole(&store, (phone, b), "b1").await;
            let on = async |message, ids: &[Uuid]| {
                let files = store.phone_files_on(AGENT, (phone, message), ids);
                files.await.unwrap().map(|files| files.len())
            };
            let gives = async |message, ids: &[Uuid]| {
                let giving = Uuid::new_v4();
                let given = store.phone_files_given(AGENT, (phone, message), ids, giving);
                assert!(given.await.unwrap());
                giving
            };
            assert_eq!(on(first, &[a, b]).await, Some(2));
            let failed = gives(first, &[a, b]).await;
            assert_eq!(on(second, &[a]).await, Some(1));
            gives(second, &[a]).await;
            let ungiven = store.phone_files_ungiven(AGENT, phone, failed).await;
            ungiven.unwrap();
            assert_eq!(on(first, &[a, b]).await, Some(2));
            gives(first, &[a, b]).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_person_erased_leaves_no_file_no_agent_was_given() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let [loose, given] = [(); 2].map(|()| Uuid::new_v4());
            whole(&store, (phone, loose), "a1").await;
            whole(&store, (phone, given), "a2").await;
            let of = said(&store, phone, given).await;
            let ids = [given];
            let gives = store.phone_files_given(AGENT, of, &ids, Uuid::new_v4());
            assert!(gives.await.unwrap());
            store.phones_forget("person-1").await.unwrap();
            assert_eq!(over(&store).await, [gone("a1")]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_file_that_cant_be_deleted_holds_up_no_other() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            for artifact in ["a1", "a2"] {
                let of = (phone, Uuid::new_v4());
                whole(&store, of, artifact).await;
                assert!(store.phone_file_dropped(AGENT, of).await.unwrap());
            }
            let left = async || store.phone_files_gone().await.unwrap();
            assert_eq!(left().await, [gone("a1"), gone("a2")]);
            store.phone_file_undeleted(&gone("a1")).await.unwrap();
            assert_eq!(left().await, [gone("a2"), gone("a1")]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_message_that_waits_still_keeps_its_files() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let id = Uuid::new_v4();
            whole(&store, (phone, id), "a1").await;
            said(&store, phone, id).await;
            let client = store.pool().get().await.unwrap();
            let aged = "UPDATE desk_phone_files SET at = now() - interval '3 days'";
            client.execute(aged, &[]).await.unwrap();
            assert_eq!(over(&store).await, []);
            let left = "UPDATE desk_phone_messages SET at = now() - interval '3 days'";
            client.execute(left, &[]).await.unwrap();
            assert_eq!(over(&store).await, [gone("a1")]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_file_that_goes_takes_its_row_and_its_thumbnail_along() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let id = Uuid::new_v4();
            whole(&store, (phone, id), "a1").await;
            let shown = crate::attachments::Kept {
                artifact_id: "a1".into(),
                agent_id: AGENT.into(),
                channel: "desk".into(),
                owner: "person-1".into(),
                session_id: "s1".into(),
                origin: crate::attachments::Origin::You,
                message_id: None,
                media_type: "application/pdf".into(),
                filename: "Plan.pdf".into(),
                size: 6,
                width: None,
                height: None,
                duration: None,
                thumbnail_id: Some("thumb".into()),
                caption: None,
                at: chrono::Utc::now(),
            };
            assert!(store.put_attachment(&shown).await.unwrap());
            assert!(!store.put_attachment(&shown).await.unwrap(), "again");
            assert!(store.phone_file_dropped(AGENT, (phone, id)).await.unwrap());
            for (artifact, next) in [("a1", Some(gone("thumb"))), ("thumb", None)] {
                assert_eq!(store.phone_files_gone().await.unwrap(), [gone(artifact)]);
                let deleted = store.phone_file_deleted(&gone(artifact)).await;
                assert_eq!(deleted.unwrap(), next);
            }
            assert_eq!(store.phone_files_gone().await.unwrap(), []);
            assert_eq!(store.attachment("a1").await.unwrap().map(|_| ()), None);
            let described = store.describe_attachment("a1", None, None, None, None);
            assert!(!described.await.unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn a_person_has_only_so_much_that_no_agent_was_given() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let another = paired(&store, "person-1", true).await.id;
            let big = Piece {
                size: LOOSE_BYTES_MAX,
                ..piece(0, b"abc")
            };
            let first = (phone, Uuid::new_v4());
            let came = async |of, piece| store.phone_file_piece(AGENT, of, piece).await.unwrap();
            assert_eq!(came(first, big).await, Came::Has(3));
            let next = (another, Uuid::new_v4());
            assert_eq!(came(next, piece(0, b"abc")).await, Came::Full);
            let theirs = paired(&store, "person-2", true).await.id;
            let theirs = (theirs, Uuid::new_v4());
            assert_eq!(came(theirs, piece(0, b"abc")).await, Came::Has(3));
            assert!(store.phone_file_dropped(AGENT, first).await.unwrap());

            for _ in 0..LOOSE_MAX {
                let id = Uuid::new_v4();
                whole(&store, (phone, id), &id.to_string()).await;
                let refused = said(&store, phone, id).await;
                store.phone_message_failed(AGENT, refused).await.unwrap();
            }
            assert_eq!(came(next, piece(0, b"abc")).await, Came::Full, "refused");
        })
        .await;
    }
}
