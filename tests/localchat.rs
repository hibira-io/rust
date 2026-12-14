#![cfg(all(feature = "localchat-sqlite", feature = "axum", feature = "actix"))]

use std::sync::{Arc, Mutex};

use hibira::localchat::*;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<(String, String, String)>>,
    fail: Mutex<Option<u16>>,
}

impl Publisher for Fake {
    fn publish<'a>(
        &'a self,
        channel: &'a str,
        event: &'a str,
        data: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishError>> {
        Box::pin(async move {
            if let Some(s) = *self.fail.lock().unwrap() {
                return Err(PublishError::status(s));
            }
            self.sent
                .lock()
                .unwrap()
                .push((channel.into(), event.into(), data.into()));
            Ok(())
        })
    }
}

async fn service(file: &str) -> Arc<Service<SqlxStore<sqlx::Sqlite>>> {
    let path = std::env::temp_dir().join(file);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    let opts = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(opts)
        .await
        .unwrap();
    let svc = Service::new(
        SqlxStore::new(pool),
        Config {
            sends_per_minute: None,
            reads_per_minute: None,
            ..Config::default()
        },
    )
    .unwrap();
    svc.migrate().await.unwrap();
    Arc::new(svc)
}

fn sc(id: &str) -> Scope {
    Scope::new(User::new(id))
}

async fn group(svc: &Service<SqlxStore<sqlx::Sqlite>>) -> String {
    let (c, created) = svc
        .create(
            &sc("1"),
            CreateInput {
                kind: "group".into(),
                members: vec!["2".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(created);
    c.id
}

#[tokio::test]
async fn hints_carry_no_text_and_publish_after_commit() {
    let svc = service("lc-hints.db").await;
    let conv = group(&svc).await;
    let (m, _) = svc
        .send(
            &sc("2"),
            &conv,
            SendInput {
                text: "secret words".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(m.seq, 1);
    let fake = Fake::default();
    let n = svc
        .publish_outbox(&WorkerOptions::default(), &fake)
        .await
        .unwrap();
    assert!(n >= 3);
    let sent = fake.sent.lock().unwrap().clone();
    assert!(sent.iter().all(|(_, _, d)| !d.contains("secret")));
    let hint = sent
        .iter()
        .find(|(c, e, _)| c == &format!("private-chat.{conv}") && e == "message")
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&hint.2).unwrap();
    assert_eq!(v["seq"], 1);
    assert_eq!(v["from"], "2");
    assert_eq!(svc.outbox_stats().await.unwrap().pending, 0);
}

#[tokio::test]
async fn concurrent_sends_get_one_seq_each() {
    let svc = service("lc-concurrent.db").await;
    let conv = group(&svc).await;
    let mut tasks = Vec::new();
    for i in 0..20 {
        let (svc, conv) = (svc.clone(), conv.clone());
        tasks.push(tokio::spawn(async move {
            svc.send(
                &sc(if i % 2 == 0 { "1" } else { "2" }),
                &conv,
                SendInput {
                    text: format!("m{i}"),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .0
            .seq
        }));
    }
    let mut seqs = Vec::new();
    for t in tasks {
        seqs.push(t.await.unwrap());
    }
    seqs.sort();
    assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
}

#[tokio::test]
async fn idempotent_client_id() {
    let svc = service("lc-idem.db").await;
    let conv = group(&svc).await;
    let input = SendInput {
        text: "hi".into(),
        client_id: "c-1".into(),
        ..Default::default()
    };
    let (a, created) = svc.send(&sc("1"), &conv, input.clone()).await.unwrap();
    let (b, again) = svc.send(&sc("1"), &conv, input).await.unwrap();
    assert!(created && !again);
    assert_eq!(a.id, b.id);
}

#[tokio::test]
async fn failed_publishes_back_off_then_die() {
    let svc = service("lc-dead.db").await;
    group(&svc).await;
    let fake = Fake::default();
    *fake.fail.lock().unwrap() = Some(500);
    let opts = WorkerOptions {
        max_attempts: 1,
        ..WorkerOptions::default()
    };
    assert_eq!(svc.publish_outbox(&opts, &fake).await.unwrap(), 0);
    let st = svc.outbox_stats().await.unwrap();
    assert!(st.dead >= 1 && st.pending == 0);
    assert!(svc.retry_outbox().await.unwrap() >= 1);
    *fake.fail.lock().unwrap() = None;
    assert!(svc.publish_outbox(&opts, &fake).await.unwrap() >= 1);
}

#[test]
fn backoff_doubles_with_jitter_and_caps() {
    for (n, base) in [(1, 1.0), (2, 2.0), (5, 16.0), (30, 300.0)] {
        let d = backoff(n).as_secs_f64();
        assert!(
            d >= base * 0.8 - 1e-9 && d <= base * 1.2 + 1e-9,
            "attempt {n}: {d}"
        );
    }
}

#[tokio::test]
async fn non_members_get_404_and_guests_401() {
    let svc = service("lc-404.db").await;
    let conv = group(&svc).await;
    let path = format!("/conversations/{conv}/messages");
    let req = Request {
        method: "GET",
        path: &path,
        query: "",
        body: b"",
    };
    assert_eq!(svc.handle(Some(&sc("3")), req).await.status, 404);
    assert_eq!(svc.handle(None, req).await.status, 401);
    assert_eq!(svc.handle(Some(&sc("2")), req).await.status, 200);
    assert!(svc
        .authorize_channel(&sc("2"), &format!("private-chat.{conv}"))
        .await
        .unwrap());
    assert!(!svc
        .authorize_channel(&sc("3"), &format!("private-chat.{conv}"))
        .await
        .unwrap());
    assert!(!svc
        .authorize_channel(&sc("3"), "private-chat-user.2")
        .await
        .unwrap());
}

#[tokio::test]
async fn axum_router_serves_the_api() {
    use tower::ServiceExt;
    let svc = service("lc-axum.db").await;
    let identity: axum::IdentityFn = Arc::new(|parts| {
        let user = parts
            .headers
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Box::pin(async move { Ok(user.map(|u| Scope::new(User::new(u)))) })
    });
    let app = ::axum::Router::new().nest("/api/chat", axum::router(svc, identity));
    let res = app
        .oneshot(
            ::axum::http::Request::get("/api/chat/me")
                .header("x-user", "7")
                .body(::axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["x-hibira-chat-spec"], SPEC_VERSION);
}

#[actix_rt::test]
async fn actix_scope_serves_the_api() {
    use actix_web::{test, App};
    let svc = service("lc-actix.db").await;
    let identity: actix::IdentityFn = Arc::new(|req| {
        let user = req
            .headers()
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Box::pin(async move { Ok(user.map(|u| Scope::new(User::new(u)))) })
    });
    let app =
        test::init_service(App::new().service(actix::scope("/api/chat", svc, identity))).await;
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/chat/me")
            .insert_header(("x-user", "7"))
            .to_request(),
    )
    .await;
    assert_eq!(res.status(), 200);
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/chat/conversations/nope")
            .insert_header(("x-user", "7"))
            .to_request(),
    )
    .await;
    assert_eq!(res.status(), 404);
}
