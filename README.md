# hibira

The [Hibira](https://hibira.io) server SDK for Rust.

- **Realtime** (Pusher protocol): trigger events, authorize private and presence channels, answer pusher-js `signin()`, verify webhooks.
- **Waiting rooms**: verify the signed passes visitors bring back from the hosted queue, with middleware for **Axum** and **Actix Web**.
- **Chat API**: conversations with stored history, read receipts and offline push.
- **Approvals**: ask a person for a decision from your app, an agent or a job, and read the answer.
- **Live Chat**: verified visitors for the Hibira Live Chat widget.

## Using an AI coding assistant?

Add the [Hibira MCP server](https://hibira.io/guides) to Claude Code, Cursor
or Codex and ask it to "add Hibira to this Axum app": `setup_project` creates
the app and env values, and `get_integration_guide` hands the assistant these
steps.

## Install

```toml
[dependencies]
hibira = { version = "0.3", features = ["axum"] } # or "actix"
```

Features: `client` (default: the HTTP client, using reqwest with rustls),
`axum`, `actix`. Without `client`, the crate has no network code: signing,
channel auth, webhooks, waiting room passes and Live Chat hashes only.

Set the app's credentials from the Hibira console:

```sh
HIBIRA_APP_ID=123
HIBIRA_KEY=...
HIBIRA_SECRET=...            # server only
HIBIRA_HOST=ws.hibira.io     # as shown on the app page
```

## Realtime

```rust,ignore
let config = hibira::Config::from_env()?;
let hibira = hibira::Client::new(config.clone());
hibira.trigger(&["orders"], "order.shipped", &serde_json::json!({ "id": 1042 })).await?;

// POST /pusher/auth: socket_id and channel_name from the form body
let auth = config.authorize_channel(&socket_id, &channel_name, None)?;
// presence: Some(r#"{"user_id":"7","user_info":{"name":"Ann"}}"#)

// webhooks: the raw body and the X-Pusher-Key / X-Pusher-Signature headers
if let Some(hook) = config.verify_webhook(key_header, signature_header, &body) {
    for event in hook.events { /* channel_occupied, member_added, ... */ }
}
```

## Waiting rooms

Create a room in the Hibira console (or with the MCP `set_waiting_room`
tool), then put the guard in front of the pages it protects. Visitors without
a pass go to the hosted waiting page; the pass they bring back is stored in an
HttpOnly cookie, and the handler receives it.

**Axum**

```rust,ignore
use std::sync::Arc;
use axum::{middleware, routing::get, Extension, Router};
use hibira::{waiting_room::axum_guard, Pass};

let guard = Arc::new(config.waiting_room("presale"));
let app = Router::new()
    .route("/drop", get(|Extension(pass): Extension<Pass>| async move { format!("You are number {}", pass.number) }))
    .layer(middleware::from_fn_with_state(guard, axum_guard));
```

**Actix Web**

```rust,ignore
use actix_web::{middleware::from_fn, web, App, HttpResponse};
use hibira::{waiting_room::actix_guard, Pass};

App::new()
    .app_data(web::Data::new(config.waiting_room("presale")))
    .wrap(from_fn(actix_guard))
    .route("/drop", web::get().to(|pass: web::ReqData<Pass>| async move { HttpResponse::Ok().body(format!("number {}", pass.number)) }));
```

For any other framework, `Guard::decide(method, uri, headers, https)` returns
`Allow(pass)`, `Redirect { location, set_cookie, .. }` or `Deny`, and
`waiting_room::verify(pass, &options)` checks a pass anywhere. Record
`pass.ticket_id` to allow one checkout per queue number. For rooms with one
place per signed-in customer, set `guard.user` to return
`waiting_room::sign_user(secret, room, user_id, ttl, None)`.

Set `guard.fail_open = true` to let visitors without a pass through when the
waiting page can't be reached. Before sending a visitor to the queue, the
middleware checks the room's status URL (`guard.fail_open_timeout`, 1.5 s by
default, cached for 15 s); a timeout, network error or 5xx lets the request
through with an `Extension<FailOpen>` and no `Pass`. It is off by default, so
the queue stays strict unless you choose availability over order. Other
frameworks can call `guard.decide_with_fail_open(...)`, which returns `None`
for such requests.

## Chat API

```rust,ignore
use hibira::{ConversationFields, SendMessageOptions};

let chat = hibira.chat();
chat.put_conversation("order-1042", &ConversationFields {
    name: Some("Order #1042".into()),
    members: Some(vec!["buyer-7".into(), "seller-3".into()]),
    ..Default::default()
}).await?;
chat.send_message("order-1042", "seller-3", "Shipped today!", &SendMessageOptions::default()).await?;
let page = chat.list_messages("order-1042", Some(0), Some(50), None).await?;
chat.mark_read("order-1042", "buyer-7", 12).await?;
```

`get_conversation`, `delete_conversation`, `add_members`, `remove_member`,
`system_message`, `user_conversations` and `request` (any other route) cover
the rest. See the [reference](https://hibira.io/chat-api/reference).

## Chat in your own database (Preview)

`hibira::localchat` is a chat backend that keeps conversations and messages
in **your** database (PostgreSQL, MySQL / MariaDB or SQLite). Hibira only
carries realtime hints: each change is written in one transaction together
with an outbox row, and the outbox worker publishes `{"seq":12,"from":"7","rev":31}`
to `private-chat.{conversation}` / `private-chat-user.{user}`. Message text
never goes through Hibira; clients load it from your API. There is no
fallback to the hosted Chat API above.

It serves the routes of the shared chat spec (v1.1, `spec/openapi.yaml` in
[hibira-io/chat-ui](https://github.com/hibira-io/chat-ui)) and passes its
conformance suite on all three databases, so `@hibira-io/chat-ui` and the
mobile UI kits work against it unchanged.

```toml
hibira = { version = "0.3", features = ["localchat-postgres", "axum"] } # or localchat-mysql, localchat-sqlite, actix
```

```rust,ignore
use std::sync::Arc;
use hibira::localchat::{axum::{channel_auth, router, IdentityFn}, Config, Scope, Service, SqlxStore, User, WorkerOptions};

let config = hibira::Config::from_env()?;
let client = Arc::new(hibira::Client::new(config.clone()));
let chat = Arc::new(Service::new(SqlxStore::new(pool), Config::default())?);
chat.migrate().await?; // or create the tables of `localchat::schema()` with your migrations

// who is signed in: your session or token lookup
let identity: IdentityFn = Arc::new(|parts| Box::pin(async move {
    Ok(session_user(parts).map(|id| Scope::new(User::new(id))))
}));

// publish committed changes (run one or more; rows are leased)
let worker = chat.clone();
tokio::spawn(async move { worker.run_outbox(WorkerOptions::default(), client.as_ref(), std::future::pending()).await });

let app = axum::Router::new()
    .nest("/api/chat", router(chat.clone(), identity.clone()))
    .route("/broadcasting/auth", channel_auth(chat, identity, config));
```

Actix Web: `hibira::localchat::actix::scope("/api/chat", chat, identity)` and
`actix::channel_auth(...)`. Non-members get 404 (never 403), removed members
lose API and channel access at once, sends are idempotent by `client_id`, and
`Config` has the policy hook (`authorize`), display names (`names`), tenancy,
rate limits and a `removed` callback (to terminate the user's connections).
Other frameworks call `Service::handle(scope, Request { .. })` and implement
the `Store` trait over their own database layer.

| | Tested |
| --- | --- |
| Rust | stable (sqlx 0.9) |
| Databases | PostgreSQL 16, MySQL 8.4 / MariaDB 10.11, SQLite 3 |
| Web | Axum 0.8, Actix Web 4 |
| Spec | chat spec 1.1, 17/17 conformance |

## Approvals

```rust,ignore
use hibira::approvals::NewApproval;

let mut ask = NewApproval::new("Refund order #1042 for $89?");
ask.options = Some(vec!["Refund".into(), "Decline".into()]); // the first option approves
let approval = hibira.approvals().request(&ask).await?;
// share approval.url with whoever decides, then
let approval = hibira.approvals().wait(&approval.approval_id, std::time::Duration::from_secs(600)).await?;
if approval.is_approved() { refund().await?; }
```

With `callback_url` set, Hibira POSTs `approval.decided` or
`approval.expired`, signed with the app secret: check it with
`hibira::approvals::verify_callback(secret, signature_header, &body, None)`.

## Live Chat

```rust,ignore
use hibira::livechat::{identity, script_tag, ScriptOptions};

let who = identity(&identity_secret, &user.id, Some(&user.name), Some(&user.email));
let tag = script_tag(&ScriptOptions { workspace: "ws_...", identity: who.as_ref(), ..Default::default() });
```

The identity secret is in Live Chat › Settings › Widget › Verified visitors.
For a single-page app, return `identity(...)` as JSON and call
`HibiraLiveChat.identify(it)` in the browser.

## 中文摘要

`hibira` 是 [Hibira](https://hibira.io) 的 Rust 伺服器端 SDK：

- **即時（Pusher 協定）**：發送事件、私有與 presence 頻道授權、pusher-js `signin()`、驗證 webhook。
- **等候室**：驗證訪客從託管排隊頁帶回的簽名 pass，提供 Axum 與 Actix Web middleware；其他框架可用 `Guard::decide()`。設定 `fail_open = true` 後，若 Hibira 排隊頁連不上（逾時、網路錯誤或 5xx），訪客會直接放行（`FailOpen` extension），預設關閉。
- **Chat API**：建立對話、發訊息、讀取歷史、標記已讀。
- **Approvals**：發出需要人決定的請求並等待結果，`verify_callback()` 驗證 callback 簽名。
- **Live Chat**：`identity()`、`script_tag()` 讓登入使用者以驗證過的身分聊天。
- **聊天資料存在自己的資料庫（Preview）**：`localchat` 把對話與訊息存在你的 PostgreSQL / MySQL / SQLite，Hibira 只送即時通知（seq/rev/from，不含訊息內容）。每個變更與 outbox 在同一個 transaction 寫入，worker 再發布；不會自動改用託管 Chat API。提供 sqlx store 與 Axum / Actix 路由，通過共用規格 17/17 測試。
- 安裝：`hibira = { version = "0.3", features = ["axum"] }`，設定 `HIBIRA_APP_ID` / `HIBIRA_KEY` / `HIBIRA_SECRET`。關閉 `client` feature 時沒有任何網路程式碼。
