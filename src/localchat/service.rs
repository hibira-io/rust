use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};

use super::store::{Arg, Cell, Col, Exec, Store, Transaction};
use super::types::*;

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Returns display names for user IDs (shown as `name` on members and
/// messages).
pub type NamesFn = Arc<
    dyn Fn(Vec<String>) -> BoxFuture<'static, Result<HashMap<String, User>, Error>> + Send + Sync,
>;
/// The app's policy hook: an `Err` denies the action (403, or the error's own
/// status).
pub type AuthorizeFn =
    Arc<dyn Fn(User, Action, String) -> BoxFuture<'static, Result<(), Error>> + Send + Sync>;
/// Runs after a member was removed (conversation ID, user ID), for example to
/// terminate their Hibira connections.
pub type RemovedFn = Arc<dyn Fn(String, String) -> BoxFuture<'static, ()> + Send + Sync>;

/// Sends one hint to a Hibira channel; `data` is a JSON object.
pub trait Publisher: Send + Sync {
    fn publish<'a>(
        &'a self,
        channel: &'a str,
        event: &'a str,
        data: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishError>>;
}

/// Why a publish failed: the HTTP status, or the error's kind. Never a body
/// that could echo content.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{}", self.reason())]
pub struct PublishError {
    pub status: Option<u16>,
    pub kind: String,
}

impl PublishError {
    pub fn status(status: u16) -> Self {
        Self {
            status: Some(status),
            kind: String::new(),
        }
    }
    pub fn kind(kind: impl Into<String>) -> Self {
        Self {
            status: None,
            kind: kind.into(),
        }
    }
    pub(crate) fn reason(&self) -> String {
        match self.status {
            Some(s) => format!("http {s}"),
            None => self.kind.chars().take(500).collect(),
        }
    }
}

/// Configures a [`Service`].
#[derive(Clone)]
pub struct Config {
    /// Prefix of the table names. Default `chat_`.
    pub prefix: String,
    /// Scope every query by tenant (another tenant's conversation is a 404).
    pub tenancy: bool,
    pub names: Option<NamesFn>,
    pub authorize: Option<AuthorizeFn>,
    pub removed: Option<RemovedFn>,
    /// Sends ephemeral typing hints. Stored changes always go through the
    /// outbox. Without it typing is a no-op.
    pub publisher: Option<Arc<dyn Publisher>>,
    /// The longest message in characters. Default 4000.
    pub max_text: usize,
    /// Per-user limits per minute; `None` turns a limit off. Defaults 30 and 120.
    pub sends_per_minute: Option<u32>,
    pub reads_per_minute: Option<u32>,
    /// The clock. Default `Timestamp::now`.
    pub now: fn() -> Timestamp,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: "chat_".into(),
            tenancy: false,
            names: None,
            authorize: None,
            removed: None,
            publisher: None,
            max_text: 4000,
            sends_per_minute: Some(30),
            reads_per_minute: Some(120),
            now: Timestamp::now,
        }
    }
}

/// A customer-managed chat backend over the app's own database.
pub struct Service<S: Store> {
    pub(crate) store: S,
    pub(crate) cfg: Config,
    pub(crate) limiter: Mutex<(i64, HashMap<String, u32>)>,
}

/// Starts a conversation.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateInput {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// Changes a conversation. Title and metadata need owner or admin;
/// muted_until and archived are the member's own. `Some(None)` clears.
#[derive(Debug, Clone, Default)]
pub struct UpdateInput {
    pub title: Option<String>,
    pub metadata: Option<Option<Value>>,
    pub muted_until: Option<Option<String>>,
    pub archived: Option<bool>,
}

/// A new message.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SendInput {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub reply_to: Option<i64>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// Pages through a user's conversations.
#[derive(Debug, Clone, Default)]
pub struct ListInput {
    pub cursor: String,
    pub limit: i64,
    pub archived: Option<bool>,
}

/// Reads messages: `before` for history, otherwise `after` and `since_rev`.
#[derive(Debug, Clone, Default)]
pub struct SyncInput {
    pub after: i64,
    pub since_rev: Option<i64>,
    pub before: i64,
    pub limit: i64,
}

pub(crate) struct ConvRow {
    pub(crate) conv: Conversation,
    pub(crate) member_id: i64,
}

const CONV_COLS: &[Col] = &[
    Col::Text,
    Col::Text,
    Col::Text,
    Col::Text,
    Col::Text,
    Col::Json,
    Col::Int,
    Col::Int,
    Col::Time,
    Col::Time,
    Col::Int,
    Col::Text,
    Col::Int,
    Col::Time,
    Col::Time,
    Col::Int,
];
const CONV_SELECT: &str = "c.id, c.tenant_id, c.type, c.title, c.visibility, c.metadata, c.last_seq, c.rev, c.last_message_at, c.created_at, \
m.id, m.role, m.last_read_seq, m.muted_until, m.archived_at, \
(SELECT COUNT(*) FROM {p}messages x WHERE x.conversation_id = c.id AND x.seq > m.last_read_seq AND x.kind = 'text' AND x.deleted_at IS NULL AND x.sender_id <> m.user_id)";

const MSG_COLS: &[Col] = &[
    Col::Text,
    Col::Int,
    Col::Int,
    Col::Text,
    Col::Text,
    Col::Text,
    Col::Json,
    Col::Int,
    Col::Text,
    Col::Time,
    Col::Time,
    Col::Time,
];
const MSG_SELECT: &str = "SELECT id, seq, rev, sender_id, kind, text, metadata, reply_to_seq, client_id, created_at, edited_at, deleted_at FROM {p}messages WHERE ";

fn json_cell(c: &Cell) -> Option<Value> {
    let s = c.opt_text()?;
    match serde_json::from_str::<Value>(&s) {
        Ok(Value::Null) | Err(_) => None,
        Ok(v) => Some(v),
    }
}

fn opt(s: &str) -> Arg {
    if s.is_empty() {
        Arg::Text(None)
    } else {
        Arg::Text(Some(s.to_string()))
    }
}

fn json_arg(v: &Option<Value>) -> Arg {
    match v {
        None | Some(Value::Null) => Arg::Json(None),
        Some(v) => Arg::Json(Some(v.to_string())),
    }
}

fn check_object(field: &str, v: &Option<Value>) -> Result<(), Error> {
    match v {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(_)) => {
            if v.as_ref().map(|v| v.to_string().len()).unwrap_or(0) > 16 * 1024 {
                Err(Error::invalid(
                    field,
                    format!("{field} may be at most 16 KB."),
                ))
            } else {
                Ok(())
            }
        }
        Some(_) => Err(Error::invalid(
            field,
            format!("{field} must be a JSON object."),
        )),
    }
}

pub(crate) fn clamp_limit(n: i64, def: i64) -> i64 {
    if n <= 0 {
        def
    } else {
        n.min(100)
    }
}

fn direct_key(tenant: &str, a: &str, b: &str) -> String {
    let (x, y) = if a <= b { (a, b) } else { (b, a) };
    format!("{tenant}|{x}|{y}")
}

impl<S: Store> Service<S> {
    /// Returns the service over `store`.
    pub fn new(store: S, mut cfg: Config) -> Result<Self, Error> {
        if cfg.prefix.is_empty() {
            cfg.prefix = "chat_".into();
        }
        if !cfg
            .prefix
            .chars()
            .all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            return Err(Error::internal(format!(
                "table prefix {:?} may only hold letters, digits and _",
                cfg.prefix
            )));
        }
        if cfg.max_text == 0 {
            cfg.max_text = 4000;
        }
        Ok(Self {
            store,
            cfg,
            limiter: Mutex::new((0, HashMap::new())),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub(crate) fn now(&self) -> Timestamp {
        // microsecond precision, like the timestamp(6) columns
        let t = (self.cfg.now)();
        Timestamp::from_microsecond(t.as_microsecond()).unwrap_or(t)
    }

    pub(crate) fn sql(&self, q: &str) -> String {
        self.store
            .dialect()
            .rebind(&q.replace("{p}", &self.cfg.prefix))
    }

    pub(crate) async fn q<E: Exec>(
        &self,
        x: &mut E,
        q: &str,
        args: Vec<Arg>,
        cols: &'static [Col],
    ) -> Result<Vec<Vec<Cell>>, Error> {
        Ok(x.query(self.sql(q), args, cols).await?)
    }

    pub(crate) async fn x<E: Exec>(
        &self,
        x: &mut E,
        q: &str,
        args: Vec<Arg>,
    ) -> Result<u64, Error> {
        Ok(x.execute(self.sql(q), args).await?)
    }

    async fn authorize(&self, sc: &Scope, action: Action, conv: &str) -> Result<(), Error> {
        let Some(f) = &self.cfg.authorize else {
            return Ok(());
        };
        match f(sc.user.clone(), action, conv.to_string()).await {
            Ok(()) => Ok(()),
            Err(e) if e.status >= 400 && e.status < 500 => Err(e),
            Err(_) => Err(Error::forbidden("This action is not allowed.")),
        }
    }

    pub(crate) async fn outbox<E: Exec>(
        &self,
        x: &mut E,
        channel: String,
        event: &str,
        payload: Value,
    ) -> Result<(), Error> {
        let now = self.now();
        self.x(
            x,
            "INSERT INTO {p}outbox (channel, event, payload, attempts, available_at, created_at) VALUES (?, ?, ?, 0, ?, ?)",
            vec![
                channel.into(),
                event.into(),
                Arg::Json(Some(payload.to_string())),
                now.into(),
                now.into(),
            ],
        )
        .await?;
        Ok(())
    }

    /// Queues a conversation hint on every current member's user channel.
    async fn hint_members<E: Exec>(&self, x: &mut E, conv: &str, rev: i64) -> Result<(), Error> {
        for id in self.member_ids(x, conv).await? {
            self.outbox(
                x,
                user_channel(&id),
                "conversation",
                json!({ "id": conv, "rev": rev }),
            )
            .await?;
        }
        Ok(())
    }

    async fn member_ids<E: Exec>(&self, x: &mut E, conv: &str) -> Result<Vec<String>, Error> {
        let rows = self
            .q(
                x,
                "SELECT user_id FROM {p}conversation_members WHERE conversation_id = ? AND left_at IS NULL ORDER BY id",
                vec![conv.into()],
                &[Col::Text],
            )
            .await?;
        Ok(rows.iter().map(|r| r[0].text()).collect())
    }

    /// Raises the conversation's rev (and seq for a message) and returns the
    /// new values. As the first write of a transaction it takes the
    /// conversation's row lock, so seqs are allocated one at a time.
    async fn bump<E: Exec>(
        &self,
        x: &mut E,
        conv: &str,
        message: bool,
    ) -> Result<(i64, i64), Error> {
        let now = self.now();
        let n = if message {
            self.x(x, "UPDATE {p}conversations SET last_seq = last_seq + 1, rev = rev + 1, last_message_at = ?, updated_at = ? WHERE id = ?",
                vec![now.into(), now.into(), conv.into()]).await?
        } else {
            self.x(
                x,
                "UPDATE {p}conversations SET rev = rev + 1, updated_at = ? WHERE id = ?",
                vec![now.into(), conv.into()],
            )
            .await?
        };
        if n == 0 {
            return Err(Error::not_found());
        }
        let rows = self
            .q(
                x,
                "SELECT last_seq, rev FROM {p}conversations WHERE id = ?",
                vec![conv.into()],
                &[Col::Int, Col::Int],
            )
            .await?;
        let r = rows.first().ok_or_else(Error::not_found)?;
        Ok((r[0].int(), r[1].int()))
    }

    fn conv_row(&self, r: &[Cell]) -> ConvRow {
        let id = r[0].text();
        let muted = r[13].time().is_some_and(|t| t > self.now());
        ConvRow {
            conv: Conversation {
                channel: conversation_channel(&id),
                id,
                kind: r[2].text(),
                title: r[3].opt_text(),
                visibility: r[4].text(),
                metadata: json_cell(&r[5]),
                last_seq: r[6].int(),
                rev: r[7].int(),
                last_message_at: r[8].time(),
                role: r[11].text(),
                last_read_seq: r[12].int(),
                muted,
                archived: r[14].time().is_some() || !matches!(r[14], Cell::Null),
                unread: r[15].int(),
                members: Vec::new(),
            },
            member_id: r[10].int(),
        }
    }

    fn tenant_clause(&self, sc: &Scope, args: &mut Vec<Arg>) -> &'static str {
        if !self.cfg.tenancy {
            return "";
        }
        args.push(sc.tenant.clone().into());
        " AND c.tenant_id = ?"
    }

    /// The conversation as `sc`'s user sees it, or not_found when they are
    /// not a current member (or it is another tenant's).
    pub(crate) async fn member<E: Exec>(
        &self,
        x: &mut E,
        sc: &Scope,
        conv: &str,
    ) -> Result<ConvRow, Error> {
        let mut args: Vec<Arg> = vec![conv.into(), sc.user.id.clone().into()];
        let where_ = self.tenant_clause(sc, &mut args);
        let q = format!(
            "SELECT {CONV_SELECT} FROM {{p}}conversation_members m JOIN {{p}}conversations c ON c.id = m.conversation_id WHERE c.id = ? AND m.user_id = ? AND m.left_at IS NULL{where_}"
        );
        let rows = self.q(x, &q, args, CONV_COLS).await?;
        rows.first()
            .map(|r| self.conv_row(r))
            .ok_or_else(Error::not_found)
    }

    async fn authorize_member(&self, sc: &Scope, conv: &str) -> Result<ConvRow, Error> {
        self.member(&mut self.store.conn(), sc, conv).await
    }

    // ---- conversations ----

    /// Starts a conversation with `sc`'s user as owner. A direct
    /// conversation with the same person is returned (`false`) instead of a
    /// second one.
    pub async fn create(
        &self,
        sc: &Scope,
        mut input: CreateInput,
    ) -> Result<(Conversation, bool), Error> {
        if input.kind != "direct" && input.kind != "group" {
            return Err(Error::invalid("type", "Type must be direct or group."));
        }
        if input.visibility.is_empty() {
            input.visibility = "private".into();
        }
        if input.visibility != "private" && input.visibility != "public" {
            return Err(Error::invalid(
                "visibility",
                "Visibility must be private or public.",
            ));
        }
        check_object("metadata", &input.metadata)?;
        if input
            .title
            .as_ref()
            .is_some_and(|t| t.chars().count() > 255)
        {
            return Err(Error::invalid(
                "title",
                "The title may be at most 255 characters.",
            ));
        }
        let mut others = Vec::new();
        let mut seen = HashSet::from([sc.user.id.clone()]);
        for id in &input.members {
            if id.is_empty() || id.len() > 64 {
                return Err(Error::invalid(
                    "members",
                    "Member IDs are 1 to 64 characters.",
                ));
            }
            if seen.insert(id.clone()) {
                others.push(id.clone());
            }
        }
        if others.len() > 500 {
            return Err(Error::invalid(
                "members",
                "A conversation starts with at most 500 members.",
            ));
        }
        self.authorize(sc, Action::Create, "").await?;
        let mut key = String::new();
        if input.kind == "direct" {
            if others.len() != 1 {
                return Err(Error::invalid(
                    "members",
                    "A direct conversation has exactly one other member.",
                ));
            }
            key = direct_key(&sc.tenant, &sc.user.id, &others[0]);
            if let Some(c) = self.reopen_direct(sc, &key).await? {
                return Ok((c, false));
            }
        }
        let id = super::ulid::new_ulid(self.now());
        let res = self.create_tx(sc, &input, &others, &id, &key).await;
        if let Err(e) = res {
            if !key.is_empty() && e.is_unique() {
                if let Some(c) = self.reopen_direct(sc, &key).await? {
                    return Ok((c, false));
                }
            }
            return Err(e);
        }
        Ok((self.get(sc, &id).await?, true))
    }

    async fn create_tx(
        &self,
        sc: &Scope,
        input: &CreateInput,
        others: &[String],
        id: &str,
        key: &str,
    ) -> Result<(), Error> {
        let now = self.now();
        let mut tx = self.store.begin().await?;
        self.x(&mut tx, "INSERT INTO {p}conversations (id, tenant_id, type, direct_key, title, visibility, metadata, last_seq, rev, created_by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, 0, 1, ?, ?, ?)",
            vec![id.into(), opt(&sc.tenant), input.kind.clone().into(), opt(key), input.title.clone().into(), input.visibility.clone().into(), json_arg(&input.metadata), sc.user.id.clone().into(), now.into(), now.into()]).await?;
        let mut all = vec![sc.user.id.clone()];
        all.extend(others.iter().cloned());
        for (i, uid) in all.iter().enumerate() {
            let role = if i == 0 && input.kind == "group" {
                ROLE_OWNER
            } else {
                ROLE_MEMBER
            };
            self.x(&mut tx, "INSERT INTO {p}conversation_members (conversation_id, user_id, role, last_read_seq, joined_at) VALUES (?, ?, ?, 0, ?)",
                vec![id.into(), uid.clone().into(), role.into(), now.into()]).await?;
        }
        self.hint_members(&mut tx, id, 1).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The existing direct conversation for `key`, adding back either person
    /// who had left.
    async fn reopen_direct(&self, sc: &Scope, key: &str) -> Result<Option<Conversation>, Error> {
        let rows = self
            .q(
                &mut self.store.conn(),
                "SELECT id FROM {p}conversations WHERE direct_key = ?",
                vec![key.into()],
                &[Col::Text],
            )
            .await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let id = row[0].text();
        let mut tx = self.store.begin().await?;
        let (_, rev) = self.bump(&mut tx, &id, false).await?;
        let n = self
            .x(
                &mut tx,
                "UPDATE {p}conversation_members SET left_at = NULL WHERE conversation_id = ? AND left_at IS NOT NULL",
                vec![id.clone().into()],
            )
            .await?;
        if n > 0 {
            self.hint_members(&mut tx, &id, rev).await?;
            tx.commit().await?;
        } else {
            drop(tx); // nothing changed: roll the rev bump back
        }
        Ok(Some(self.get(sc, &id).await?))
    }

    /// One conversation with its members.
    pub async fn get(&self, sc: &Scope, conv: &str) -> Result<Conversation, Error> {
        let c = self.authorize_member(sc, conv).await?;
        self.authorize(sc, Action::View, conv).await?;
        let mut conv_out = c.conv;
        conv_out.members = self.members(sc, conv).await?;
        Ok(conv_out)
    }

    /// `sc`'s user's conversations, latest activity first, and the cursor of
    /// the next page.
    pub async fn list(
        &self,
        sc: &Scope,
        input: ListInput,
    ) -> Result<(Vec<Conversation>, Option<String>), Error> {
        let limit = clamp_limit(input.limit, 50);
        let mut offset = 0i64;
        if !input.cursor.is_empty() {
            offset = super::http::decode_cursor(&input.cursor)
                .ok_or_else(|| Error::invalid("cursor", "The cursor is not valid."))?;
        }
        let mut args: Vec<Arg> = vec![sc.user.id.clone().into()];
        let mut where_ = self.tenant_clause(sc, &mut args).to_string();
        match input.archived {
            Some(true) => where_.push_str(" AND m.archived_at IS NOT NULL"),
            Some(false) => where_.push_str(" AND m.archived_at IS NULL"),
            None => {}
        }
        args.push((limit + 1).into());
        args.push(offset.into());
        let q = format!("SELECT {CONV_SELECT} FROM {{p}}conversation_members m JOIN {{p}}conversations c ON c.id = m.conversation_id WHERE m.user_id = ? AND m.left_at IS NULL{where_} ORDER BY COALESCE(c.last_message_at, c.created_at) DESC, c.id DESC LIMIT ? OFFSET ?");
        let rows = self.q(&mut self.store.conn(), &q, args, CONV_COLS).await?;
        let mut out: Vec<Conversation> = rows.iter().map(|r| self.conv_row(r).conv).collect();
        let mut next = None;
        if out.len() as i64 > limit {
            out.truncate(limit as usize);
            next = Some(super::http::encode_cursor(offset + limit));
        }
        Ok((out, next))
    }

    /// The current members of a conversation `sc`'s user is in.
    pub async fn members(&self, sc: &Scope, conv: &str) -> Result<Vec<Member>, Error> {
        let mut x = self.store.conn();
        self.member(&mut x, sc, conv).await?;
        let rows = self
            .q(
                &mut x,
                "SELECT user_id, role, last_read_seq, joined_at FROM {p}conversation_members WHERE conversation_id = ? AND left_at IS NULL ORDER BY id",
                vec![conv.into()],
                &[Col::Text, Col::Text, Col::Int, Col::Time],
            )
            .await?;
        drop(x);
        let mut out: Vec<Member> = rows
            .iter()
            .map(|r| Member {
                user_id: r[0].text(),
                role: r[1].text(),
                name: String::new(),
                last_read_seq: r[2].int(),
                joined_at: r[3].time(),
            })
            .collect();
        let names = self
            .names(out.iter().map(|m| m.user_id.clone()).collect())
            .await?;
        for m in &mut out {
            if let Some(u) = names.get(&m.user_id) {
                m.name = u.name.clone();
            }
        }
        Ok(out)
    }

    async fn names(&self, ids: Vec<String>) -> Result<HashMap<String, User>, Error> {
        match &self.cfg.names {
            Some(f) if !ids.is_empty() => f(ids).await,
            _ => Ok(HashMap::new()),
        }
    }

    /// Applies `input` and returns the conversation.
    pub async fn update(
        &self,
        sc: &Scope,
        conv: &str,
        input: UpdateInput,
    ) -> Result<Conversation, Error> {
        let c = self.authorize_member(sc, conv).await?;
        if let Some(m) = &input.metadata {
            check_object("metadata", m)?;
        }
        let shared = input.title.is_some() || input.metadata.is_some();
        if shared {
            if c.conv.role == ROLE_MEMBER {
                return Err(Error::forbidden(
                    "Only an owner or admin can change the conversation.",
                ));
            }
            self.authorize(sc, Action::Update, conv).await?;
        }
        let muted = match &input.muted_until {
            Some(Some(s)) => Some(Some(s.parse::<Timestamp>().map_err(|_| {
                Error::invalid("muted_until", "muted_until must be an RFC 3339 time.")
            })?)),
            Some(None) => Some(None),
            None => None,
        };
        let mut tx = self.store.begin().await?;
        let mut rev = 0;
        if shared {
            rev = self.bump(&mut tx, conv, false).await?.1;
        }
        if let Some(m) = muted {
            self.x(
                &mut tx,
                "UPDATE {p}conversation_members SET muted_until = ? WHERE id = ?",
                vec![Arg::Time(m), c.member_id.into()],
            )
            .await?;
        }
        if let Some(a) = input.archived {
            let at = if a { Some(self.now()) } else { None };
            self.x(
                &mut tx,
                "UPDATE {p}conversation_members SET archived_at = ? WHERE id = ?",
                vec![Arg::Time(at), c.member_id.into()],
            )
            .await?;
        }
        if shared {
            if let Some(t) = &input.title {
                self.x(
                    &mut tx,
                    "UPDATE {p}conversations SET title = ? WHERE id = ?",
                    vec![t.clone().into(), conv.into()],
                )
                .await?;
            }
            if let Some(m) = &input.metadata {
                self.x(
                    &mut tx,
                    "UPDATE {p}conversations SET metadata = ? WHERE id = ?",
                    vec![json_arg(m), conv.into()],
                )
                .await?;
            }
            self.hint_members(&mut tx, conv, rev).await?;
        }
        tx.commit().await?;
        self.get(sc, conv).await
    }

    /// Adds `user_id` to a group (owner or admin only).
    pub async fn add_member(
        &self,
        sc: &Scope,
        conv: &str,
        user_id: &str,
        role: &str,
    ) -> Result<(), Error> {
        let c = self.authorize_member(sc, conv).await?;
        if user_id.is_empty() || user_id.len() > 64 {
            return Err(Error::invalid("user_id", "user_id is 1 to 64 characters."));
        }
        let role = if role.is_empty() { ROLE_MEMBER } else { role };
        if role != ROLE_MEMBER && role != ROLE_ADMIN {
            return Err(Error::invalid("role", "Role must be admin or member."));
        }
        if c.conv.kind != "group" {
            return Err(Error::forbidden("Members can only be added to a group."));
        }
        if c.conv.role == ROLE_MEMBER {
            return Err(Error::forbidden("Only an owner or admin can add members."));
        }
        self.authorize(sc, Action::AddMember, conv).await?;
        let now = self.now();
        let mut tx = self.store.begin().await?;
        let (_, rev) = self.bump(&mut tx, conv, false).await?;
        let n = self.x(&mut tx, "UPDATE {p}conversation_members SET left_at = NULL, role = ?, joined_at = ? WHERE conversation_id = ? AND user_id = ? AND left_at IS NOT NULL",
            vec![role.into(), now.into(), conv.into(), user_id.into()]).await?;
        if n == 0 {
            let rows = self.q(&mut tx, "SELECT COUNT(*) FROM {p}conversation_members WHERE conversation_id = ? AND user_id = ?",
                vec![conv.into(), user_id.into()], &[Col::Int]).await?;
            if rows.first().map(|r| r[0].int()).unwrap_or(0) > 0 {
                return Ok(()); // already a member: roll back the bump
            }
            self.x(&mut tx, "INSERT INTO {p}conversation_members (conversation_id, user_id, role, last_read_seq, joined_at) VALUES (?, ?, ?, 0, ?)",
                vec![conv.into(), user_id.into(), role.into(), now.into()]).await?;
        }
        self.hint_members(&mut tx, conv, rev).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes `user_id` (owner/admin), or lets `sc`'s user leave. The removed
    /// user's API calls and channel auth fail at once.
    pub async fn remove_member(&self, sc: &Scope, conv: &str, user_id: &str) -> Result<(), Error> {
        let c = self.authorize_member(sc, conv).await?;
        if user_id != sc.user.id {
            if c.conv.role == ROLE_MEMBER {
                return Err(Error::forbidden(
                    "Only an owner or admin can remove members.",
                ));
            }
            let rows = self.q(&mut self.store.conn(), "SELECT role FROM {p}conversation_members WHERE conversation_id = ? AND user_id = ? AND left_at IS NULL",
                vec![conv.into(), user_id.into()], &[Col::Text]).await?;
            let role = rows
                .first()
                .map(|r| r[0].text())
                .ok_or_else(Error::not_found)?;
            if role == ROLE_OWNER || (role == ROLE_ADMIN && c.conv.role != ROLE_OWNER) {
                return Err(Error::forbidden("You cannot remove this member."));
            }
        }
        self.authorize(sc, Action::RemoveMember, conv).await?;
        let mut tx = self.store.begin().await?;
        let (_, rev) = self.bump(&mut tx, conv, false).await?;
        self.x(&mut tx, "UPDATE {p}conversation_members SET left_at = ? WHERE conversation_id = ? AND user_id = ? AND left_at IS NULL",
            vec![self.now().into(), conv.into(), user_id.into()]).await?;
        self.outbox(
            &mut tx,
            conversation_channel(conv),
            "member.removed",
            json!({ "user": user_id }),
        )
        .await?;
        self.outbox(
            &mut tx,
            user_channel(user_id),
            "conversation.removed",
            json!({ "id": conv }),
        )
        .await?;
        self.hint_members(&mut tx, conv, rev).await?;
        tx.commit().await?;
        if let Some(f) = &self.cfg.removed {
            f(conv.to_string(), user_id.to_string()).await;
        }
        Ok(())
    }

    // ---- messages ----

    async fn messages<E: Exec>(
        &self,
        x: &mut E,
        where_: &str,
        args: Vec<Arg>,
    ) -> Result<Vec<Message>, Error> {
        let rows = self
            .q(x, &format!("{MSG_SELECT}{where_}"), args, MSG_COLS)
            .await?;
        let mut msgs: Vec<Message> = rows
            .iter()
            .map(|r| Message {
                id: r[0].text(),
                seq: r[1].int(),
                rev: r[2].int(),
                sender: r[3].opt_text(),
                name: String::new(),
                kind: r[4].text(),
                text: r[5].text(),
                metadata: json_cell(&r[6]),
                reply_to: r[7].opt_int(),
                client_id: r[8].opt_text(),
                reactions: BTreeMap::new(),
                created_at: r[9].time(),
                edited_at: r[10].time(),
                deleted_at: r[11].time(),
            })
            .collect();
        self.decorate(x, &mut msgs).await?;
        Ok(msgs)
    }

    /// Adds reactions and sender names.
    async fn decorate<E: Exec>(&self, x: &mut E, msgs: &mut [Message]) -> Result<(), Error> {
        if msgs.is_empty() {
            return Ok(());
        }
        let index: HashMap<String, usize> = msgs
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.clone(), i))
            .collect();
        let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
        for chunk in ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let rows = self
                .q(
                    x,
                    &format!("SELECT message_id, emoji, user_id FROM {{p}}reactions WHERE message_id IN ({marks}) ORDER BY id"),
                    chunk.iter().map(Arg::from).collect(),
                    &[Col::Text, Col::Text, Col::Text],
                )
                .await?;
            for r in rows {
                if let Some(&i) = index.get(&r[0].text()) {
                    msgs[i]
                        .reactions
                        .entry(r[1].text())
                        .or_default()
                        .push(r[2].text());
                }
            }
        }
        let mut senders: Vec<String> = msgs.iter().filter_map(|m| m.sender.clone()).collect();
        senders.sort();
        senders.dedup();
        let names = self.names(senders).await?;
        for m in msgs.iter_mut() {
            if let Some(u) = m.sender.as_ref().and_then(|s| names.get(s)) {
                m.name = u.name.clone();
            }
        }
        Ok(())
    }

    async fn message<E: Exec>(&self, x: &mut E, conv: &str, seq: i64) -> Result<Message, Error> {
        self.messages(
            x,
            "conversation_id = ? AND seq = ?",
            vec![conv.into(), seq.into()],
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(Error::not_found)
    }

    fn check_text(&self, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Err(Error::invalid("text", "The message is empty."));
        }
        if text.chars().count() > self.cfg.max_text {
            return Err(Error::invalid(
                "text",
                format!(
                    "The message may be at most {} characters.",
                    self.cfg.max_text
                ),
            ));
        }
        Ok(())
    }

    /// Stores a message from `sc`'s user. A send with a client_id the same
    /// sender already used returns that message (`false`).
    pub async fn send(
        &self,
        sc: &Scope,
        conv: &str,
        input: SendInput,
    ) -> Result<(Message, bool), Error> {
        self.check_text(&input.text)?;
        if input.client_id.len() > 64 {
            return Err(Error::invalid(
                "client_id",
                "client_id may be at most 64 characters.",
            ));
        }
        check_object("metadata", &input.metadata)?;
        let c = self.authorize_member(sc, conv).await?;
        self.authorize(sc, Action::Send, conv).await?;
        if !input.client_id.is_empty() {
            if let Some(m) = self
                .by_client_id(conv, &sc.user.id, &input.client_id)
                .await?
            {
                return Ok((m, false));
            }
        }
        if let Some(r) = input.reply_to {
            if r < 1 || r > c.conv.last_seq {
                return Err(Error::invalid(
                    "reply_to",
                    "reply_to is not a message of this conversation.",
                ));
            }
        }
        let id = super::ulid::new_ulid(self.now());
        match self.send_tx(sc, conv, &input, &id).await {
            Ok(seq) => Ok((self.message(&mut self.store.conn(), conv, seq).await?, true)),
            Err(e) => {
                if !input.client_id.is_empty() && e.is_unique() {
                    if let Some(m) = self
                        .by_client_id(conv, &sc.user.id, &input.client_id)
                        .await?
                    {
                        return Ok((m, false));
                    }
                }
                Err(e)
            }
        }
    }

    async fn send_tx(
        &self,
        sc: &Scope,
        conv: &str,
        input: &SendInput,
        id: &str,
    ) -> Result<i64, Error> {
        let mut tx = self.store.begin().await?;
        let (seq, rev) = self.bump(&mut tx, conv, true).await?;
        self.x(&mut tx, "INSERT INTO {p}messages (id, conversation_id, seq, rev, sender_id, kind, text, metadata, reply_to_seq, client_id, created_at) VALUES (?, ?, ?, ?, ?, 'text', ?, ?, ?, ?, ?)",
            vec![id.into(), conv.into(), seq.into(), rev.into(), sc.user.id.clone().into(), input.text.clone().into(), json_arg(&input.metadata), Arg::Int(input.reply_to), opt(&input.client_id), self.now().into()]).await?;
        self.outbox(
            &mut tx,
            conversation_channel(conv),
            "message",
            json!({ "seq": seq, "from": sc.user.id, "rev": rev }),
        )
        .await?;
        self.hint_members(&mut tx, conv, rev).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn by_client_id(
        &self,
        conv: &str,
        sender: &str,
        client_id: &str,
    ) -> Result<Option<Message>, Error> {
        Ok(self
            .messages(
                &mut self.store.conn(),
                "conversation_id = ? AND sender_id = ? AND client_id = ?",
                vec![conv.into(), sender.into(), client_id.into()],
            )
            .await?
            .into_iter()
            .next())
    }

    /// The messages after a seq plus the older ones that changed since a rev
    /// (edits, deletes, reactions), or a page of history.
    pub async fn sync(&self, sc: &Scope, conv: &str, input: SyncInput) -> Result<Page, Error> {
        let c = self.authorize_member(sc, conv).await?;
        self.authorize(sc, Action::View, conv).await?;
        let limit = clamp_limit(input.limit, 50);
        let mut page = Page {
            messages: vec![],
            changes: vec![],
            rev: c.conv.rev,
            last_seq: c.conv.last_seq,
            has_more: false,
        };
        let mut x = self.store.conn();
        if input.before > 0 {
            let mut msgs = self
                .messages(
                    &mut x,
                    "conversation_id = ? AND seq < ? ORDER BY seq DESC LIMIT ?",
                    vec![conv.into(), input.before.into(), (limit + 1).into()],
                )
                .await?;
            if msgs.len() as i64 > limit {
                msgs.truncate(limit as usize);
                page.has_more = true;
            }
            msgs.reverse();
            page.messages = msgs;
            return Ok(page);
        }
        let mut msgs = self
            .messages(
                &mut x,
                "conversation_id = ? AND seq > ? ORDER BY seq LIMIT ?",
                vec![conv.into(), input.after.into(), (limit + 1).into()],
            )
            .await?;
        if msgs.len() as i64 > limit {
            msgs.truncate(limit as usize);
            page.has_more = true;
        }
        page.messages = msgs;
        if let (Some(since), true) = (input.since_rev, input.after > 0) {
            const MAX: usize = 100;
            let mut changes = self.messages(&mut x, "conversation_id = ? AND seq <= ? AND rev > ? AND rev <= ? ORDER BY rev LIMIT ?",
                vec![conv.into(), input.after.into(), since.into(), c.conv.rev.into(), (MAX as i64 + 1).into()]).await?;
            if changes.len() > MAX {
                changes.truncate(MAX);
                page.rev = changes[MAX - 1].rev;
                page.has_more = true;
            }
            page.changes = changes;
        }
        Ok(page)
    }

    /// Runs one message change in a transaction: bumps the rev, lets `apply`
    /// write it, stamps the message and queues the hints. `apply` returns
    /// the event name, or an unchanged error to roll back.
    async fn change<F>(&self, conv: &str, seq: i64, apply: F) -> Result<Message, Error>
    where
        F: for<'t> FnOnce(
                &'t Self,
                &'t mut S::Tx<'_>,
                &'t Message,
            ) -> BoxFuture<'t, Result<&'static str, Error>>
            + Send,
    {
        let res: Result<(), Error> = async {
            let mut tx = self.store.begin().await?;
            let (_, rev) = self.bump(&mut tx, conv, false).await?;
            let m = self.message(&mut tx, conv, seq).await?;
            let event = apply(self, &mut tx, &m).await?;
            self.x(
                &mut tx,
                "UPDATE {p}messages SET rev = ? WHERE id = ?",
                vec![rev.into(), m.id.clone().into()],
            )
            .await?;
            self.outbox(
                &mut tx,
                conversation_channel(conv),
                event,
                json!({ "seq": seq, "rev": rev }),
            )
            .await?;
            self.hint_members(&mut tx, conv, rev).await?;
            tx.commit().await?;
            Ok(())
        }
        .await;
        match res {
            Err(e) if !e.is_unchanged() => Err(e),
            _ => self.message(&mut self.store.conn(), conv, seq).await,
        }
    }

    /// Changes the text (and metadata) of `sc`'s user's own message.
    pub async fn edit(
        &self,
        sc: &Scope,
        conv: &str,
        seq: i64,
        text: String,
        metadata: Option<Value>,
    ) -> Result<Message, Error> {
        self.check_text(&text)?;
        check_object("metadata", &metadata)?;
        let mut x = self.store.conn();
        self.member(&mut x, sc, conv).await?;
        let m = self.message(&mut x, conv, seq).await?;
        drop(x);
        if m.sender.as_deref() != Some(sc.user.id.as_str()) {
            return Err(Error::forbidden("Only the sender can edit a message."));
        }
        if m.deleted_at.is_some() {
            return Err(Error::conflict("The message was deleted."));
        }
        self.authorize(sc, Action::Edit, conv).await?;
        let now = self.now();
        self.change(conv, seq, move |s, tx, m| {
            let text = text.clone();
            let metadata = metadata.clone();
            Box::pin(async move {
                if m.deleted_at.is_some() {
                    return Err(Error::conflict("The message was deleted."));
                }
                if metadata.is_some() {
                    s.x(
                        tx,
                        "UPDATE {p}messages SET text = ?, edited_at = ?, metadata = ? WHERE id = ?",
                        vec![
                            text.into(),
                            now.into(),
                            json_arg(&metadata),
                            m.id.clone().into(),
                        ],
                    )
                    .await?;
                } else {
                    s.x(
                        tx,
                        "UPDATE {p}messages SET text = ?, edited_at = ? WHERE id = ?",
                        vec![text.into(), now.into(), m.id.clone().into()],
                    )
                    .await?;
                }
                Ok("message.updated")
            })
        })
        .await
    }

    /// Withdraws a message (its sender, or an owner/admin). It keeps its seq
    /// and clears text, metadata and reactions.
    pub async fn delete(&self, sc: &Scope, conv: &str, seq: i64) -> Result<Message, Error> {
        let mut x = self.store.conn();
        let c = self.member(&mut x, sc, conv).await?;
        let m = self.message(&mut x, conv, seq).await?;
        drop(x);
        let own = m.sender.as_deref() == Some(sc.user.id.as_str());
        if !own && c.conv.role == ROLE_MEMBER {
            return Err(Error::forbidden(
                "Only the sender or an admin can delete a message.",
            ));
        }
        self.authorize(sc, Action::Delete, conv).await?;
        if m.deleted_at.is_some() {
            return Ok(m);
        }
        let now = self.now();
        self.change(conv, seq, move |s, tx, m| {
            Box::pin(async move {
                if m.deleted_at.is_some() {
                    return Err(Error::unchanged());
                }
                s.x(tx, "UPDATE {p}messages SET text = '', metadata = NULL, deleted_at = ? WHERE id = ?", vec![now.into(), m.id.clone().into()]).await?;
                s.x(tx, "DELETE FROM {p}reactions WHERE message_id = ?", vec![m.id.clone().into()]).await?;
                Ok("message.deleted")
            })
        })
        .await
    }

    /// Adds (`add`) or removes `sc`'s user's reaction. Both are idempotent.
    pub async fn react(
        &self,
        sc: &Scope,
        conv: &str,
        seq: i64,
        emoji: &str,
        add: bool,
    ) -> Result<Message, Error> {
        if emoji.is_empty() || emoji.len() > 32 {
            return Err(Error::invalid("emoji", "emoji is 1 to 32 bytes."));
        }
        let mut x = self.store.conn();
        self.member(&mut x, sc, conv).await?;
        let m = self.message(&mut x, conv, seq).await?;
        drop(x);
        if add && m.deleted_at.is_some() {
            return Err(Error::conflict("The message was deleted."));
        }
        self.authorize(sc, Action::React, conv).await?;
        let has = m
            .reactions
            .get(emoji)
            .is_some_and(|u| u.contains(&sc.user.id));
        if has == add {
            return Ok(m);
        }
        let user = sc.user.id.clone();
        let emoji = emoji.to_string();
        let now = self.now();
        self.change(conv, seq, move |s, tx, m| {
            Box::pin(async move {
                let n = if add {
                    match s.x(tx, "INSERT INTO {p}reactions (message_id, user_id, emoji, created_at) VALUES (?, ?, ?, ?)", vec![m.id.clone().into(), user.into(), emoji.into(), now.into()]).await {
                        Err(e) if e.is_unique() => return Err(Error::unchanged()),
                        r => r?,
                    }
                } else {
                    s.x(tx, "DELETE FROM {p}reactions WHERE message_id = ? AND user_id = ? AND emoji = ?", vec![m.id.clone().into(), user.into(), emoji.into()]).await?
                };
                if n == 0 {
                    return Err(Error::unchanged());
                }
                Ok("reaction")
            })
        })
        .await
    }

    /// Marks `sc`'s user's messages read up to `seq`; it never moves back.
    /// Returns the read position and the unread count.
    pub async fn read(&self, sc: &Scope, conv: &str, seq: i64) -> Result<(i64, i64), Error> {
        let c = self.authorize_member(sc, conv).await?;
        let seq = seq.min(c.conv.last_seq);
        if seq > c.conv.last_read_seq {
            let mut tx = self.store.begin().await?;
            let n = self.x(&mut tx, "UPDATE {p}conversation_members SET last_read_seq = ? WHERE id = ? AND last_read_seq < ?", vec![seq.into(), c.member_id.into(), seq.into()]).await?;
            if n > 0 {
                self.outbox(
                    &mut tx,
                    conversation_channel(conv),
                    "read",
                    json!({ "user": sc.user.id, "seq": seq }),
                )
                .await?;
                self.outbox(
                    &mut tx,
                    user_channel(&sc.user.id),
                    "conversation",
                    json!({ "id": conv, "rev": c.conv.rev }),
                )
                .await?;
                tx.commit().await?;
            }
        }
        let c = self.authorize_member(sc, conv).await?;
        Ok((c.conv.last_read_seq, c.conv.unread))
    }

    /// Sends an ephemeral typing hint straight to the conversation's channel
    /// (not stored, not through the outbox).
    pub async fn typing(&self, sc: &Scope, conv: &str, step: &str) -> Result<(), Error> {
        self.authorize_member(sc, conv).await?;
        let Some(p) = &self.cfg.publisher else {
            return Ok(());
        };
        let mut data = json!({ "from": sc.user.id });
        if !step.is_empty() && step.len() <= 32 {
            data["step"] = step.into();
        }
        p.publish(&conversation_channel(conv), "typing", &data.to_string())
            .await
            .map_err(|e| Error::internal(e.reason()))
    }

    /// Messages of the conversation containing `query`.
    pub async fn search(&self, sc: &Scope, conv: &str, query: &str) -> Result<Vec<Message>, Error> {
        if query.trim().chars().count() < 2 {
            return Err(Error::invalid("q", "Search for at least 2 characters."));
        }
        let mut x = self.store.conn();
        self.member(&mut x, sc, conv).await?;
        let like = format!(
            "%{}%",
            query
                .to_lowercase()
                .replace('!', "!!")
                .replace('%', "!%")
                .replace('_', "!_")
        );
        let mut msgs = self
            .messages(&mut x, "conversation_id = ? AND deleted_at IS NULL AND LOWER(text) LIKE ? ESCAPE '!' ORDER BY seq DESC LIMIT 50", vec![conv.into(), like.into()])
            .await?;
        msgs.reverse();
        Ok(msgs)
    }

    /// Whether `sc`'s user may subscribe to `channel`: `private-chat.{id}`
    /// for current members, `private-chat-user.{id}` for that user. Use it in
    /// the framework's `/broadcasting/auth`.
    pub async fn authorize_channel(&self, sc: &Scope, channel: &str) -> Result<bool, Error> {
        if sc.user.id.is_empty() {
            return Ok(false);
        }
        if let Some(id) = channel.strip_prefix("private-chat-user.") {
            return Ok(id == sc.user.id);
        }
        if let Some(id) = channel.strip_prefix("private-chat.") {
            return match self.authorize_member(sc, id).await {
                Ok(_) => Ok(true),
                Err(e) if e.is_not_found() => Ok(false),
                Err(e) => Err(e),
            };
        }
        Ok(false)
    }

    pub(crate) fn later(&self, d: SignedDuration) -> Timestamp {
        self.now().saturating_add(d).unwrap_or_else(|_| self.now())
    }
}
