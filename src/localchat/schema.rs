//! The tables of spec/schema.md (core tables plus reactions and the
//! outbox) as plain DDL, for apps without a migration tool. Framework
//! packages ship the same tables as native migrations.

use super::service::Service;
use super::store::{Arg, Col, Dialect, Store};
use super::types::Error;

/// The CREATE TABLE / INDEX statements in `dialect`, with `prefix`.
pub fn schema(dialect: Dialect, prefix: &str) -> Vec<String> {
    let (id, ts, text, json, suffix) = match dialect {
        Dialect::Sqlite => (
            "INTEGER PRIMARY KEY AUTOINCREMENT",
            "DATETIME",
            "TEXT",
            "TEXT",
            "",
        ),
        Dialect::Postgres => ("BIGSERIAL PRIMARY KEY", "TIMESTAMP(6)", "TEXT", "JSONB", ""),
        Dialect::MySql => (
            "BIGINT PRIMARY KEY AUTO_INCREMENT",
            "DATETIME(6)",
            "MEDIUMTEXT",
            "JSON",
            " ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        ),
    };
    [
        r#"CREATE TABLE IF NOT EXISTS {p}conversations (
	id VARCHAR(26) NOT NULL PRIMARY KEY,
	tenant_id VARCHAR(64) NULL,
	type VARCHAR(16) NOT NULL,
	direct_key VARCHAR(200) NULL,
	title VARCHAR(255) NULL,
	visibility VARCHAR(16) NOT NULL DEFAULT 'private',
	metadata {json} NULL,
	last_seq BIGINT NOT NULL DEFAULT 0,
	rev BIGINT NOT NULL DEFAULT 0,
	last_message_at {ts} NULL,
	created_by VARCHAR(64) NULL,
	created_at {ts} NOT NULL,
	updated_at {ts} NOT NULL
){suffix}"#,
        r#"CREATE UNIQUE INDEX {p}conversations_direct_unique ON {p}conversations (direct_key)"#,
        r#"CREATE INDEX {p}conversations_tenant_index ON {p}conversations (tenant_id)"#,
        r#"CREATE INDEX {p}conversations_last_message_at_index ON {p}conversations (last_message_at)"#,
        r#"CREATE TABLE IF NOT EXISTS {p}conversation_members (
	id {id},
	conversation_id VARCHAR(26) NOT NULL REFERENCES {p}conversations (id) ON DELETE CASCADE,
	user_id VARCHAR(64) NOT NULL,
	role VARCHAR(16) NOT NULL DEFAULT 'member',
	last_read_seq BIGINT NOT NULL DEFAULT 0,
	muted_until {ts} NULL,
	archived_at {ts} NULL,
	joined_at {ts} NOT NULL,
	left_at {ts} NULL
){suffix}"#,
        r#"CREATE UNIQUE INDEX {p}conversation_members_unique ON {p}conversation_members (conversation_id, user_id)"#,
        r#"CREATE INDEX {p}conversation_members_user_index ON {p}conversation_members (user_id, left_at)"#,
        r#"CREATE TABLE IF NOT EXISTS {p}messages (
	id VARCHAR(26) NOT NULL PRIMARY KEY,
	conversation_id VARCHAR(26) NOT NULL REFERENCES {p}conversations (id) ON DELETE CASCADE,
	seq BIGINT NOT NULL,
	rev BIGINT NOT NULL,
	sender_id VARCHAR(64) NULL,
	kind VARCHAR(16) NOT NULL DEFAULT 'text',
	text {text} NOT NULL,
	metadata {json} NULL,
	reply_to_seq BIGINT NULL,
	forwarded_from {json} NULL,
	client_id VARCHAR(64) NULL,
	edited_at {ts} NULL,
	deleted_at {ts} NULL,
	created_at {ts} NOT NULL
){suffix}"#,
        r#"CREATE UNIQUE INDEX {p}messages_seq_unique ON {p}messages (conversation_id, seq)"#,
        r#"CREATE UNIQUE INDEX {p}messages_client_unique ON {p}messages (conversation_id, sender_id, client_id)"#,
        r#"CREATE INDEX {p}messages_rev_index ON {p}messages (conversation_id, rev)"#,
        r#"CREATE TABLE IF NOT EXISTS {p}reactions (
	id {id},
	message_id VARCHAR(26) NOT NULL REFERENCES {p}messages (id) ON DELETE CASCADE,
	user_id VARCHAR(64) NOT NULL,
	emoji VARCHAR(32) NOT NULL,
	created_at {ts} NOT NULL
){suffix}"#,
        r#"CREATE UNIQUE INDEX {p}reactions_unique ON {p}reactions (message_id, user_id, emoji)"#,
        r#"CREATE TABLE IF NOT EXISTS {p}outbox (
	id {id},
	channel VARCHAR(200) NOT NULL,
	event VARCHAR(100) NOT NULL,
	payload {json} NOT NULL,
	attempts INT NOT NULL DEFAULT 0,
	available_at {ts} NOT NULL,
	claimed_until {ts} NULL,
	published_at {ts} NULL,
	dead_at {ts} NULL,
	last_error VARCHAR(500) NULL,
	created_at {ts} NOT NULL
){suffix}"#,
        r#"CREATE INDEX {p}outbox_pending_index ON {p}outbox (published_at, dead_at, available_at)"#
    ]
    .iter()
    .map(|s| {
        s.replace("{p}", prefix)
            .replace("{id}", id)
            .replace("{ts}", ts)
            .replace("{text}", text)
            .replace("{json}", json)
            .replace("{suffix}", suffix)
    })
    .collect()
}

impl<S: Store> Service<S> {
    /// Creates the tables when they do not exist. It never alters or drops
    /// anything.
    pub async fn migrate(&self) -> Result<(), Error> {
        let table = format!("{}outbox", self.cfg.prefix);
        let q = match self.store.dialect() {
            Dialect::Sqlite => "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            Dialect::Postgres => "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = ?",
            Dialect::MySql => "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?",
        };
        let mut x = self.store.conn();
        let rows = self
            .q(&mut x, q, vec![Arg::from(table)], &[Col::Int])
            .await?;
        if rows.first().map(|r| r[0].int()).unwrap_or(0) > 0 {
            return Ok(());
        }
        for stmt in schema(self.store.dialect(), &self.cfg.prefix) {
            self.x(&mut x, &stmt, vec![]).await?;
        }
        Ok(())
    }
}
