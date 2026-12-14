//! The chat API and its channel auth as an Axum router.
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use hibira::localchat::{axum::{router, IdentityFn}, Config, Scope, Service, SqlxStore, User};
//!
//! let chat = Arc::new(Service::new(SqlxStore::new(pool), Config::default())?);
//! let identity: IdentityFn = Arc::new(|parts| Box::pin(async move {
//!     // your session or token lookup
//!     Ok(current_user(parts).map(|id| Scope::new(User::new(id))))
//! }));
//! let app = axum::Router::new()
//!     .nest("/api/chat", router(chat.clone(), identity.clone()))
//!     .route("/broadcasting/auth", channel_auth(chat, identity, hibira_config));
//! ```

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, request::Parts, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post, MethodRouter};
use axum::Router;

use super::{BoxFuture, Error, Scope, Service, Store, MAX_BODY};

/// Resolves the signed-in user (and tenant) of a request; `Ok(None)` is a
/// guest.
pub type IdentityFn =
    Arc<dyn for<'a> Fn(&'a Parts) -> BoxFuture<'a, Result<Option<Scope>, Error>> + Send + Sync>;

struct Chat<S: Store> {
    service: Arc<Service<S>>,
    identity: IdentityFn,
}

impl<S: Store> Clone for Chat<S> {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            identity: self.identity.clone(),
        }
    }
}

fn into_response(r: super::Response) -> Response {
    let mut out = Response::new(r.body.map(Body::from).unwrap_or_else(Body::empty));
    *out.status_mut() = StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (k, v) in r.headers {
        if let Ok(v) = HeaderValue::from_str(&v) {
            out.headers_mut().insert(k, v);
        }
    }
    out
}

async fn serve<S: Store>(State(chat): State<Chat<S>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let scope = match (chat.identity)(&parts).await {
        Ok(s) => s,
        Err(e) => return into_response(super::Response::error(&e)),
    };
    let Ok(body) = to_bytes(body, MAX_BODY + 1).await else {
        return into_response(super::Response::error(&Error::new(
            413,
            "too_large",
            "The request body is too large.",
        )));
    };
    let r = chat
        .service
        .handle(
            scope.as_ref(),
            super::Request {
                method: parts.method.as_str(),
                path: parts.uri.path(),
                query: parts.uri.query().unwrap_or(""),
                body: &body,
            },
        )
        .await;
    into_response(r)
}

/// The routes of spec/openapi.yaml; nest it where the API lives, such as
/// `/api/chat`.
pub fn router<S: Store>(service: Arc<Service<S>>, identity: IdentityFn) -> Router {
    Router::new()
        .route("/", any(serve::<S>))
        .route("/{*path}", any(serve::<S>))
        .with_state(Chat { service, identity })
}

/// `POST /broadcasting/auth` for pusher-js / Echo: signs `private-chat.{id}`
/// for current members and `private-chat-user.{id}` for that user, and
/// refuses everything else with 403 (put your own handler in front for
/// other channels).
pub fn channel_auth<S: Store>(
    service: Arc<Service<S>>,
    identity: IdentityFn,
    config: crate::Config,
) -> MethodRouter {
    let config = Arc::new(config);
    post(move |req: Request| {
        let (service, identity, config) = (service.clone(), identity.clone(), config.clone());
        async move {
            let (parts, body) = req.into_parts();
            let forbidden = (StatusCode::FORBIDDEN, "Forbidden").into_response();
            let Ok(Some(scope)) = identity(&parts).await else {
                return forbidden;
            };
            let Ok(body) = to_bytes(body, 16 * 1024).await else {
                return forbidden;
            };
            let form: std::collections::HashMap<String, String> =
                url::form_urlencoded::parse(&body).into_owned().collect();
            let (Some(socket), Some(channel)) = (form.get("socket_id"), form.get("channel_name"))
            else {
                return forbidden;
            };
            if !matches!(service.authorize_channel(&scope, channel).await, Ok(true)) {
                return forbidden;
            }
            match config.authorize_channel(socket, channel, None) {
                Ok(v) => {
                    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
                }
                Err(_) => forbidden,
            }
        }
    })
}
