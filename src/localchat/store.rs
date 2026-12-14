//! The database seam: a [`Store`] runs the SQL the chat service writes.
//!
//! The service writes portable SQL with `?` placeholders and `{p}` for the
//! table prefix, and rewrites both for the [`Dialect`] before it reaches the
//! store, so a store only binds [`Arg`]s and decodes [`Col`]umns. The sqlx
//! features ship stores for PostgreSQL, MySQL / MariaDB and SQLite pools;
//! framework packages (such as Laravel Rust's) implement it over the
//! framework's own connection so chat writes join the app's transactions.

use std::future::Future;

pub use jiff::Timestamp;

/// The SQL dialect of a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Postgres,
    /// MySQL 8 and MariaDB 10.6+.
    MySql,
}

impl Dialect {
    /// Parses `sqlite`, `postgres` / `pgsql` / `postgresql`, `mysql` / `mariadb`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sqlite" | "sqlite3" => Some(Self::Sqlite),
            "postgres" | "postgresql" | "pgsql" | "pg" => Some(Self::Postgres),
            "mysql" | "mariadb" => Some(Self::MySql),
            _ => None,
        }
    }

    /// Rewrites `?` placeholders to `$n` for PostgreSQL. The service's SQL
    /// never holds a literal question mark.
    pub(crate) fn rebind(self, sql: &str) -> String {
        if self != Self::Postgres {
            return sql.to_string();
        }
        let mut out = String::with_capacity(sql.len() + 8);
        let mut n = 0;
        for c in sql.chars() {
            if c == '?' {
                n += 1;
                out.push('$');
                out.push_str(&n.to_string());
            } else {
                out.push(c);
            }
        }
        out
    }
}

/// A bound value. Nulls are typed, because PostgreSQL drivers send a type
/// with every parameter.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Int(Option<i64>),
    Text(Option<String>),
    /// A UTC instant, for timestamp columns (microsecond precision).
    Time(Option<Timestamp>),
    /// JSON text, for JSON / JSONB columns.
    Json(Option<String>),
}

impl From<i64> for Arg {
    fn from(v: i64) -> Self {
        Arg::Int(Some(v))
    }
}
impl From<Option<i64>> for Arg {
    fn from(v: Option<i64>) -> Self {
        Arg::Int(v)
    }
}
impl From<&str> for Arg {
    fn from(v: &str) -> Self {
        Arg::Text(Some(v.to_string()))
    }
}
impl From<String> for Arg {
    fn from(v: String) -> Self {
        Arg::Text(Some(v))
    }
}
impl From<&String> for Arg {
    fn from(v: &String) -> Self {
        Arg::Text(Some(v.clone()))
    }
}
impl From<Option<String>> for Arg {
    fn from(v: Option<String>) -> Self {
        Arg::Text(v)
    }
}
impl From<Timestamp> for Arg {
    fn from(v: Timestamp) -> Self {
        Arg::Time(Some(v))
    }
}
impl From<Option<Timestamp>> for Arg {
    fn from(v: Option<Timestamp>) -> Self {
        Arg::Time(v)
    }
}

/// How to decode a selected column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    /// Any integer column (decode as i64).
    Int,
    Text,
    /// A timestamp column holding UTC.
    Time,
    /// A JSON column, decoded to its JSON text.
    Json,
}

/// A decoded value.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Text(String),
    Time(Timestamp),
}

impl Cell {
    pub(crate) fn int(&self) -> i64 {
        match self {
            Cell::Int(v) => *v,
            Cell::Text(s) => s.parse().unwrap_or(0),
            _ => 0,
        }
    }
    pub(crate) fn opt_int(&self) -> Option<i64> {
        match self {
            Cell::Null => None,
            c => Some(c.int()),
        }
    }
    pub(crate) fn text(&self) -> String {
        self.opt_text().unwrap_or_default()
    }
    pub(crate) fn opt_text(&self) -> Option<String> {
        match self {
            Cell::Text(s) => Some(s.clone()),
            Cell::Int(v) => Some(v.to_string()),
            Cell::Time(t) => Some(t.to_string()),
            Cell::Null => None,
        }
    }
    pub(crate) fn time(&self) -> Option<Timestamp> {
        match self {
            Cell::Time(t) => Some(*t),
            Cell::Text(s) => parse_time(s),
            _ => None,
        }
    }
}

/// Parses the timestamp text drivers return (`2026-12-12 03:04:05.123456`,
/// with `T` and/or an offset), reading zone-less text as UTC.
pub fn parse_time(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(t) = s.parse::<Timestamp>() {
        return Some(t);
    }
    let civil: jiff::civil::DateTime = s.replacen(' ', "T", 1).parse().ok()?;
    jiff::tz::Offset::UTC.to_timestamp(civil).ok()
}

/// Formats an instant as zone-less UTC text with six fraction digits, which
/// sorts correctly as text (used for SQLite).
pub fn format_time(t: Timestamp) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// A database error. `unique` marks unique-constraint violations, which the
/// service turns into idempotent answers.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DbError {
    pub unique: bool,
    pub message: String,
}

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            unique: false,
            message: message.into(),
        }
    }
    pub fn unique(message: impl Into<String>) -> Self {
        Self {
            unique: true,
            message: message.into(),
        }
    }
}

/// Runs statements on a connection or inside a transaction.
pub trait Exec: Send {
    /// Runs a SELECT and decodes each row's columns as `cols`.
    fn query(
        &mut self,
        sql: String,
        args: Vec<Arg>,
        cols: &'static [Col],
    ) -> impl Future<Output = Result<Vec<Vec<Cell>>, DbError>> + Send;

    /// Runs a write and returns the number of affected rows.
    fn execute(
        &mut self,
        sql: String,
        args: Vec<Arg>,
    ) -> impl Future<Output = Result<u64, DbError>> + Send;
}

/// A transaction: dropping it without [`Transaction::commit`] rolls back.
pub trait Transaction: Exec {
    fn commit(self) -> impl Future<Output = Result<(), DbError>> + Send;
}

/// The app's database, as the chat service uses it.
///
/// Every change is written in one transaction together with its outbox
/// rows. The first write of each transaction bumps the conversation row,
/// which takes its row lock (the database write lock on SQLite), so SQLite
/// stores should begin transactions with `BEGIN IMMEDIATE`.
pub trait Store: Send + Sync + 'static {
    type Conn<'a>: Exec
    where
        Self: 'a;
    type Tx<'a>: Transaction
    where
        Self: 'a;

    fn dialect(&self) -> Dialect;
    /// A connection for reads and single writes outside a transaction.
    fn conn(&self) -> Self::Conn<'_>;
    fn begin(&self) -> impl Future<Output = Result<Self::Tx<'_>, DbError>> + Send;
}
