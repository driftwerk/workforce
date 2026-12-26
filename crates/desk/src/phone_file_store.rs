//! The files a phone gives an agent of its person's (`desk_phone_files`): in
//! pieces, each to whichever copy of the hub its link reaches, then whole in
//! the agent's store, and on one message of the phone's. One is known by its
//! phone, its agent and the id the phone gave it.

use eyre::{Context, Result};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::attachments::Attachment;
use crate::phone_message_store::Named;
use crate::store::DeskStore;

/// How long a file is kept here once nothing more came of it. A phone gives a
/// message back to its person a day after they sent it.
pub const KEPT_DAYS: i32 = 2;
/// The most files of one phone's that are on no message, and the most bytes
/// they come to.
const LOOSE_MAX: i64 = 60;
const LOOSE_BYTES_MAX: i64 = 1024 * 1024 * 1024;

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
    /// Too many of the phone's files are on no message.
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
            let loose = tx
                .query_one(
                    "SELECT count(*) <= $2 AND sum(size) <= $3::bigint FROM desk_phone_files \
                     WHERE phone = $1 AND message IS NULL",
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
                "UPDATE desk_phone_files SET staged = COALESCE(staged, $4), at = now() \
                 WHERE phone = $1 AND agent = $2 AND id = $3 RETURNING staged",
                &[&phone, &agent, &id, &serde_json::to_value(file)?],
            )
            .await
            .context("keeping where a phone's file is")?;
        tx.execute(
            "DELETE FROM desk_phone_file_pieces WHERE phone = $1 AND agent = $2 AND file = $3",
            &[&phone, &agent, &id],
        )
        .await
        .context("letting go of a phone's file in pieces")?;
        tx.commit().await?;
        is.map_or(Ok(None), |row| staged(&row, 0))
    }

    /// Puts the files `ids` of the message `on`'s phone on that message, and
    /// gives them in that order: none when one isn't whole, isn't here, or is
    /// on another message.
    pub async fn phone_files_on(
        &self,
        agent: &str,
        (phone, message): Named,
        ids: &[Uuid],
    ) -> Result<Option<Vec<Attachment>>> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        let rows = tx
            .query(
                "UPDATE desk_phone_files SET message = $3, at = now() \
                 WHERE phone = $1 AND agent = $2 AND id = ANY($4) AND staged IS NOT NULL \
                   AND (message IS NULL OR message = $3) RETURNING id, staged",
                &[&phone, &agent, &message, &ids],
            )
            .await
            .context("putting a phone's files on its message")?;
        let mut found = std::collections::HashMap::new();
        for row in &rows {
            if let Some(file) = staged(row, 1)? {
                found.insert(row.try_get::<_, Uuid>(0)?, file);
            }
        }
        let files: Option<Vec<Attachment>> = ids.iter().map(|id| found.remove(id)).collect();
        if files.is_some() {
            tx.commit().await?;
        }
        Ok(files)
    }

    /// Lets go of the file `of`, unless a message carries it: the one in
    /// `agent`'s store that nothing has any more, if it was whole.
    pub async fn phone_file_dropped(
        &self,
        agent: &str,
        (phone, id): Named,
    ) -> Result<Option<LetGo>> {
        let client = self.pool().get().await?;
        let dropped = client
            .query_opt(
                "DELETE FROM desk_phone_files \
                 WHERE phone = $1 AND agent = $2 AND id = $3 AND message IS NULL \
                 RETURNING agent, staged ->> 'artifact_id'",
                &[&phone, &agent, &id],
            )
            .await
            .context("letting go of a phone's file")?;
        Ok(dropped.as_ref().map(let_go).transpose()?.flatten())
    }

    /// Lets go of the files that are over: those of a message taken back
    /// before its agent had it, those on none whose phone was removed, and
    /// any nothing came of for [`KEPT_DAYS`]. The ones in their agents'
    /// stores that nothing has any more: a message an agent has keeps its.
    pub async fn phone_files_over(&self) -> Result<Vec<LetGo>> {
        let client = self.pool().get().await?;
        let over = client
            .query(
                "WITH stands AS ( \
                   SELECT f.phone, f.agent, f.id, \
                     coalesce(m.state = 'stopped' AND NOT m.kept, false) AS taken_back, \
                     f.message IS NULL \
                       OR coalesce(m.state IN ('stopped', 'failed') AND NOT m.kept, false) AS loose, \
                     p.removed_at IS NOT NULL AS removed, \
                     f.at < now() - make_interval(days => $1) AS old \
                   FROM desk_phone_files f JOIN desk_phones p ON p.id = f.phone \
                   LEFT JOIN desk_phone_messages m \
                     ON m.phone = f.phone AND m.agent = f.agent AND m.id = f.message) \
                 DELETE FROM desk_phone_files f USING stands s \
                 WHERE f.phone = s.phone AND f.agent = s.agent AND f.id = s.id \
                   AND (s.taken_back OR s.old OR (s.removed AND s.loose)) \
                 RETURNING f.agent, CASE WHEN s.loose THEN f.staged ->> 'artifact_id' END",
                &[&KEPT_DAYS],
            )
            .await
            .context("letting go of phones' files that are over")?;
        over.iter()
            .filter_map(|row| let_go(row).transpose())
            .collect()
    }
}

fn let_go(row: &Row) -> Result<Option<LetGo>> {
    let agent = row.try_get(0)?;
    let artifact: Option<String> = row.try_get(1)?;
    Ok(artifact.map(|artifact| LetGo { agent, artifact }))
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
                let staged = store.phone_file_staged(AGENT, of, &file(artifact));
                staged.await.unwrap()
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

    #[tokio::test]
    async fn files_are_on_one_message_and_all_there_or_none_are() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let [a, b, half, first, second] = [(); 5].map(|()| Uuid::new_v4());
            whole(&store, (phone, a), "a1").await;
            whole(&store, (phone, b), "b1").await;
            let came = store.phone_file_piece(AGENT, (phone, half), piece(0, b"abc"));
            assert_eq!(came.await.unwrap(), Came::Has(3));

            let on = async |agent, message, ids: &[Uuid]| {
                let files = store.phone_files_on(agent, (phone, message), ids);
                files.await.unwrap()
            };
            assert_eq!(on(AGENT, first, &[a, half]).await, None);
            assert_eq!(on("ledger", first, &[a]).await, None, "another agent's");
            for _ in 0..2 {
                let files = on(AGENT, first, &[b, a]).await;
                assert_eq!(files, Some(vec![file("b1"), file("a1")]));
            }
            assert_eq!(on(AGENT, second, &[a]).await, None, "on the first");
            let dropped = store.phone_file_dropped(AGENT, (phone, a)).await;
            assert_eq!(dropped.unwrap(), None, "a message carries it");
        })
        .await;
    }

    #[tokio::test]
    async fn files_go_with_their_phone_and_with_a_message_no_agent_had() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, other], phone) = copies(pool).await;
            let ids = [(); 4].map(|()| Uuid::new_v4());
            let [dropped, taken_back, had, loose] = ids;
            for (id, artifact) in ids.iter().zip(["a1", "a2", "a3", "a4"]) {
                whole(&store, (phone, *id), artifact).await;
            }
            let gone = |artifact: &str| LetGo {
                agent: AGENT.into(),
                artifact: artifact.into(),
            };
            let drops = async || {
                let drops = store.phone_file_dropped(AGENT, (phone, dropped));
                drops.await.unwrap()
            };
            assert_eq!(drops().await, Some(gone("a1")));
            assert_eq!(drops().await, None);

            let said = async |file: Uuid| {
                let of = (phone, Uuid::new_v4());
                let state = store.phone_message_said(phone, AGENT, of.1).await;
                assert_eq!(state.unwrap(), MessageState::Waiting);
                let on = store.phone_files_on(AGENT, of, &[file]).await;
                assert_eq!(on.unwrap().map(|files| files.len()), Some(1));
                of
            };
            let (back, kept) = (said(taken_back).await, said(had).await);
            store.phone_message_kept(AGENT, kept).await.unwrap();
            assert_eq!(store.phone_files_over().await.unwrap(), []);
            assert!(store.phone_message_stops(AGENT, back).await.unwrap());
            assert_eq!(other.phone_files_over().await.unwrap(), [gone("a2")]);

            assert!(store.phone_remove("person-1", phone).await.unwrap());
            assert_eq!(other.phone_files_over().await.unwrap(), [gone("a4")]);
            let left = store.phone_file_dropped(AGENT, (phone, loose)).await;
            assert_eq!(left.unwrap(), None);

            let client = store.pool().get().await.unwrap();
            let aged = "UPDATE desk_phone_files SET at = now() - interval '3 days'";
            assert_eq!(client.execute(aged, &[]).await.unwrap(), 1);
            assert_eq!(store.phone_files_over().await.unwrap(), [], "its message's");
            let left = client.query_one("SELECT count(*) FROM desk_phone_files", &[]);
            assert_eq!(left.await.unwrap().get::<_, i64>(0), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn a_phone_has_only_so_much_on_no_message() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let ([store, _], phone) = copies(pool).await;
            let big = Piece {
                size: LOOSE_BYTES_MAX,
                ..piece(0, b"abc")
            };
            let first = (phone, Uuid::new_v4());
            let came = async |of, piece| store.phone_file_piece(AGENT, of, piece).await.unwrap();
            assert_eq!(came(first, big).await, Came::Has(3));
            let next = (phone, Uuid::new_v4());
            assert_eq!(came(next, piece(0, b"abc")).await, Came::Full);
            assert_eq!(store.phone_file_dropped(AGENT, first).await.unwrap(), None);
            assert_eq!(came(next, piece(0, b"abc")).await, Came::Has(3));
        })
        .await;
    }
}
