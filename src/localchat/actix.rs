//! The chat API and its channel auth for Actix Web.
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use hibira::localchat::{actix::{scope, channel_auth, IdentityFn}, Scope, User};
//!
//! let identity: IdentityFn = Arc::new(|req| Box::pin(async move {
//!     Ok(current_user(&req).map(|id| Scope::new(User::new(id))))
//! }));
//! App::new()
//!     .service(scope("/api/chat", chat.clone(), identity.clone()))
//!     .route("/broadcasting/auth", channel_auth(chat, identity, hibira_config))
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use actix_web::http::StatusCode;
use actix_web::{web, HttpRequest, HttpResponse};

use super::{Error, Scope, Service, Store, MAX_BODY};

/// Resolves the signed-in user (and tenant) of a request; `Ok(None)` is a
/// guest. Actix futures need not be `Send`.
pub type IdentityFn = Arc<
    dyn Fn(HttpRequest) -> Pin<Box<dyn Future<Output = Result<Option<Scope>, Error>>>>
        + Send
        + Sync,
>;

fn into_response(r: super::Response) -> HttpResponse {
    let mut out = HttpResponse::build(
        StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    );
    for (k, v) in r.headers {
        out.insert_header((k, v));
    }
    match r.body {
        Some(b) => out.body(b),
        None => out.finish(),
    }
}

/// The routes of spec/openapi.yaml under `path`, such as `/api/chat`.
pub fn scope<S: Store>(
    path: &str,
    service: Arc<Service<S>>,
    identity: IdentityFn,
) -> actix_web::Scope {
    let mount = path.trim_end_matches('/').to_string();
    web::scope(path)
        .app_data(web::PayloadConfig::new(MAX_BODY + 1))
        .default_service(web::to(move |req: HttpRequest, body: web::Bytes| {
            let (service, identity, mount) = (service.clone(), identity.clone(), mount.clone());
            async move {
                let scope = match identity(req.clone()).await {
                    Ok(s) => s,
                    Err(e) => return into_response(super::Response::error(&e)),
                };
                let path = req
                    .path()
                    .strip_prefix(mount.as_str())
                    .unwrap_or(req.path());
                let r = service
                    .handle(
                        scope.as_ref(),
                        super::Request {
                            method: req.method().as_str(),
                            path,
                            query: req.query_string(),
                            body: &body,
                        },
                    )
                    .await;
                into_response(r)
            }
        }))
}

/// `POST /broadcasting/auth` for pusher-js / Echo: signs the chat channels
/// for their members and refuses everything else with 403.
pub fn channel_auth<S: Store>(
    service: Arc<Service<S>>,
    identity: IdentityFn,
    config: crate::Config,
) -> actix_web::Route {
    let config = Arc::new(config);
    web::post().to(move |req: HttpRequest, body: web::Bytes| {
        let (service, identity, config) = (service.clone(), identity.clone(), config.clone());
        async move {
            let forbidden = HttpResponse::Forbidden().body("Forbidden");
            let Ok(Some(scope)) = identity(req).await else {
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
                Ok(v) => HttpResponse::Ok()
                    .content_type("application/json")
                    .body(v.to_string()),
                Err(_) => forbidden,
            }
        }
    })
}
