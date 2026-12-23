//! Engine-agnostic database backend: the [`Backend`] trait plus the shared
//! row model, text→JSON decoding, and read-only statement classification.
//!
//! Two backends implement the trait — [`postgres::PgBackend`] for the Postgres
//! family (Postgres, Redshift, Cloud SQL-Postgres, AlloyDB) and
//! [`mysql::MyBackend`] for MySQL / Cloud SQL-MySQL. Engine-specific logic is
//! confined to connection, raw row streaming, and the read-only/timeout SQL
//! dialect; introspection and `EXPLAIN` are shared default methods.

pub mod mysql;
pub mod postgres;

use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use eyre::{eyre, Result};
use regex::Regex;
use serde_json::{json, Value};

use super::config::STAGED_MAX_QUERY_ROWS;

/// A supported database engine. [`Engine::Redshift`] speaks the Postgres wire
/// protocol but is flagged so the backend can prefer the simple/text query path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Postgres,
    Redshift,
    Mysql,
}

impl Engine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Engine::Postgres => "postgres",
            Engine::Redshift => "redshift",
            Engine::Mysql => "mysql",
        }
    }

    pub fn parse(raw: &str) -> Option<Engine> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" | "cloudsql-postgres" | "alloydb" => {
                Some(Engine::Postgres)
            }
            "redshift" => Some(Engine::Redshift),
            "mysql" | "mariadb" | "cloudsql-mysql" => Some(Engine::Mysql),
            _ => None,
        }
    }

    /// Infer the engine from a DSN scheme (`postgres://`, `mysql://`, …).
    pub fn infer_from_dsn(dsn: &str) -> Option<Engine> {
        let scheme = dsn.split("://").next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            "postgres" | "postgresql" => Some(Engine::Postgres),
            "redshift" => Some(Engine::Redshift),
            "mysql" | "mariadb" => Some(Engine::Mysql),
            _ => None,
        }
    }

    /// Whether this engine uses the Postgres driver family.
    pub fn is_postgres_family(&self) -> bool {
        matches!(self, Engine::Postgres | Engine::Redshift)
    }
}

/// A capped, materialized read result (the `database.query` path).
#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    /// Row cells in column order; values are JSON scalars.
    pub rows: Vec<Vec<Value>>,
    /// Whether more rows existed beyond the cap.
    pub truncated: bool,
}

/// Outcome of a write (`database.execute`).
#[derive(Debug, Default, Clone)]
pub struct ExecOutcome {
    pub rows_affected: u64,
}

pub use crate::artifacts::stream::{Flow, RowSink};

/// A [`RowSink`] that materializes up to `cap` rows and stops, recording
/// whether more existed. Backs the shared [`Backend::query`] default so each
/// engine only implements streaming [`Backend::export`].
pub struct CollectSink {
    cap: usize,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    truncated: bool,
}

impl CollectSink {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
        }
    }

    pub fn finish(self) -> QueryResult {
        QueryResult {
            columns: self.columns,
            rows: self.rows,
            truncated: self.truncated,
        }
    }
}

impl RowSink for CollectSink {
    fn columns(&mut self, names: &[String]) -> Result<()> {
        self.columns = names.to_vec();
        Ok(())
    }

    fn push(&mut self, cells: Vec<Value>) -> Result<Flow> {
        if self.rows.len() < self.cap {
            self.rows.push(cells);
            Ok(Flow::Continue)
        } else {
            self.truncated = true;
            Ok(Flow::Stop)
        }
    }
}

/// Introspection scope for the shared [`Backend::introspect`] default.
#[derive(Debug, Clone, Copy)]
pub enum Introspect<'a> {
    Schemas,
    Tables {
        schema: Option<&'a str>,
    },
    Columns {
        schema: Option<&'a str>,
        table: &'a str,
    },
}

#[async_trait]
pub trait Backend: Send + Sync {
    fn engine(&self) -> Engine;
    fn allow_writes(&self) -> bool;

    /// Liveness probe.
    async fn ping(&self) -> Result<()>;

    /// Stream a read-only statement to `sink` without materializing the whole
    /// result, returning the number of rows pushed. Enforced read-only at the
    /// transaction level by the implementation.
    async fn export(
        &self,
        sql: &str,
        timeout: Duration,
        sink: &mut (dyn RowSink + Send),
    ) -> Result<usize>;

    /// Run a read-only statement and return up to `cap` rows, flagging
    /// [`QueryResult::truncated`] when more existed. Shared across engines via
    /// the streaming [`Backend::export`] path.
    async fn query(&self, sql: &str, cap: usize, timeout: Duration) -> Result<QueryResult> {
        let mut sink = CollectSink::new(cap);
        self.export(sql, timeout, &mut sink).await?;
        Ok(sink.finish())
    }

    /// Run one write statement (DDL/DML) in a transaction of its own, and
    /// commit it: `Ok` means the database confirmed the commit, and an error
    /// claims nothing about what was saved unless that is certain. Only
    /// reachable when [`allow_writes`] is set and the caller cleared the admin
    /// + approval gates.
    async fn execute(&self, sql: &str, timeout: Duration) -> Result<ExecOutcome>;

    /// System schemas to exclude from introspection listings.
    fn system_schemas(&self) -> &'static [&'static str];

    async fn explain(&self, sql: &str, timeout: Duration) -> Result<QueryResult> {
        self.query(&format!("EXPLAIN {sql}"), STAGED_MAX_QUERY_ROWS, timeout)
            .await
    }

    async fn introspect(&self, scope: Introspect<'_>, timeout: Duration) -> Result<QueryResult> {
        self.query(
            &self.introspection_sql(scope),
            STAGED_MAX_QUERY_ROWS,
            timeout,
        )
        .await
    }

    fn introspection_sql(&self, scope: Introspect<'_>) -> String {
        match scope {
            Introspect::Schemas => {
                let excluded = quote_list(self.system_schemas());
                format!(
                    "SELECT schema_name FROM information_schema.schemata \
                     WHERE schema_name NOT IN ({excluded}) ORDER BY schema_name"
                )
            }
            Introspect::Tables { schema } => {
                let mut sql = String::from(
                    "SELECT table_schema, table_name, table_type \
                     FROM information_schema.tables WHERE ",
                );
                match schema {
                    Some(s) => sql.push_str(&format!("table_schema = {}", quote_literal(s))),
                    None => sql.push_str(&format!(
                        "table_schema NOT IN ({})",
                        quote_list(self.system_schemas())
                    )),
                }
                sql.push_str(" ORDER BY table_schema, table_name");
                sql
            }
            Introspect::Columns { schema, table } => {
                let mut sql = format!(
                    "SELECT column_name, data_type, is_nullable, ordinal_position \
                     FROM information_schema.columns WHERE table_name = {}",
                    quote_literal(table)
                );
                if let Some(s) = schema {
                    sql.push_str(&format!(" AND table_schema = {}", quote_literal(s)));
                }
                sql.push_str(" ORDER BY ordinal_position");
                sql
            }
        }
    }
}

/// Escape a value for use as a single-quoted SQL string literal.
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn quote_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| quote_literal(v))
        .collect::<Vec<_>>()
        .join(", ")
}

static DECIMAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?\d+\.\d+([eE][+-]?\d+)?$").expect("valid regex"));

/// Decode a text-protocol cell into a JSON scalar. Integers and decimals that
/// round-trip exactly become JSON numbers (so `data.query` can aggregate
/// without casts); everything else — including codes with leading zeros,
/// timestamps, and oversized integers — stays a string.
pub fn text_to_json(cell: Option<&str>) -> Value {
    let Some(s) = cell else {
        return Value::Null;
    };
    if let Ok(i) = s.parse::<i64>() {
        if i.to_string() == s {
            return json!(i);
        }
    }
    if DECIMAL_RE.is_match(s) {
        if let Some(n) = s
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .and_then(serde_json::Number::from_f64)
        {
            // Only emit a JSON number when it reserializes to the input exactly,
            // so a high-precision NUMERIC (or a trailing-zero value like
            // "100.10") stays a lossless string rather than being silently
            // rounded by the f64 round-trip.
            if n.to_string() == s {
                return Value::Number(n);
            }
        }
    }
    Value::String(s.to_string())
}

/// Strip leading SQL comments/whitespace and return the first keyword lowercased.
fn leading_keyword(sql: &str) -> Option<String> {
    first_words(sql).next()
}

/// The words of `sql` after any leading comments, lowercased. The first is
/// [`COMMENT`] for a comment the servers don't all end alike, and a sign for a
/// statement that starts with one.
fn first_words(sql: &str) -> impl Iterator<Item = String> + '_ {
    let mut rest = sql.trim_start();
    let mut first = None;
    loop {
        // Only MySQL has `#` comments; elsewhere no statement starts with one.
        if rest.starts_with("--") || rest.starts_with('#') {
            let (comment, r) = rest.split_once('\n').unwrap_or((rest, ""));
            // Postgres ends it at a lone carriage return too.
            if comment.trim_end().contains('\r') {
                first = Some(COMMENT.to_string());
                break;
            }
            rest = r.trim_start();
        } else if let Some(after) = rest.strip_prefix("/*") {
            let (comment, r) = after.split_once("*/").unwrap_or((after, ""));
            // MySQL and MariaDB run what is inside `/*! … */` and `/*M! … */`,
            // and only Postgres nests comments.
            if ["!", "M!"].iter().any(|c| comment.starts_with(c)) || comment.contains("/*") {
                first = Some(COMMENT.to_string());
                break;
            }
            rest = r.trim_start();
        } else {
            break;
        }
    }
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    let sign = rest.chars().next().filter(|c| !c.is_alphabetic());
    let words = rest
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '@')))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase());
    first.or(sign.map(String::from)).into_iter().chain(words)
}

/// Stands for the first word of a statement whose leading comment may be run.
const COMMENT: &str = "/*";

/// What a caller is told of a statement that starts with a [`COMMENT`].
const UNCLEAR_COMMENT: &str = "nothing ran: the comment this statement starts with is one that \
    databases read differently (executable, nested, or with a lone carriage return). Send it \
    without the comment.";

const READ_KEYWORDS: &[&str] = &["select", "with", "explain", "show", "values", "table"];

/// Reject statements that don't start as a read. It looks at the first keyword
/// alone, so it can't tell a data-modifying CTE or several statements from a
/// read: each backend has the server take exactly one statement, in a read-only
/// transaction. That one statement must still not be one that ends the
/// transaction, which on MySQL only this check refuses (a `CALL`, say). The
/// least-privilege database role is the real boundary.
pub fn classify_read_only(sql: &str) -> Result<()> {
    match leading_keyword(sql) {
        Some(kw) if READ_KEYWORDS.contains(&kw.as_str()) => Ok(()),
        Some(kw) if kw == COMMENT => Err(eyre!(UNCLEAR_COMMENT)),
        Some(kw) => Err(eyre!(
            "database.query runs read-only statements; '{kw}' is not allowed. \
             Use database.execute for writes (requires an admin + a writable instance)."
        )),
        None => Err(eyre!("empty SQL statement")),
    }
}

/// What a caller is told when the database can't parse its SQL as one statement.
pub const ONE_STATEMENT: &str =
    "If this was several statements, none of them ran: each call takes exactly one.";

/// Statements that only steer the session or the transaction, each with the
/// words after it that make it a change to the server.
const SESSION_KEYWORDS: &[(&str, &[&str])] = &[
    ("begin", &["not atomic"]),
    ("start", &["replica", "slave", "group_replication"]),
    ("commit", &[]),
    ("end", &[]),
    ("rollback", &[]),
    ("abort", &[]),
    ("savepoint", &[]),
    ("release", &[]),
    ("xa", &[]),
    ("prepare", &[]),
    ("deallocate", &[]),
    (
        "set",
        &[
            "global",
            "@@global",
            "persist",
            "@@persist",
            "persist_only",
            "@@persist_only",
            "password",
            "default",
            "statement",
        ],
    ),
    (
        "reset",
        &["persist", "replica", "slave", "master", "binary"],
    ),
    ("use", &[]),
    ("lock", &[]),
    ("unlock", &[]),
];

/// Refuse a statement that only steers the session or the transaction, so that
/// it is never reported as a change: `database.execute` runs one statement in
/// a transaction it commits.
pub fn refuse_session_statement(sql: &str) -> Result<()> {
    let mut words = first_words(sql);
    let word = words.next().ok_or_else(|| eyre!("empty SQL statement"))?;
    if word == COMMENT {
        return Err(eyre!(UNCLEAR_COMMENT));
    }
    let steers = |word: &str| SESSION_KEYWORDS.iter().find(|(kw, _)| *kw == word);
    let Some((_, changes)) = steers(&word) else {
        return Ok(());
    };
    let rest: Vec<String> = words.collect();
    let is_change = changes.iter().any(|change| {
        change
            .split(' ')
            .eq(rest.iter().take(change.split(' ').count()))
    });
    // MariaDB's `SET STATEMENT … FOR` runs the statement after it.
    let runs = rest.iter().skip_while(|w| *w != "for").nth(1);
    let runs_steering =
        rest.first().is_some_and(|w| w == "statement") && runs.is_some_and(|w| steers(w).is_some());
    if is_change && !runs_steering {
        return Ok(());
    }
    Err(eyre!(
        "nothing ran: database.execute doesn't take this '{word}' statement. Each call runs one \
         statement in a transaction that is committed for you, so send only the statement that \
         makes the change."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A way to `server` that closes both ends when a client sends its
    /// `COMMIT`, which the server never sees.
    pub(super) async fn cut_at_commit(server: String) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = tokio::net::TcpStream::connect(&server).await.unwrap();
                tokio::spawn(async move {
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_server, mut to_server) = server.into_split();
                    let forward = async {
                        let mut sent = vec![0; 64 * 1024];
                        while let Ok(n @ 1..) = from_client.read(&mut sent).await {
                            if sent[..n].windows(6).any(|w| w == b"COMMIT") {
                                break;
                            }
                            to_server.write_all(&sent[..n]).await.unwrap();
                        }
                    };
                    tokio::select! {
                        () = forward => {}
                        _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
                    }
                });
            }
        });
        address
    }

    #[test]
    fn engine_parse_and_infer() {
        assert_eq!(Engine::parse("postgresql"), Some(Engine::Postgres));
        assert_eq!(Engine::parse("Redshift"), Some(Engine::Redshift));
        assert_eq!(Engine::parse("mariadb"), Some(Engine::Mysql));
        assert_eq!(Engine::parse("oracle"), None);
        assert_eq!(
            Engine::infer_from_dsn("postgres://u@h/db"),
            Some(Engine::Postgres)
        );
        assert_eq!(
            Engine::infer_from_dsn("mysql://u@h/db"),
            Some(Engine::Mysql)
        );
        assert!(Engine::Redshift.is_postgres_family());
        assert!(!Engine::Mysql.is_postgres_family());
    }

    #[test]
    fn text_decoding_preserves_types_and_codes() {
        assert_eq!(text_to_json(None), Value::Null);
        assert_eq!(text_to_json(Some("42")), json!(42));
        assert_eq!(text_to_json(Some("-7")), json!(-7));
        assert_eq!(text_to_json(Some("3.5")), json!(3.5));
        // Decimals stay lossless: trailing zeros and high-precision values that
        // don't round-trip through f64 remain strings.
        assert_eq!(text_to_json(Some("100.10")), json!("100.10"));
        assert_eq!(
            text_to_json(Some("123.456789012345678")),
            json!("123.456789012345678")
        );
        assert_eq!(text_to_json(Some("007")), json!("007"));
        assert_eq!(text_to_json(Some("+5")), json!("+5"));
        assert_eq!(text_to_json(Some("2026-06-14")), json!("2026-06-14"));
        assert_eq!(text_to_json(Some("hello")), json!("hello"));
        // Oversized integers stay strings (lossless).
        assert_eq!(
            text_to_json(Some("123456789012345678901234")),
            json!("123456789012345678901234")
        );
    }

    #[test]
    fn classify_accepts_reads_and_rejects_writes() {
        assert!(classify_read_only("SELECT 1").is_ok());
        assert!(classify_read_only("  with t as (select 1) select * from t").is_ok());
        assert!(classify_read_only("-- a comment\nSELECT 1").is_ok());
        assert!(classify_read_only("/* c */ EXPLAIN SELECT 1").is_ok());
        assert!(classify_read_only("(SELECT 1)").is_ok());
        assert!(classify_read_only("DELETE FROM t").is_err());
        assert!(classify_read_only("update t set x=1").is_err());
        assert!(classify_read_only("DROP TABLE t").is_err());
        assert!(classify_read_only("CALL p()").is_err());
        assert!(classify_read_only("`select`: BEGIN END").is_err());
        // MySQL and MariaDB run what is in these.
        assert!(classify_read_only("/*! SELECT 1 */ SELECT 1").is_err());
        assert!(classify_read_only("/* c */ /*M! SELECT 1 */ SELECT 1").is_err());
        assert!(classify_read_only("   ").is_err());
    }

    #[test]
    fn a_statement_that_saves_nothing_by_itself_is_refused() {
        for sql in [
            "COMMIT",
            "rollback;",
            "START TRANSACTION",
            "/* c */ BEGIN",
            "SET autocommit = 0",
            "SET SESSION sql_mode = ''",
            "/*! COMMIT */",
            "/* /* */ insert */ ROLLBACK",
            "# c\nCOMMIT",
            "ROLLBACK/**/",
            "SET/**/autocommit=0",
            "SET password_encryption = 'md5'",
            "PREPARE TRANSACTION 'x'",
            "BEGIN NOT DEFERRABLE",
            "SET STATEMENT max_statement_time=5 FOR ROLLBACK",
            "-- c\rCOMMIT\nAND CHAIN",
            "",
        ] {
            assert!(refuse_session_statement(sql).is_err(), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "WITH a AS (SELECT 1) DELETE FROM t",
            "-- c\r\nDELETE FROM t",
            "CREATE TABLE commits (v int)",
            "SET GLOBAL max_connections = 9",
            "SET @@GLOBAL.max_connections = 9",
            "SET PASSWORD FOR u = 'x'",
            "SET DEFAULT ROLE NONE TO u",
            "SET STATEMENT max_statement_time=5 FOR INSERT INTO t VALUES (1)",
            "RESET PERSIST",
            "BEGIN NOT ATOMIC INSERT INTO t VALUES (1); END",
        ] {
            assert!(refuse_session_statement(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn quote_literal_escapes_quotes() {
        assert_eq!(quote_literal("a'b"), "'a''b'");
        assert_eq!(quote_literal("plain"), "'plain'");
    }

    #[test]
    fn introspection_sql_excludes_system_schemas() {
        struct Pg;
        #[async_trait]
        impl Backend for Pg {
            fn engine(&self) -> Engine {
                Engine::Postgres
            }
            fn allow_writes(&self) -> bool {
                false
            }
            async fn ping(&self) -> Result<()> {
                Ok(())
            }
            async fn query(&self, _: &str, _: usize, _: Duration) -> Result<QueryResult> {
                Ok(QueryResult::default())
            }
            async fn export(
                &self,
                _: &str,
                _: Duration,
                _: &mut (dyn RowSink + Send),
            ) -> Result<usize> {
                Ok(0)
            }
            async fn execute(&self, _: &str, _: Duration) -> Result<ExecOutcome> {
                Ok(ExecOutcome::default())
            }
            fn system_schemas(&self) -> &'static [&'static str] {
                &["pg_catalog", "information_schema"]
            }
        }
        let sql = Pg.introspection_sql(Introspect::Columns {
            schema: Some("public"),
            table: "users",
        });
        assert!(sql.contains("table_name = 'users'"));
        assert!(sql.contains("table_schema = 'public'"));
        let schemas = Pg.introspection_sql(Introspect::Schemas);
        assert!(schemas.contains("'pg_catalog'"));
    }
}
