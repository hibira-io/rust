//! **Customer-managed chat (Preview)**: a chat backend over your own
//! database, with Hibira carrying only realtime hints.
//!
//! The app's database is the source of truth. Every change (a message, an
//! edit, a reaction, a membership change) is written in one transaction
//! together with an outbox row; the outbox worker then publishes a hint such
//! as `{"seq":12,"from":"7","rev":31}` to `private-chat.{conversation}` or
//! `private-chat-user.{user}`. Hints never carry message text: clients load
//! it from the app's own API. There is never a fallback to Hibira's managed
//! Chat API.
//!
//! The service speaks the shared spec (`spec/openapi.yaml`, version
//! [`SPEC_VERSION`]) and passes its conformance suite. Plug in a [`Store`]:
//! the `localchat-postgres`, `localchat-mysql` and `localchat-sqlite`
//! features ship one for sqlx pools, framework packages bring their own.
//! With `axum` or `actix`, [`axum::router`] / [`actix::scope`] serve the API.

mod http;
mod outbox;
mod schema;
mod service;
mod store;
mod types;
mod ulid;

#[cfg(feature = "_localchat-sqlx")]
mod sqlx;

#[cfg(all(feature = "axum", feature = "localchat"))]
#[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
pub mod axum;

#[cfg(all(feature = "actix", feature = "localchat"))]
#[cfg_attr(docsrs, doc(cfg(feature = "actix")))]
pub mod actix;

pub use http::{Request, Response, MAX_BODY, SPEC_VERSION};
pub use outbox::{backoff, OutboxStats, WorkerOptions};
pub use schema::schema;
pub use service::{
    AuthorizeFn, BoxFuture, Config, CreateInput, ListInput, NamesFn, PublishError, Publisher,
    RemovedFn, SendInput, Service, SyncInput, UpdateInput,
};
pub use store::{
    format_time, parse_time, Arg, Cell, Col, DbError, Dialect, Exec, Store, Timestamp, Transaction,
};
pub use types::{
    conversation_channel, user_channel, Action, Conversation, Error, Member, Message, Page, Scope,
    User, ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER,
};

#[cfg(feature = "_localchat-sqlx")]
pub use self::sqlx::SqlxStore;
