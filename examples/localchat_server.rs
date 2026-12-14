//! Serves customer-managed chat for the shared conformance suite.
//!
//! ```sh
//! DATABASE_URL=sqlite:/tmp/chat.db ADDR=127.0.0.1:8090 \
//!   cargo run --example localchat_server --features localchat-sqlite,localchat-postgres,localchat-mysql,axum
//! ```
//!
//! Bearer tokens token-a, token-b, token-c (tenant t1) and token-t (tenant
//! t2) are users 1, 2, 3 and 4. `/broadcasting/auth` signs with
//! HIBIRA_APP_ID / HIBIRA_KEY / HIBIRA_SECRET (placeholders are fine for the
//! suite). With HIBIRA_HOST set, a worker publishes the outbox to it.

use std::collections::HashMap;
use std::sync::Arc;

use hibira::localchat::axum::{channel_auth, router, IdentityFn};
use hibira::localchat::{Config, NamesFn, Scope, Service, SqlxStore, Store, User, WorkerOptions};

const USERS: &[(&str, &str, &str, &str)] = &[
    ("token-a", "1", "Ada", "t1"),
    ("token-b", "2", "Bo", "t1"),
    ("token-c", "3", "Cy", "t1"),
    ("token-t", "4", "Tia", "t2"),
];

fn hibira_config() -> hibira::Config {
    hibira::Config::from_env().unwrap_or_else(|_| hibira::Config::new("1", "key", "secret"))
}

async fn serve<S: Store>(store: S, fresh: Vec<&'static str>) {
    for t in fresh {
        let _ = sqlx_drop(&store, t).await;
    }
    let names: NamesFn = Arc::new(|_ids| {
        Box::pin(async {
            Ok(USERS
                .iter()
                .map(|u| {
                    (
                        u.1.to_string(),
                        User {
                            id: u.1.into(),
                            name: u.2.into(),
                            avatar_url: None,
                        },
                    )
                })
                .collect::<HashMap<_, _>>())
        })
    });
    let cfg = hibira_config();
    let client = Arc::new(hibira::Client::new(cfg.clone()));
    let config = Config {
        tenancy: true,
        names: Some(names),
        publisher: Some(client.clone()),
        ..Config::default()
    };
    let chat = Arc::new(Service::new(store, config).expect("config"));
    chat.migrate().await.expect("migrate");
    let identity: IdentityFn = Arc::new(|parts| {
        let token = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_string();
        Box::pin(async move {
            Ok(USERS.iter().find(|u| u.0 == token).map(|u| {
                Scope::new(User {
                    id: u.1.into(),
                    name: u.2.into(),
                    avatar_url: None,
                })
                .with_tenant(u.3)
            }))
        })
    });
    if std::env::var("HIBIRA_HOST").is_ok_and(|h| !h.is_empty()) {
        let (chat, client) = (chat.clone(), client.clone());
        tokio::spawn(async move {
            chat.run_outbox(
                WorkerOptions::default(),
                client.as_ref(),
                std::future::pending(),
            )
            .await
        });
    }
    let app = axum::Router::new()
        .nest("/api/chat", router(chat.clone(), identity.clone()))
        .route("/broadcasting/auth", channel_auth(chat, identity, cfg));
    let addr = std::env::var("ADDR").unwrap_or_else(|_| "127.0.0.1:8090".into());
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!("localchat conformance server on http://{addr}/api/chat");
    axum::serve(listener, app).await.expect("serve");
}

async fn sqlx_drop<S: Store>(store: &S, table: &str) -> Result<u64, hibira::localchat::DbError> {
    use hibira::localchat::Exec;
    store
        .conn()
        .execute(format!("DROP TABLE IF EXISTS {table}"), vec![])
        .await
}

const TABLES: &[&str] = &[
    "chat_outbox",
    "chat_reactions",
    "chat_messages",
    "chat_conversation_members",
    "chat_conversations",
];

#[tokio::main]
async fn main() {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let fresh = TABLES.to_vec();
    if let Some(path) = url.strip_prefix("sqlite:") {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
        let opts = SqliteConnectOptions::new()
            .filename(if path == ":memory:" {
                "file::memory:?cache=shared"
            } else {
                path
            })
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let max = if path == ":memory:" { 1 } else { 5 };
        let pool = SqlitePoolOptions::new()
            .max_connections(max)
            .connect_with(opts)
            .await
            .expect("sqlite");
        serve(SqlxStore::new(pool), fresh).await;
    } else if url.starts_with("postgres") {
        let pool = sqlx::PgPool::connect(&url).await.expect("postgres");
        serve(SqlxStore::new(pool), fresh).await;
    } else {
        let pool = sqlx::MySqlPool::connect(&url).await.expect("mysql");
        serve(SqlxStore::new(pool), fresh).await;
    }
}
