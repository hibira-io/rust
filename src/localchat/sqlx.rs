//! [`Store`]s for sqlx pools.

use chrono::NaiveDateTime;
use jiff::Timestamp;
use sqlx::{AssertSqlSafe, Row as _};

use super::store::{Arg, Cell, Col, DbError, Dialect, Exec, Store, Transaction};

/// A [`Store`] over a sqlx pool: `SqlxStore::new(PgPool)`, `MySqlPool` or
/// `SqlitePool` (SQLite transactions begin with `BEGIN IMMEDIATE`).
#[derive(Debug, Clone)]
pub struct SqlxStore<DB: sqlx::Database> {
    pool: sqlx::Pool<DB>,
}

impl<DB: sqlx::Database> SqlxStore<DB> {
    pub fn new(pool: sqlx::Pool<DB>) -> Self {
        Self { pool }
    }
    pub fn pool(&self) -> &sqlx::Pool<DB> {
        &self.pool
    }
}

/// A pooled connection of a [`SqlxStore`].
pub struct PoolExec<'a, DB: sqlx::Database>(&'a sqlx::Pool<DB>);
/// A transaction of a [`SqlxStore`].
pub struct TxExec<DB: sqlx::Database>(sqlx::Transaction<'static, DB>);

fn db_err(e: sqlx::Error) -> DbError {
    let unique = e
        .as_database_error()
        .is_some_and(|d| d.is_unique_violation());
    DbError {
        unique,
        message: e.to_string(),
    }
}

fn naive(t: Timestamp) -> NaiveDateTime {
    chrono::DateTime::from_timestamp_micros(t.as_microsecond())
        .unwrap_or_default()
        .naive_utc()
}

fn from_naive(t: NaiveDateTime) -> Option<Timestamp> {
    Timestamp::from_microsecond(t.and_utc().timestamp_micros()).ok()
}

fn json_value(s: String) -> serde_json::Value {
    serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)
}

macro_rules! sqlx_store {
    ($feature:literal, $db:ty, $dialect:expr, $begin:expr, $bind:ident, $decode:ident) => {
        #[cfg(feature = $feature)]
        impl Exec for PoolExec<'_, $db> {
            async fn query(
                &mut self,
                sql: String,
                args: Vec<Arg>,
                cols: &'static [Col],
            ) -> Result<Vec<Vec<Cell>>, DbError> {
                let mut q = sqlx::query(AssertSqlSafe(sql));
                for a in args {
                    q = $bind(q, a);
                }
                let rows = q.fetch_all(self.0).await.map_err(db_err)?;
                rows.iter().map(|r| $decode(r, cols)).collect()
            }
            async fn execute(&mut self, sql: String, args: Vec<Arg>) -> Result<u64, DbError> {
                let mut q = sqlx::query(AssertSqlSafe(sql));
                for a in args {
                    q = $bind(q, a);
                }
                Ok(q.execute(self.0).await.map_err(db_err)?.rows_affected())
            }
        }

        #[cfg(feature = $feature)]
        impl Exec for TxExec<$db> {
            async fn query(
                &mut self,
                sql: String,
                args: Vec<Arg>,
                cols: &'static [Col],
            ) -> Result<Vec<Vec<Cell>>, DbError> {
                let mut q = sqlx::query(AssertSqlSafe(sql));
                for a in args {
                    q = $bind(q, a);
                }
                let rows = q.fetch_all(&mut *self.0).await.map_err(db_err)?;
                rows.iter().map(|r| $decode(r, cols)).collect()
            }
            async fn execute(&mut self, sql: String, args: Vec<Arg>) -> Result<u64, DbError> {
                let mut q = sqlx::query(AssertSqlSafe(sql));
                for a in args {
                    q = $bind(q, a);
                }
                Ok(q.execute(&mut *self.0)
                    .await
                    .map_err(db_err)?
                    .rows_affected())
            }
        }

        #[cfg(feature = $feature)]
        impl Transaction for TxExec<$db> {
            async fn commit(self) -> Result<(), DbError> {
                self.0.commit().await.map_err(db_err)
            }
        }

        #[cfg(feature = $feature)]
        impl Store for SqlxStore<$db> {
            type Conn<'a> = PoolExec<'a, $db>;
            type Tx<'a> = TxExec<$db>;
            fn dialect(&self) -> Dialect {
                $dialect
            }
            fn conn(&self) -> Self::Conn<'_> {
                PoolExec(&self.pool)
            }
            async fn begin(&self) -> Result<Self::Tx<'_>, DbError> {
                let begin: Option<&'static str> = $begin;
                let tx = match begin {
                    Some(stmt) => self.pool.begin_with(stmt).await,
                    None => self.pool.begin().await,
                };
                Ok(TxExec(tx.map_err(db_err)?))
            }
        }
    };
}

fn int_cell<R>(r: &R, i: usize) -> Result<Cell, DbError>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    for<'r> Option<i64>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    for<'r> Option<i32>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    match r.try_get::<Option<i64>, _>(i) {
        Ok(v) => Ok(v.map(Cell::Int).unwrap_or(Cell::Null)),
        Err(_) => r
            .try_get::<Option<i32>, _>(i)
            .map(|v| v.map(|n| Cell::Int(n as i64)).unwrap_or(Cell::Null))
            .map_err(db_err),
    }
}

fn text_cell(v: Option<String>) -> Cell {
    v.map(Cell::Text).unwrap_or(Cell::Null)
}

// ---- PostgreSQL ----

#[cfg(feature = "localchat-postgres")]
type PgQuery<'q> = sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>;

#[cfg(feature = "localchat-postgres")]
fn bind_pg(q: PgQuery<'_>, a: Arg) -> PgQuery<'_> {
    match a {
        Arg::Int(v) => q.bind(v),
        Arg::Text(v) => q.bind(v),
        Arg::Time(v) => q.bind(v.map(naive)),
        Arg::Json(v) => q.bind(v.map(|s| sqlx::types::Json(json_value(s)))),
    }
}

#[cfg(feature = "localchat-postgres")]
fn decode_pg(r: &sqlx::postgres::PgRow, cols: &[Col]) -> Result<Vec<Cell>, DbError> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| match c {
            Col::Int => int_cell(r, i),
            Col::Text => r
                .try_get::<Option<String>, _>(i)
                .map(text_cell)
                .map_err(db_err),
            Col::Time => r
                .try_get::<Option<NaiveDateTime>, _>(i)
                .map(|v| v.and_then(from_naive).map(Cell::Time).unwrap_or(Cell::Null))
                .map_err(db_err),
            Col::Json => r
                .try_get::<Option<serde_json::Value>, _>(i)
                .map(|v| text_cell(v.map(|v| v.to_string())))
                .map_err(db_err),
        })
        .collect()
}

sqlx_store!(
    "localchat-postgres",
    sqlx::Postgres,
    Dialect::Postgres,
    None,
    bind_pg,
    decode_pg
);

// ---- MySQL / MariaDB ----

#[cfg(feature = "localchat-mysql")]
type MyQuery<'q> = sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments>;

#[cfg(feature = "localchat-mysql")]
fn bind_mysql(q: MyQuery<'_>, a: Arg) -> MyQuery<'_> {
    match a {
        Arg::Int(v) => q.bind(v),
        Arg::Text(v) | Arg::Json(v) => q.bind(v),
        Arg::Time(v) => q.bind(v.map(naive)),
    }
}

#[cfg(feature = "localchat-mysql")]
fn decode_mysql(r: &sqlx::mysql::MySqlRow, cols: &[Col]) -> Result<Vec<Cell>, DbError> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| match c {
            Col::Int => int_cell(r, i),
            Col::Text => r
                .try_get::<Option<String>, _>(i)
                .map(text_cell)
                .map_err(db_err),
            Col::Time => r
                .try_get::<Option<NaiveDateTime>, _>(i)
                .map(|v| v.and_then(from_naive).map(Cell::Time).unwrap_or(Cell::Null))
                .map_err(db_err),
            // MariaDB's JSON is LONGTEXT, MySQL's is JSON
            Col::Json => match r.try_get::<Option<serde_json::Value>, _>(i) {
                Ok(v) => Ok(text_cell(v.map(|v| v.to_string()))),
                Err(_) => r
                    .try_get::<Option<String>, _>(i)
                    .map(text_cell)
                    .map_err(db_err),
            },
        })
        .collect()
}

sqlx_store!(
    "localchat-mysql",
    sqlx::MySql,
    Dialect::MySql,
    None,
    bind_mysql,
    decode_mysql
);

// ---- SQLite ----

#[cfg(feature = "localchat-sqlite")]
type LiteQuery<'q> = sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>;

#[cfg(feature = "localchat-sqlite")]
fn bind_sqlite(q: LiteQuery<'_>, a: Arg) -> LiteQuery<'_> {
    match a {
        Arg::Int(v) => q.bind(v),
        Arg::Text(v) | Arg::Json(v) => q.bind(v),
        // fixed-width text so times compare correctly
        Arg::Time(v) => q.bind(v.map(super::store::format_time)),
    }
}

#[cfg(feature = "localchat-sqlite")]
fn decode_sqlite(r: &sqlx::sqlite::SqliteRow, cols: &[Col]) -> Result<Vec<Cell>, DbError> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| match c {
            Col::Int => int_cell(r, i),
            Col::Text | Col::Json => r
                .try_get::<Option<String>, _>(i)
                .map(text_cell)
                .map_err(db_err),
            Col::Time => r
                .try_get::<Option<String>, _>(i)
                .map(|v| {
                    v.and_then(|s| super::store::parse_time(&s))
                        .map(Cell::Time)
                        .unwrap_or(Cell::Null)
                })
                .map_err(db_err),
        })
        .collect()
}

sqlx_store!(
    "localchat-sqlite",
    sqlx::Sqlite,
    Dialect::Sqlite,
    Some("BEGIN IMMEDIATE"),
    bind_sqlite,
    decode_sqlite
);
