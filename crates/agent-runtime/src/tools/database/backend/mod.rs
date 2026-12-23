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

/// The first keyword of `sql`, lowercased, after any comments and opening
/// parentheses: [`COMMENT`] for a comment the servers don't all read alike,
/// and the first character of a statement that doesn't start with a word.
fn leading_keyword(sql: &str) -> Option<String> {
    let scanned = scan(sql);
    let first = scanned.tokens.into_iter().find(|t| t != "(")?;
    match first.chars().next() {
        Some(c) if c.is_alphabetic() || first == COMMENT => Some(first),
        Some(c) => Some(c.to_string()),
        None => None,
    }
}

/// SQL text as the checks here read it.
struct Scanned {
    /// Lowercased words, and each other character as a token of its own.
    /// Comments are left out, and quoted text is one token, its opening
    /// quote. [`COMMENT`] stands for a comment the servers don't all read
    /// alike, when nothing comes before it.
    tokens: Vec<String>,
    /// Whether the text has such a comment anywhere, or a `--` without a
    /// space after it.
    unclear: bool,
    /// How many tokens come before each of those.
    unclear_at: Vec<usize>,
    /// Whether MySQL may read more of the text as statement than is scanned
    /// here: an executable comment, or `--` without a space after it, which
    /// MySQL doesn't take as a comment.
    runs_more: bool,
}

fn scan(sql: &str) -> Scanned {
    let mut tokens = Vec::new();
    let mut unclear = false;
    let mut unclear_at = Vec::new();
    let mut runs_more = false;
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if c.is_whitespace() {
            rest = &rest[c.len_utf8()..];
        } else if rest.starts_with("--") || c == '#' {
            // Only MySQL has `#` comments; elsewhere no statement starts with
            // one, and in Postgres it is an operator.
            let (comment, after) = rest.split_once('\n').unwrap_or((rest, ""));
            // Postgres ends it at a lone carriage return too, and MySQL takes
            // `--` as a comment only before a space.
            let spaced = !comment.starts_with("--")
                || comment[2..].chars().next().is_none_or(char::is_whitespace);
            if comment.trim_end().contains('\r') {
                found_unclear(&mut tokens, &mut unclear, &mut unclear_at);
            } else if !spaced {
                // At the start of a statement MySQL can only refuse it, so it
                // doesn't stand for the first word.
                unclear = true;
                unclear_at.push(tokens.len());
            }
            runs_more |= !spaced;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("/*") {
            let (comment, after) = after.split_once("*/").unwrap_or((after, ""));
            // MySQL and MariaDB run what is inside `/*! … */` and `/*M! … */`,
            // and only Postgres nests comments.
            let runs = ["!", "M!"].iter().any(|c| comment.starts_with(c));
            if runs || comment.contains("/*") {
                found_unclear(&mut tokens, &mut unclear, &mut unclear_at);
            }
            runs_more |= runs;
            rest = after;
        } else if matches!(c, '\'' | '"' | '`') {
            let mut end = rest.len();
            let mut chars = rest.char_indices().skip(1).peekable();
            while let Some((i, d)) = chars.next() {
                // MySQL's escape; Postgres reads it so only in `E'…'`, which
                // matters to nothing checked here.
                if d == '\\' {
                    chars.next();
                } else if d == c {
                    // A doubled quote stands for itself.
                    if chars.peek().is_some_and(|&(_, e)| e == c) {
                        chars.next();
                    } else {
                        end = i + 1;
                        break;
                    }
                }
            }
            tokens.push(c.to_string());
            rest = &rest[end..];
        } else if is_word_char(c) {
            let end = rest.find(|c| !is_word_char(c)).unwrap_or(rest.len());
            tokens.push(rest[..end].to_lowercase());
            rest = &rest[end..];
        } else {
            tokens.push(c.to_string());
            rest = &rest[c.len_utf8()..];
        }
    }
    Scanned {
        tokens,
        unclear,
        unclear_at,
        runs_more,
    }
}

fn found_unclear(tokens: &mut Vec<String>, unclear: &mut bool, at: &mut Vec<usize>) {
    *unclear = true;
    at.push(tokens.len());
    // Opening parentheses don't make a statement's first word.
    if tokens.iter().all(|t| t == "(") {
        tokens.push(COMMENT.to_string());
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '@')
}

/// Stands for the first word of a statement whose leading comment may be run.
const COMMENT: &str = "/*";

/// What a caller is told of a statement with a [`COMMENT`] where it matters.
const UNCLEAR_COMMENT: &str = "nothing ran: this statement has a comment that databases read \
    differently (executable, nested, or with a lone carriage return). Send it without the comment.";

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

/// Whether MySQL may read `sql` as more than one statement: a `;` before its
/// end, outside quoted text and comments, or text this can't read as MySQL
/// does. The server decides that itself; this is for the one path where a
/// statement goes as it stands.
pub fn may_be_several(sql: &str) -> bool {
    let Scanned {
        mut tokens,
        runs_more,
        ..
    } = scan(sql);
    while tokens.last().is_some_and(|t| t == ";") {
        tokens.pop();
    }
    runs_more || tokens.iter().any(|t| t == ";")
}

/// Statements that save nothing by themselves (they steer the session or the
/// transaction, run a prepared statement, or only read), each with the words
/// right after it that make it a change to the server.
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
    ("execute", &[]),
    ("deallocate", &[]),
    ("declare", &[]),
    ("fetch", &[]),
    ("move", &[]),
    ("close", &[]),
    ("discard", &[]),
    ("listen", &[]),
    ("unlisten", &[]),
    ("show", &[]),
    ("describe", &[]),
    ("desc", &[]),
    ("help", &[]),
    ("handler", &[]),
    ("get", &[]),
    ("check", &[]),
    ("checksum", &[]),
    ("load", &["data", "xml"]),
    (
        "set",
        &[
            GLOBAL_SET[0],
            GLOBAL_SET[1],
            GLOBAL_SET[2],
            GLOBAL_SET[3],
            GLOBAL_SET[4],
            GLOBAL_SET[5],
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

/// The words after `SET` that make it a change to the server's settings.
const GLOBAL_SET: [&str; 6] = [
    "global",
    "@@global",
    "persist",
    "@@persist",
    "persist_only",
    "@@persist_only",
];

/// Refuse a statement that saves nothing by itself, so that it is never
/// reported as a change: `database.execute` runs one statement in a
/// transaction it commits.
pub fn refuse_session_statement(sql: &str) -> Result<()> {
    let word = leading_keyword(sql).ok_or_else(|| eyre!("empty SQL statement"))?;
    if word == COMMENT {
        return Err(eyre!(UNCLEAR_COMMENT));
    }
    let Scanned {
        tokens,
        unclear,
        unclear_at,
        ..
    } = scan(sql);
    let start = tokens.iter().position(|t| *t == word).unwrap_or(0) + 1;
    let rest = &tokens[start..];
    // A temporary table lasts only as long as its session, which ends with
    // the call. What kind of object it is comes before the first word that
    // isn't one of these, and a comment before that may hide one.
    if matches!(word.as_str(), "create" | "drop") {
        let modifiers = ["or", "replace", "global", "local", "temp", "temporary"];
        let kind = start
            + rest
                .iter()
                .take_while(|w| modifiers.contains(&w.as_str()))
                .count();
        if unclear_at.iter().any(|at| (start..=kind).contains(at)) {
            return Err(eyre!(UNCLEAR_COMMENT));
        }
    }
    let temporary = match word.as_str() {
        "create" => rest
            .iter()
            .find(|w| !matches!(w.as_str(), "or" | "replace" | "global" | "local"))
            .is_some_and(|w| w == "temp" || w == "temporary"),
        "drop" => rest.first().is_some_and(|w| w == "temporary"),
        _ => false,
    };
    if temporary {
        return Err(eyre!(
            "nothing ran: a temporary table would end with this call's session, so \
             database.execute doesn't take one."
        ));
    }
    if !steers(&word) {
        return Ok(());
    }
    // A comment one server runs and another skips can turn it into a change,
    // or a change into what saves nothing.
    if unclear {
        return Err(eyre!(UNCLEAR_COMMENT));
    }
    // MariaDB's `SET STATEMENT … FOR` runs the statement after it. Any `FOR`
    // may be that one.
    let runs_steering = rest.first().is_some_and(|w| w == "statement")
        && rest.iter().enumerate().any(|(i, w)| {
            w == "for"
                && rest
                    .get(i + 1)
                    .is_some_and(|next| steers(next) && !is_change(next, &rest[i + 2..]))
        });
    // A server setting is set alone, so that nothing that only steers the
    // session can come with it (`SET GLOBAL x = 1, autocommit = 0`).
    if word == "set"
        && rest
            .first()
            .is_some_and(|w| GLOBAL_SET.contains(&w.as_str()))
    {
        let mut depth = 0i32;
        for token in rest {
            match token.as_str() {
                "(" => depth += 1,
                ")" => depth -= 1,
                "," if depth == 0 => {
                    return Err(eyre!(
                        "nothing ran: database.execute sets one server setting per call. Send \
                         each setting in a call of its own."
                    ))
                }
                _ => {}
            }
        }
    }
    if is_change(&word, rest) && !runs_steering {
        return Ok(());
    }
    Err(eyre!(
        "nothing ran: database.execute doesn't take this '{word}' statement. Each call runs one \
         statement in a transaction that is committed for you, so send only the statement that \
         makes the change."
    ))
}

/// Whether `word` is one of [`SESSION_KEYWORDS`].
fn steers(word: &str) -> bool {
    SESSION_KEYWORDS.iter().any(|(kw, _)| *kw == word)
}

/// Whether the statement that starts with `word`, followed by `rest`, changes
/// something though `word` is one of [`SESSION_KEYWORDS`].
fn is_change(word: &str, rest: &[String]) -> bool {
    let Some((_, changes)) = SESSION_KEYWORDS.iter().find(|(kw, _)| *kw == word) else {
        return false;
    };
    changes.iter().any(|change| {
        let words: Vec<&str> = change.split(' ').collect();
        let matched = words
            .iter()
            .copied()
            .eq(rest.iter().take(words.len()).map(String::as_str));
        // `global.x` is a setting of Postgres's own, set for the session;
        // MySQL's `@@global.x` is the server's.
        let dotted = rest.get(words.len()).is_some_and(|t| t == ".");
        matched && (!dotted || change.starts_with("@@"))
    })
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
        assert!(classify_read_only("(/*! SELECT 1 */ SELECT 1)").is_err());
        assert!(classify_read_only("--note\nSELECT 1").is_ok());
        assert!(classify_read_only("(--x\nSELECT 1)").is_ok());
        assert!(classify_read_only("-----\nSELECT 1").is_ok());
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
            // Words in comments and quoted text aren't the statement's.
            "SET /* global */ autocommit = 0",
            "SET -- global\n search_path = x",
            "SET # global\n autocommit = 0",
            "SET 'global' autocommit = 0",
            "BEGIN /* not atomic */",
            "START /* replica */ TRANSACTION",
            "RESET /* persist */ ALL",
            "SET STATEMENT max_statement_time=5 FOR /* insert */ COMMIT",
            "SET STATEMENT max_statement_time=5 /* for */ FOR ROLLBACK",
            "SET STATEMENT max_statement_time=5 FOR SET autocommit = 0",
            // A comment one server runs, anywhere in it.
            "SET /*! GLOBAL */ autocommit = 0",
            "SET GLOBAL /*! , autocommit = 0 */ max_connections = 9",
            "SET GLOBAL max_connections = 100, autocommit = 0",
            "SET @@GLOBAL.max_connections = 9, @@session.autocommit = 0",
            "EXECUTE IMMEDIATE 'ROLLBACK'",
            "EXECUTE p",
            "DISCARD ALL",
            "LISTEN x",
            "UNLISTEN *",
            "LOAD 'auto_explain'",
            "SHOW search_path",
            "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
            "FETCH c",
            "MOVE c",
            "CLOSE c",
            "DESCRIBE t",
            "DESC t",
            "HANDLER t OPEN",
            "GET DIAGNOSTICS @n = NUMBER",
            "CHECK TABLE t",
            "SET global.x = '1'",
            "SET statement.x = 1",
            "RESET master.x",
            "CREATE TEMPORARY TABLE t (v int)",
            "CREATE TEMP TABLE t (v int)",
            "CREATE GLOBAL TEMPORARY TABLE t (v int)",
            "DROP TEMPORARY TABLE t",
            "SET --global\n autocommit = 0",
            "CREATE /*! TEMPORARY */ TABLE t (v int)",
            "CREATE /* /* */ */ TEMPORARY TABLE t (v int)",
            "DROP /*! TEMPORARY */ TABLE t",
            "--x\nCREATE /*! TEMPORARY */ TABLE t (v int)",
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
            "LOAD DATA INFILE 'f' INTO TABLE t",
            "SET GLOBAL sql_mode = 'A,B'",
            "SET GLOBAL max_connections = GREATEST(1, 2)",
            "SET PERSIST /* c */ max_connections = 9",
            "LOAD DATA INFILE '/x.csv' INTO TABLE t FIELDS TERMINATED BY '\\t' ESCAPED BY '\\\\'",
            "SET PASSWORD = 'a\\\\b'",
            "SET STATEMENT max_statement_time=5 FOR LOAD DATA INFILE 'f' INTO TABLE t",
            "CREATE TABLE temporary_things (v int)",
            "DROP TABLE t",
            "--fix prices\nUPDATE t SET p = 1",
            "--------\n-- Migration\n--------\nCREATE TABLE x (v int)",
            "CREATE TABLE t (v int) /*!50100 PARTITION BY HASH (v) */",
            "INSERT INTO t VALUES ('--x', '#y', '/*! z */', 'a\\\\b') --note",
        ] {
            assert!(refuse_session_statement(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn several_statements_are_seen_outside_quotes_and_comments() {
        assert!(may_be_several("SELECT 1; SELECT 2"));
        assert!(may_be_several("EXPLAIN SELECT 1 /*! ; SELECT 2 */"));
        assert!(may_be_several("SELECT 1--1; SELECT 2"));
        assert!(!may_be_several("SELECT 'a\\'; SELECT 2 -- '"));
        assert!(!may_be_several("SELECT 'a;b', `c;d` -- e;f"));
        assert!(!may_be_several("DROP PROCEDURE IF EXISTS p;"));
        assert!(!may_be_several("SELECT /* /* */ 1"));
        assert!(!may_be_several("EXPLAIN FOR CONNECTION 1"));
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
