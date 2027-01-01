//! Bank and financial identifiers masked in text a table already holds:
//! the backfill for places that kept text before they masked what they
//! keep ([`workforce_common::financial`]).

use std::borrow::Cow;

use eyre::Result;
use tokio_postgres::Client;
use workforce_common::financial;

use crate::store::DeskStore;

/// A stored text (or JSON) column, and the key that names its rows.
#[derive(Debug, Clone, Copy)]
pub struct Column {
    pub table: &'static str,
    /// The row's key, as a SQL expression.
    pub key: &'static str,
    pub name: &'static str,
    pub json: bool,
}

/// Rows read at once.
const BATCH: i64 = 500;

/// What every identifier holds somewhere (a sort code's three pairs, or six
/// digits a card, an account or an IBAN has in a row or in groups): rows
/// without it are never read.
const DIGITS: &str = "[0-9]{2}[ -]?[0-9]{2}[ -]?[0-9]{2}";

/// Desk's shared places: what rooms, the line, the outbox and ticket
/// comments say.
const DESK_COLUMNS: [Column; 4] = [
    Column {
        table: "room_messages",
        key: "id",
        name: "content",
        json: false,
    },
    Column {
        table: "line_messages",
        key: "id",
        name: "text",
        json: false,
    },
    Column {
        table: "boss_outbox",
        key: "id",
        name: "text",
        json: false,
    },
    Column {
        table: "ticket_comments",
        key: "id",
        name: "body",
        json: false,
    },
];

/// Masks `column` in every row whose text holds an identifier: how many
/// rows it rewrote. Rows are walked by key a batch at a time, and each is
/// rewritten only if it still says what was read, so a concurrent write
/// is never lost. Masked text matches no detector, so a second run
/// rewrites none. A batch is looked for through the whole table, and so is
/// each row it rewrites, so with no limit on either.
pub async fn mask_column(db: &mut Client, column: Column) -> Result<usize> {
    let Column {
        table,
        key,
        name,
        json,
    } = column;
    let select = format!(
        "SELECT ({key})::text, ({name})::text FROM {table} \
         WHERE ({key})::text > $1 AND ({name})::text ~ '{DIGITS}' \
         ORDER BY 1 LIMIT {BATCH}"
    );
    let value = if json { "($2::text)::jsonb" } else { "$2" };
    let update = format!(
        "UPDATE {table} SET {name} = {value} \
         WHERE ({key})::text = $1 AND ({name})::text = $3"
    );
    let mut after = String::new();
    let mut rewritten = 0;
    loop {
        let tx = db.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let rows = tx.query(&select, &[&after]).await?;
        tx.commit().await?;
        let Some(last) = rows.last() else {
            return Ok(rewritten);
        };
        after = last.get(0);
        for row in &rows {
            let (id, text): (String, String) = (row.get(0), row.get(1));
            if let Some(masked) = masked(&text, json) {
                let tx = db.transaction().await?;
                tx.batch_execute(workforce_postgres::UNLIMITED).await?;
                rewritten += tx.execute(&update, &[&id, &masked, &text]).await? as usize;
                tx.commit().await?;
            }
        }
    }
}

/// `text` masked, when masking changes it.
fn masked(text: &str, json: bool) -> Option<String> {
    match json {
        true => serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|mut value| financial::mask_json(&mut value).then(|| value.to_string())),
        false => match financial::mask(text) {
            Cow::Owned(masked) => Some(masked),
            Cow::Borrowed(_) => None,
        },
    }
}

/// Masks every column in `columns`: how many rows it rewrote in all.
pub async fn mask_columns(db: &mut Client, columns: &[Column]) -> Result<usize> {
    let mut rewritten = 0;
    for column in columns {
        rewritten += mask_column(db, *column).await?;
    }
    Ok(rewritten)
}

impl DeskStore {
    /// Masks the identifiers Desk's shared places kept before they masked
    /// what they keep: how many rows it rewrote.
    pub async fn mask_stored(&self) -> Result<usize> {
        let mut client = self.pool().get().await?;
        mask_columns(&mut client, &DESK_COLUMNS).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::tests::{now_micros, room_fixture};
    use crate::store::build_pool;
    use crate::store::tests::{brief_pool, slowed, still_brief};
    use workforce_postgres::test_support::with_test_pool;

    #[test]
    fn only_text_with_an_identifier_is_rewritten() {
        assert_eq!(
            masked("pay GB82 WEST 1234 5698 7654 32", false).as_deref(),
            Some("pay •••• 5432")
        );
        assert_eq!(masked("order 12345678 shipped", false), None);
        assert_eq!(
            masked("sort code 12-34-56", false).as_deref(),
            Some("sort code ••-••-••")
        );
        assert_eq!(
            masked(r#"{"text":"card 4111 1111 1111 1111"}"#, true).as_deref(),
            Some(r#"{"text":"card •••• 1111"}"#)
        );
        assert_eq!(masked(r#"{"text":"nothing"}"#, true), None);
    }

    /// DW-1311: looking through a table, and rewriting a row of it, outlast
    /// the statement limit their pool sets, which holds again after.
    #[tokio::test]
    async fn masking_what_is_stored_outlasts_the_statement_limit() {
        with_test_pool(brief_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let room = room_fixture("finance");
            store.put_room(&room).await.unwrap();
            slowed(&pool, "UPDATE", &["room_messages"]).await;
            let mut other = pool.get().await.unwrap();
            other
                .execute(
                    "INSERT INTO room_messages (id, room_id, author, content, hop, created_at) \
                     VALUES ($1, $2, 'you', 'sort code 12-34-56', 0, $3)",
                    &[&uuid::Uuid::new_v4(), &room.id, &now_micros()],
                )
                .await
                .unwrap();
            let tx = other.transaction().await.unwrap();
            tx.batch_execute("LOCK TABLE room_messages IN ACCESS EXCLUSIVE MODE")
                .await
                .unwrap();
            let let_go = async {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                tx.commit().await.unwrap();
            };
            let (masked, ()) = tokio::join!(store.mask_stored(), let_go);
            assert_eq!(masked.unwrap(), 1);
            drop(other);
            still_brief(&pool).await;
        })
        .await;
    }

    #[tokio::test]
    async fn stored_text_is_masked_once() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let room = room_fixture("finance");
            store.put_room(&room).await.unwrap();
            let id = uuid::Uuid::new_v4();
            store
                .pool()
                .get()
                .await
                .unwrap()
                .execute(
                    "INSERT INTO room_messages (id, room_id, author, content, hop, created_at) \
                     VALUES ($1, $2, 'you', 'pay GB82 WEST 1234 5698 7654 32', 0, $3), \
                     ($4, $2, 'you', 'sort code 12-34-56', 0, $3)",
                    &[&id, &room.id, &now_micros(), &uuid::Uuid::new_v4()],
                )
                .await
                .unwrap();
            assert_eq!(store.mask_stored().await.unwrap(), 2);
            assert_eq!(store.mask_stored().await.unwrap(), 0);
            let content: String = store
                .pool()
                .get()
                .await
                .unwrap()
                .query_one("SELECT content FROM room_messages WHERE id = $1", &[&id])
                .await
                .unwrap()
                .get(0);
            assert_eq!(content, "pay •••• 5432");
        })
        .await;
    }
}
