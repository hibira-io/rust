//! The routes of spec/openapi.yaml, framework-neutral: adapters turn their
//! request into a [`Request`] and write back the [`Response`].

use base64::Engine as _;
use percent_encoding::percent_decode_str;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::service::{CreateInput, ListInput, SendInput, Service, SyncInput, UpdateInput};
use super::store::Store;
use super::types::{user_channel, Error, Scope};

/// The chat specification version this module implements.
pub const SPEC_VERSION: &str = "1.1";

/// The largest request body (64 KB).
pub const MAX_BODY: usize = 64 * 1024;

/// One request, relative to where the chat API is mounted.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub method: &'a str,
    /// The path after the mount point, such as `/conversations/01J.../messages`.
    pub path: &'a str,
    /// The raw query string, without `?`.
    pub query: &'a str,
    pub body: &'a [u8],
}

/// The answer to write back.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    /// JSON, or `None` for 204.
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(&'static str, String)>,
    /// The text of an internal error behind a 500, for the app's log. It is
    /// never sent to the client.
    pub internal_error: Option<String>,
}

impl Response {
    fn json(status: u16, v: &impl serde::Serialize) -> Self {
        let mut r = Self::empty(status);
        r.body = Some(serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec()));
        r.headers.push(("content-type", "application/json".into()));
        r
    }
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: None,
            headers: vec![
                ("x-hibira-chat-spec", SPEC_VERSION.into()),
                ("cache-control", "no-store, private".into()),
            ],
            internal_error: None,
        }
    }
    /// The spec's error shape. Errors without a 4xx status answer 500
    /// without their text.
    pub fn error(e: &Error) -> Self {
        let internal = e
            .internal
            .clone()
            .or_else(|| (e.status < 400 || e.status >= 600).then(|| e.to_string()));
        let e = if internal.is_none() {
            e.clone()
        } else {
            Error::new(500, "error", "Something went wrong.")
        };
        let mut r = Self::json(e.status, &json!({ "error": e }));
        r.internal_error = internal;
        if e.status == 429 {
            r.headers.push(("retry-after", "60".into()));
        }
        r
    }
}

pub(crate) fn encode_cursor(offset: i64) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("o:{offset}"))
}

pub(crate) fn decode_cursor(c: &str) -> Option<i64> {
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(c)
        .ok()?;
    let s = String::from_utf8(b).ok()?;
    let n: i64 = s.strip_prefix("o:")?.parse().ok()?;
    (n >= 0).then_some(n)
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    if body.len() > MAX_BODY {
        return Err(Error::new(
            413,
            "too_large",
            "The request body is too large.",
        ));
    }
    let body = if body.iter().all(|b| b.is_ascii_whitespace()) {
        b"{}" as &[u8]
    } else {
        body
    };
    serde_json::from_slice(body)
        .map_err(|_| Error::invalid("body", "The request body must be a JSON object."))
}

fn query_map(q: &str) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(q.as_bytes())
        .into_owned()
        .collect()
}

fn int(s: Option<&String>) -> i64 {
    s.and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn wrap<T: serde::Serialize>(status: u16, key: &str, r: Result<T, Error>) -> Response {
    match r {
        Ok(v) => Response::json(status, &json!({ key: v })),
        Err(e) => Response::error(&e),
    }
}

impl<S: Store> Service<S> {
    fn allow(&self, user: &str, class: &str) -> bool {
        let max = match class {
            "send" => self.cfg.sends_per_minute,
            _ => self.cfg.reads_per_minute,
        };
        let Some(max) = max else { return true };
        let window = self.now().as_second() / 60;
        let mut l = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        if l.0 != window {
            *l = (window, Default::default());
        }
        let n = l.1.entry(format!("{class}\0{user}")).or_insert(0);
        if *n >= max {
            return false;
        }
        *n += 1;
        true
    }

    /// Answers one request for an already resolved scope. A guest (no
    /// user) answers 401.
    pub async fn handle(&self, scope: Option<&Scope>, req: Request<'_>) -> Response {
        let Some(sc) = scope.filter(|s| !s.user.id.is_empty()) else {
            return Response::error(&Error::unauthenticated());
        };
        let path = req.path.trim_matches('/');
        let parts: Vec<String> = if path.is_empty() {
            vec![]
        } else {
            path.split('/')
                .map(|p| percent_decode_str(p).decode_utf8_lossy().into_owned())
                .collect()
        };
        let p: Vec<&str> = parts.iter().map(String::as_str).collect();
        let method = req.method.to_ascii_uppercase();
        let class = if method == "GET" || method == "HEAD" {
            "read"
        } else if p.len() == 3 && p[0] == "conversations" && p[2] == "messages" && method == "POST"
        {
            "send"
        } else {
            "write"
        };
        if !self.allow(&sc.user.id, class) {
            return Response::error(&Error::new(
                429,
                "rate_limited",
                "Too many requests. Try again in a minute.",
            ));
        }
        let qv = query_map(req.query);
        match (method.as_str(), p.as_slice()) {
            ("GET", ["me"]) => Response::json(
                200,
                &json!({ "user": sc.user, "user_channel": user_channel(&sc.user.id) }),
            ),
            ("GET", ["conversations"]) => {
                let input = ListInput {
                    cursor: qv.get("cursor").cloned().unwrap_or_default(),
                    limit: int(qv.get("limit")),
                    archived: qv
                        .get("archived")
                        .filter(|v| !v.is_empty())
                        .map(|v| v == "1" || v == "true"),
                };
                match self.list(sc, input).await {
                    Ok((list, next)) => {
                        Response::json(200, &json!({ "conversations": list, "next_cursor": next }))
                    }
                    Err(e) => Response::error(&e),
                }
            }
            ("POST", ["conversations"]) => match decode::<CreateInput>(req.body) {
                Err(e) => Response::error(&e),
                Ok(input) => match self.create(sc, input).await {
                    Ok((c, created)) => Response::json(
                        if created { 201 } else { 200 },
                        &json!({ "conversation": c }),
                    ),
                    Err(e) => Response::error(&e),
                },
            },
            (_, ["attachments", _]) => Response::error(&Error::not_found()),
            (_, ["conversations", conv, rest @ ..]) => {
                self.conversation(sc, &method, conv, rest, &qv, req.body)
                    .await
            }
            _ => Response::error(&Error::not_found()),
        }
    }

    async fn conversation(
        &self,
        sc: &Scope,
        method: &str,
        conv: &str,
        rest: &[&str],
        qv: &std::collections::HashMap<String, String>,
        body: &[u8],
    ) -> Response {
        #[derive(Deserialize)]
        struct AddIn {
            #[serde(default)]
            user_id: String,
            #[serde(default)]
            role: String,
        }
        #[derive(Deserialize)]
        struct EditIn {
            #[serde(default)]
            text: String,
            #[serde(default)]
            metadata: Option<Value>,
        }
        #[derive(Deserialize)]
        struct EmojiIn {
            #[serde(default)]
            emoji: String,
        }
        #[derive(Deserialize)]
        struct ReadIn {
            #[serde(default)]
            seq: i64,
        }
        #[derive(Deserialize)]
        struct TypingIn {
            #[serde(default)]
            step: String,
        }
        macro_rules! body {
            ($t:ty) => {
                match decode::<$t>(body) {
                    Ok(v) => v,
                    Err(e) => return Response::error(&e),
                }
            };
        }
        let seq_of = |s: &str| s.parse::<i64>().ok().filter(|n| *n >= 1);
        match (method, rest) {
            ("GET", []) => wrap(200, "conversation", self.get(sc, conv).await),
            ("PATCH", []) => {
                let raw = body!(Map<String, Value>);
                let input = UpdateInput {
                    title: match raw.get("title") {
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(Value::Null) | None => None,
                        Some(_) => {
                            return Response::error(&Error::invalid(
                                "title",
                                "The title must be a string.",
                            ))
                        }
                    },
                    metadata: raw.get("metadata").map(|v| {
                        if v.is_null() {
                            None
                        } else {
                            Some(v.clone())
                        }
                    }),
                    muted_until: match raw.get("muted_until") {
                        None => None,
                        Some(Value::Null) => Some(None),
                        Some(Value::String(s)) => Some(Some(s.clone())),
                        Some(_) => {
                            return Response::error(&Error::invalid(
                                "muted_until",
                                "muted_until must be an RFC 3339 time.",
                            ))
                        }
                    },
                    archived: raw.get("archived").and_then(Value::as_bool),
                };
                wrap(200, "conversation", self.update(sc, conv, input).await)
            }
            ("GET", ["members"]) => wrap(200, "members", self.members(sc, conv).await),
            ("POST", ["members"]) => {
                let input = body!(AddIn);
                if let Err(e) = self.add_member(sc, conv, &input.user_id, &input.role).await {
                    return Response::error(&e);
                }
                wrap(201, "members", self.members(sc, conv).await)
            }
            ("DELETE", ["members", user]) => match self.remove_member(sc, conv, user).await {
                Ok(()) => Response::empty(204),
                Err(e) => Response::error(&e),
            },
            ("GET", ["messages"]) => {
                let input = SyncInput {
                    after: int(qv.get("after")),
                    before: int(qv.get("before")),
                    limit: int(qv.get("limit")),
                    since_rev: qv
                        .get("since_rev")
                        .filter(|v| !v.is_empty())
                        .map(|v| v.parse().unwrap_or(0)),
                };
                match self.sync(sc, conv, input).await {
                    Ok(p) => Response::json(200, &p),
                    Err(e) => Response::error(&e),
                }
            }
            ("POST", ["messages"]) => {
                let input = body!(SendInput);
                match self.send(sc, conv, input).await {
                    Ok((m, created)) => {
                        Response::json(if created { 201 } else { 200 }, &json!({ "message": m }))
                    }
                    Err(e) => Response::error(&e),
                }
            }
            (_, ["messages", seq]) => {
                let Some(seq) = seq_of(seq) else {
                    return Response::error(&Error::not_found());
                };
                match method {
                    "PATCH" => {
                        let input = body!(EditIn);
                        wrap(
                            200,
                            "message",
                            self.edit(sc, conv, seq, input.text, input.metadata).await,
                        )
                    }
                    "DELETE" => wrap(200, "message", self.delete(sc, conv, seq).await),
                    _ => Response::error(&Error::new(405, "invalid", "Method not allowed.")),
                }
            }
            (_, ["messages", seq, "reactions"]) => {
                let Some(seq) = seq_of(seq) else {
                    return Response::error(&Error::not_found());
                };
                let (emoji, add) = match method {
                    "POST" => (body!(EmojiIn).emoji, true),
                    "DELETE" => (qv.get("emoji").cloned().unwrap_or_default(), false),
                    _ => {
                        return Response::error(&Error::new(405, "invalid", "Method not allowed."))
                    }
                };
                wrap(200, "message", self.react(sc, conv, seq, &emoji, add).await)
            }
            ("POST", ["read"]) => {
                let input = body!(ReadIn);
                match self.read(sc, conv, input.seq).await {
                    Ok((last, unread)) => {
                        Response::json(200, &json!({ "last_read_seq": last, "unread": unread }))
                    }
                    Err(e) => Response::error(&e),
                }
            }
            ("POST", ["typing"]) => {
                let input = body!(TypingIn);
                match self.typing(sc, conv, &input.step).await {
                    Ok(()) => Response::empty(204),
                    Err(e) => Response::error(&e),
                }
            }
            ("GET", ["search"]) => wrap(
                200,
                "messages",
                self.search(sc, conv, qv.get("q").map(String::as_str).unwrap_or(""))
                    .await,
            ),
            _ => Response::error(&Error::not_found()),
        }
    }
}
