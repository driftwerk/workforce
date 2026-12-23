//! MySQL / MariaDB backend (MySQL, Cloud SQL-MySQL).
//!
//! Reads run inside a `START TRANSACTION READ ONLY` with a `max_execution_time`
//! ceiling and stream row-by-row so the export path never materializes the full
//! result. A wall-clock timeout backstops every read (covering MariaDB, where
//! the timeout variable differs), and any error/early-stop discards the
//! connection rather than returning a dirty one to the pool. `mysql_async`'s
//! [`MyValue`] enum decodes directly; text/decimal bytes route through the
//! shared [`text_to_json`] so numeric typing matches the Postgres backend.
//! The server takes the caller's SQL as exactly one statement
//! ([`one_statement`]), and its rows still arrive as text.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use eyre::{eyre, Result};
use futures::StreamExt;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, Row, SslOpts, Value as MyValue};
use serde_json::{json, Value};

use super::{
    leading_keyword, may_be_several, refuse_session_statement, text_to_json, Backend, Engine,
    ExecOutcome, Flow, RowSink, ONE_STATEMENT,
};

const MY_SYSTEM_SCHEMAS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_SLACK: Duration = Duration::from_secs(5);
/// The server's `ER_UNSUPPORTED_PS`.
const UNSUPPORTED_PS: u16 = 1295;
/// The server's `ER_PARSE_ERROR`.
const PARSE_ERROR: u16 = 1064;

pub struct MyBackend {
    pool: Pool,
    allow_writes: bool,
}

impl MyBackend {
    /// Build a lazily-connecting pool. With `ssl`, TLS is used; certificate
    /// verification is skipped only when the instance is left at the default
    /// `tls_insecure` posture (managed endpoints present private-CA certs).
    pub fn new(dsn: &str, allow_writes: bool, ssl: bool, tls_insecure: bool) -> Result<Self> {
        let base =
            Opts::from_url(dsn).map_err(|e| eyre!("invalid MySQL connection string: {e}"))?;
        let mut builder = OptsBuilder::from_opts(base);
        if ssl {
            let mut ssl_opts = SslOpts::default();
            if tls_insecure {
                ssl_opts = ssl_opts
                    .with_danger_accept_invalid_certs(true)
                    .with_danger_skip_domain_validation(true);
            }
            builder = builder.ssl_opts(ssl_opts);
        }
        Ok(Self {
            pool: Pool::new(Opts::from(builder)),
            allow_writes,
        })
    }

    async fn conn(&self) -> Result<Conn> {
        match tokio::time::timeout(CONNECT_TIMEOUT, self.pool.get_conn()).await {
            Ok(Ok(c)) => Ok(c),
            Ok(Err(e)) => Err(eyre!("failed to acquire a MySQL connection: {e}")),
            Err(_) => Err(eyre!("timed out connecting to the database")),
        }
    }
}

/// Closes a connection that must not go back to the pool, without waiting long
/// for a server that doesn't answer.
async fn close(conn: Conn) {
    let _ = tokio::time::timeout(CLEANUP_SLACK, conn.disconnect()).await;
}

/// Has the server take `sql` as exactly one statement, and returns what runs
/// it. A few statements can't be prepared (`EXPLAIN FOR CONNECTION`): the
/// server says so only once it has parsed the whole of one, so it is safe to
/// send as it stands. That is not left to the server alone: one that may hold
/// several statements is refused as a parse error, unless it defines a stored
/// program, whose body has `;` of its own.
async fn one_statement<'a>(conn: &mut Conn, sql: &'a str) -> mysql_async::Result<&'a str> {
    conn.exec_drop("SET @wf_statement = ?", (sql,)).await?;
    match conn
        .query_drop("PREPARE wf_statement FROM @wf_statement")
        .await
    {
        Ok(()) => Ok("EXECUTE wf_statement"),
        Err(mysql_async::Error::Server(e)) if e.code == UNSUPPORTED_PS => {
            let defines = matches!(leading_keyword(sql).as_deref(), Some("create" | "alter"));
            if defines || !may_be_several(sql) {
                return Ok(sql);
            }
            Err(mysql_async::Error::Server(mysql_async::ServerError {
                code: PARSE_ERROR,
                message: format!(
                    "{}, and as it stands it may hold several statements or a comment that runs",
                    e.message
                ),
                state: e.state,
            }))
        }
        Err(e) => Err(e),
    }
}

/// What is added to the failure of a statement that MySQL may have saved.
const MAY_BE_SAVED: &str = "MySQL can save this kind of statement without waiting for the commit, \
    so some or all of it may have been saved: check before running it again.";

/// What is added to the failure of a row change, which a table that doesn't
/// support transactions keeps in part.
const MAY_KEEP_ROWS: &str = "Nothing of it was committed, but a table that doesn't support \
    transactions (MyISAM, MEMORY, Aria) keeps the rows it wrote, and a statement given up on may \
    still be running on the server: check before running it again.";

/// Whether `sql` does no more than change rows, so that it is saved only by the
/// tool's commit. Any other may be saved though it failed: a schema change
/// commits by itself, in parts on some servers, and a procedure can commit what
/// it likes before it fails.
fn only_changes_rows(sql: &str) -> bool {
    matches!(
        leading_keyword(sql).as_deref(),
        Some("insert" | "update" | "delete" | "replace" | "with" | "select" | "load")
    )
}

fn pad2(n: u8) -> String {
    format!("{n:02}")
}

fn micros_suffix(us: u32) -> String {
    if us == 0 {
        String::new()
    } else {
        format!(".{us:06}")
    }
}

fn value_to_json(value: &MyValue) -> Value {
    match value {
        MyValue::NULL => Value::Null,
        MyValue::Int(i) => json!(i),
        MyValue::UInt(u) => json!(u),
        MyValue::Float(f) => {
            serde_json::Number::from_f64(*f as f64).map_or(Value::Null, Value::Number)
        }
        MyValue::Double(d) => serde_json::Number::from_f64(*d).map_or(Value::Null, Value::Number),
        MyValue::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => text_to_json(Some(s)),
            Err(_) => Value::String(base64::engine::general_purpose::STANDARD.encode(b)),
        },
        MyValue::Date(y, mo, d, h, mi, s, us) => {
            let date = format!("{y:04}-{}-{}", pad2(*mo), pad2(*d));
            if *h == 0 && *mi == 0 && *s == 0 && *us == 0 {
                Value::String(date)
            } else {
                Value::String(format!(
                    "{date} {}:{}:{}{}",
                    pad2(*h),
                    pad2(*mi),
                    pad2(*s),
                    micros_suffix(*us)
                ))
            }
        }
        MyValue::Time(neg, d, h, mi, s, us) => {
            let hours = *d * 24 + u32::from(*h);
            Value::String(format!(
                "{}{:02}:{}:{}{}",
                if *neg { "-" } else { "" },
                hours,
                pad2(*mi),
                pad2(*s),
                micros_suffix(*us)
            ))
        }
    }
}

fn row_cells(row: &Row) -> Vec<Value> {
    (0..row.len())
        .map(|i| row.as_ref(i).map_or(Value::Null, value_to_json))
        .collect()
}

#[async_trait]
impl Backend for MyBackend {
    fn engine(&self) -> Engine {
        Engine::Mysql
    }

    fn allow_writes(&self) -> bool {
        self.allow_writes
    }

    async fn ping(&self) -> Result<()> {
        self.conn().await?.query_drop("SELECT 1").await?;
        Ok(())
    }

    async fn export(
        &self,
        sql: &str,
        timeout: Duration,
        sink: &mut (dyn RowSink + Send),
    ) -> Result<usize> {
        let mut conn = self.conn().await?;
        conn.query_drop("START TRANSACTION READ ONLY").await?;
        conn.query_drop(format!(
            "SET SESSION max_execution_time = {}",
            timeout.as_millis()
        ))
        .await
        .ok();

        let read = async {
            let run = one_statement(&mut conn, sql).await?;
            let mut result = conn.query_iter(run).await?;
            let columns: Vec<String> = result
                .columns()
                .map(|cols| cols.iter().map(|c| c.name_str().to_string()).collect())
                .unwrap_or_default();
            sink.columns(&columns)?;
            let mut total = 0usize;
            let mut stopped = false;
            if let Some(mut stream) = result.stream::<Row>().await? {
                while let Some(row) = stream.next().await {
                    let row = row?;
                    total += 1;
                    if sink.push(row_cells(&row))? == Flow::Stop {
                        stopped = true;
                        break;
                    }
                }
            }
            // Drop the result set (releasing the borrow on `conn`) before the
            // caller reuses or discards the connection.
            drop(result);
            Ok::<(usize, bool), eyre::Report>((total, stopped))
        };

        // Wall-clock backstop: the engine-agnostic guarantee a slow read can't
        // hang the turn (MariaDB ignores `max_execution_time`).
        match tokio::time::timeout(timeout + CLEANUP_SLACK, read).await {
            Ok(Ok((total, stopped))) => {
                if stopped {
                    close(conn).await;
                } else {
                    conn.query_drop("COMMIT").await.ok();
                }
                Ok(total)
            }
            Ok(Err(e)) => {
                close(conn).await;
                Err(e)
            }
            Err(_) => {
                close(conn).await;
                Err(eyre!(
                    "query exceeded the {}ms statement timeout",
                    timeout.as_millis()
                ))
            }
        }
    }

    async fn execute(&self, sql: &str, timeout: Duration) -> Result<ExecOutcome> {
        refuse_session_statement(sql)?;
        let mut conn = self.conn().await?;
        let mut started = false;
        let write = async {
            // Some server settings can't be set inside a transaction.
            if leading_keyword(sql).as_deref() != Some("set") {
                conn.query_drop("START TRANSACTION").await?;
            }
            let run = match one_statement(&mut conn, sql).await {
                Ok(run) => run,
                Err(mysql_async::Error::Server(e)) if e.code == PARSE_ERROR => {
                    return Err(eyre!("{e}. {ONE_STATEMENT}"))
                }
                Err(e) => return Err(e.into()),
            };
            started = true;
            conn.query_drop(run).await?;
            Ok(conn.affected_rows())
        };
        let ran = match tokio::time::timeout(timeout + CLEANUP_SLACK, write).await {
            Ok(ran) => ran,
            Err(_) => Err(eyre!(
                "statement exceeded the {}ms timeout",
                timeout.as_millis()
            )),
        };
        let rows_affected = match ran {
            Ok(rows) => rows,
            Err(e) => {
                close(conn).await;
                return Err(match (started, only_changes_rows(sql)) {
                    (false, _) => e,
                    (true, false) => eyre!("{e}. {MAY_BE_SAVED}"),
                    (true, true) => eyre!("{e}. {MAY_KEEP_ROWS}"),
                });
            }
        };
        // The write is done only once the server says so.
        let commit = conn.query_drop("COMMIT");
        let why = match tokio::time::timeout(timeout + CLEANUP_SLACK, commit).await {
            Ok(Ok(())) => {
                // It may have changed the session in ways the pool's reset
                // keeps, such as its database.
                if !only_changes_rows(sql) {
                    close(conn).await;
                }
                return Ok(ExecOutcome { rows_affected });
            }
            Ok(Err(e)) => format!("the commit failed ({e})"),
            Err(_) => "the database did not answer the commit in time".to_string(),
        };
        close(conn).await;
        Err(eyre!(
            "{why}: whether the write was saved is not known, so check before running it again"
        ))
    }

    fn system_schemas(&self) -> &'static [&'static str] {
        MY_SYSTEM_SCHEMAS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_common_value_kinds() {
        assert_eq!(value_to_json(&MyValue::NULL), Value::Null);
        assert_eq!(value_to_json(&MyValue::Int(-9)), json!(-9));
        assert_eq!(value_to_json(&MyValue::UInt(9)), json!(9));
        assert_eq!(value_to_json(&MyValue::Double(1.5)), json!(1.5));
        // Decimal/text arrives as Bytes; numbers round-trip, codes stay strings.
        assert_eq!(
            value_to_json(&MyValue::Bytes(b"123.45".to_vec())),
            json!(123.45)
        );
        assert_eq!(
            value_to_json(&MyValue::Bytes(b"007".to_vec())),
            json!("007")
        );
        assert_eq!(
            value_to_json(&MyValue::Bytes(b"hello".to_vec())),
            json!("hello")
        );
        assert_eq!(
            value_to_json(&MyValue::Date(2026, 6, 14, 0, 0, 0, 0)),
            json!("2026-06-14")
        );
        assert_eq!(
            value_to_json(&MyValue::Date(2026, 6, 14, 9, 5, 3, 0)),
            json!("2026-06-14 09:05:03")
        );
        assert_eq!(
            value_to_json(&MyValue::Time(true, 0, 2, 3, 4, 0)),
            json!("-02:03:04")
        );
    }

    #[test]
    fn binary_bytes_become_base64() {
        let v = value_to_json(&MyValue::Bytes(vec![0xff, 0xfe, 0x00]));
        assert!(matches!(v, Value::String(_)));
    }

    const LIMIT: Duration = Duration::from_secs(30);

    /// A backend on the server at `WORKFORCE_TEST_MYSQL_URL`. Without one a
    /// test is skipped, but never in CI, which starts one.
    fn test_backend() -> Option<MyBackend> {
        match std::env::var("WORKFORCE_TEST_MYSQL_URL") {
            Ok(url) => Some(MyBackend::new(&url, false, false, true).unwrap()),
            Err(_) if std::env::var_os("CI").is_some() => {
                panic!("WORKFORCE_TEST_MYSQL_URL is unset: the MySQL tests would skip")
            }
            Err(_) => {
                eprintln!("skipped: WORKFORCE_TEST_MYSQL_URL is unset");
                None
            }
        }
    }

    /// The server takes the caller's SQL as one statement, so nothing after a
    /// first one runs.
    #[tokio::test]
    async fn a_read_is_exactly_one_statement() {
        let Some(db) = test_backend() else { return };
        let two = "SELECT 1; SELECT 2";
        assert!(db.query(two, 10, LIMIT).await.is_err(), "query");
        let mut sink = super::super::CollectSink::new(10);
        assert!(db.export(two, LIMIT, &mut sink).await.is_err(), "export");
        assert!(db.explain(two, LIMIT).await.is_err(), "explain");

        let unprepared = "SHOW WARNINGS; SELECT 2";
        assert!(db.query(unprepared, 10, LIMIT).await.is_err(), "unprepared");

        let one = db.query("SELECT 'a;b' AS v; -- done", 10, LIMIT).await;
        assert_eq!(one.unwrap().rows, [["a;b"]]);
    }

    /// A prepared read's rows still arrive as text, so values read as the
    /// server prints them.
    #[tokio::test]
    async fn a_read_keeps_the_servers_text() {
        let Some(db) = test_backend() else { return };
        let sql = "SELECT CAST(1.1 AS FLOAT) AS f, CAST('2026-01-02' AS DATETIME) AS dt, \
                   100.10 AS n, 7 AS i, 'é?' AS s, NULL AS z";
        let read = db.query(sql, 10, LIMIT).await.unwrap();
        assert_eq!(read.columns, ["f", "dt", "n", "i", "s", "z"]);
        assert_eq!(
            read.rows,
            [[
                json!(1.1),
                json!("2026-01-02 00:00:00"),
                json!("100.10"),
                json!(7),
                json!("é?"),
                Value::Null,
            ]]
        );
        // The last can't be prepared.
        for sql in [
            "SHOW DATABASES",
            "EXPLAIN SELECT 1",
            "TABLE mysql.db",
            "SHOW WARNINGS",
        ] {
            db.query(sql, 10, LIMIT).await.expect(sql);
        }
        db.explain("SELECT 1", LIMIT).await.expect("explain");
    }

    /// A write is exactly one statement, saved when it says so, also on a
    /// server that leaves commits to its clients.
    #[tokio::test]
    async fn a_write_is_reported_as_it_was_saved() {
        let Some((url, db)) = own_database("writes").await else {
            return;
        };
        let by_hand =
            OptsBuilder::from_opts(Opts::from_url(&url).unwrap()).setup(vec!["SET autocommit = 0"]);
        let by_hand = MyBackend {
            pool: Pool::new(Opts::from(by_hand)),
            allow_writes: true,
        };
        for db in [&db, &by_hand] {
            db.execute("DROP TABLE IF EXISTS t", LIMIT).await.unwrap();
            db.execute("CREATE TABLE t (v int UNIQUE)", LIMIT)
                .await
                .unwrap();
            let done = db.execute("INSERT INTO t VALUES (1), (2)", LIMIT).await;
            assert_eq!(done.unwrap().rows_affected, 2);

            let two = "INSERT INTO t VALUES (3); INSERT INTO t VALUES (4)";
            let refused = db.execute(two, LIMIT).await.unwrap_err().to_string();
            assert!(refused.contains(ONE_STATEMENT), "{refused}");
            for nothing in ["ROLLBACK", "COMMIT", "SET autocommit = 0"] {
                assert!(db.execute(nothing, LIMIT).await.is_err(), "{nothing}");
            }
            // Refused by the server inside a transaction.
            let setting = "SET GLOBAL read_only = 0";
            db.execute(setting, LIMIT).await.unwrap();
            let failed = "INSERT INTO t VALUES (3), (1)";
            assert!(db.execute(failed, LIMIT).await.is_err());
            assert_eq!(saved(&url).await, [1, 2]);
        }
    }

    /// Schema changes the server can't prepare still run, and a procedure that
    /// commits and then fails is not reported as undone.
    #[tokio::test]
    async fn a_statement_mysql_commits_itself_is_not_called_undone() {
        let Some((url, db)) = own_database("procedures").await else {
            return;
        };
        db.execute("CREATE TABLE t (v int UNIQUE)", LIMIT)
            .await
            .unwrap();
        let procedure = "CREATE PROCEDURE p() BEGIN \
                         INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (1); END";
        db.execute(procedure, LIMIT).await.unwrap();
        for call in ["CALL p()", "CALL`p`()", "# c\nCALL/**/p()"] {
            db.execute("DELETE FROM t", LIMIT).await.unwrap();
            let failed = db.execute(call, LIMIT).await.unwrap_err().to_string();
            assert!(failed.contains(MAY_BE_SAVED), "{call}: {failed}");
            assert_eq!(saved(&url).await, [1]);
        }
    }

    /// A row change that fails on a table without transactions says that
    /// rows may have stayed.
    #[tokio::test]
    async fn a_failed_row_change_says_a_table_without_transactions_keeps_rows() {
        let Some((url, db)) = own_database("myisam").await else {
            return;
        };
        let table = "CREATE TABLE t (v int UNIQUE) ENGINE = MyISAM";
        db.execute(table, LIMIT).await.unwrap();
        db.execute("INSERT INTO t VALUES (1)", LIMIT).await.unwrap();
        let failed = db.execute("INSERT INTO t VALUES (3), (1)", LIMIT).await;
        let failed = failed.unwrap_err().to_string();
        assert!(failed.contains(MAY_KEEP_ROWS), "{failed}");
        assert_eq!(saved(&url).await, [1, 3]);
    }

    /// A commit whose answer is lost is reported as neither done nor undone.
    #[tokio::test]
    async fn a_commit_without_an_answer_is_not_known() {
        let Some((url, db)) = own_database("commits").await else {
            return;
        };
        db.execute("CREATE TABLE t (v int)", LIMIT).await.unwrap();
        let opts = Opts::from_url(&url).unwrap();
        let server = format!("{}:{}", opts.ip_or_hostname(), opts.tcp_port());
        let cut = super::super::tests::cut_at_commit(server).await;
        let cut = OptsBuilder::from_opts(opts)
            .ip_or_hostname(cut.ip().to_string())
            .tcp_port(cut.port())
            .prefer_socket(false);
        let cut = MyBackend {
            pool: Pool::new(Opts::from(cut)),
            allow_writes: true,
        };
        let lost = cut.execute("INSERT INTO t VALUES (1)", LIMIT).await;
        let lost = lost.unwrap_err().to_string();
        assert!(lost.contains("is not known"), "{lost}");
    }

    /// A backend that writes, on a new database named for its test.
    async fn own_database(name: &str) -> Option<(String, MyBackend)> {
        let server = test_backend()?;
        let name = format!("workforce_test_{name}");
        for sql in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            server.execute(&sql, LIMIT).await.unwrap();
        }
        let url = std::env::var("WORKFORCE_TEST_MYSQL_URL").unwrap();
        let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
        let db = MyBackend::new(&url, true, false, true).unwrap();
        Some((url, db))
    }

    /// What `t` holds, as another connection sees it.
    async fn saved(url: &str) -> Vec<i64> {
        let other = MyBackend::new(url, false, false, true).unwrap();
        let read = other.query("SELECT v FROM t ORDER BY v", 10, LIMIT).await;
        let rows = read.unwrap().rows;
        rows.iter().map(|row| row[0].as_i64().unwrap()).collect()
    }
}
