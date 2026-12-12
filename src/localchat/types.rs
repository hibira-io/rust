use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store::DbError;

/// The signed-in user as the app's identity resolver sees them. `id` is the
/// app's own key as a string (integer, UUID, ULID ... up to 64 characters).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

impl User {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }
}

/// Who is acting: the signed-in user and their tenant (empty without
/// tenancy).
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub user: User,
    pub tenant: String,
}

impl Scope {
    pub fn new(user: User) -> Self {
        Self {
            user,
            tenant: String::new(),
        }
    }
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = tenant.into();
        self
    }
}

/// A member of a conversation.
#[derive(Debug, Clone, Serialize)]
pub struct Member {
    pub user_id: String,
    pub role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub last_read_seq: i64,
    pub joined_at: Option<Timestamp>,
}

/// A conversation as the signed-in member sees it.
#[derive(Debug, Clone, Serialize)]
pub struct Conversation {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub visibility: String,
    pub metadata: Option<Value>,
    pub last_seq: i64,
    pub rev: i64,
    pub unread: i64,
    pub last_read_seq: i64,
    pub last_message_at: Option<Timestamp>,
    pub muted: bool,
    pub archived: bool,
    pub role: String,
    pub channel: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Member>,
}

/// A message in the shape of spec/openapi.yaml.
#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: String,
    pub seq: i64,
    pub rev: i64,
    pub sender: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub kind: String,
    pub text: String,
    pub metadata: Option<Value>,
    pub reply_to: Option<i64>,
    pub client_id: Option<String>,
    pub reactions: BTreeMap<String, Vec<String>>,
    pub created_at: Option<Timestamp>,
    pub edited_at: Option<Timestamp>,
    pub deleted_at: Option<Timestamp>,
}

/// The answer of [`Service::sync`](super::Service::sync).
#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub messages: Vec<Message>,
    pub changes: Vec<Message>,
    pub rev: i64,
    pub last_seq: i64,
    pub has_more: bool,
}

pub const ROLE_OWNER: &str = "owner";
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_MEMBER: &str = "member";

/// Actions the app's policy hook may deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Create,
    View,
    Update,
    AddMember,
    RemoveMember,
    Send,
    Edit,
    Delete,
    React,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Create => "conversation.create",
            Action::View => "conversation.view",
            Action::Update => "conversation.update",
            Action::AddMember => "member.add",
            Action::RemoveMember => "member.remove",
            Action::Send => "message.send",
            Action::Edit => "message.edit",
            Action::Delete => "message.delete",
            Action::React => "message.react",
        }
    }
}

/// An API error with the spec's code and HTTP status. Database and other
/// internal errors answer 500 without their text.
#[derive(Debug, Clone, Serialize)]
pub struct Error {
    #[serde(skip)]
    pub status: u16,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<BTreeMap<String, String>>,
    #[serde(skip)]
    pub(crate) internal: Option<String>,
    #[serde(skip)]
    pub(crate) unique: bool,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.internal {
            Some(i) => write!(f, "localchat: {}: {i}", self.code),
            None => write!(f, "localchat: {}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: None,
            internal: None,
            unique: false,
        }
    }
    /// A conversation or message that does not exist or that the user is
    /// not a member of (never 403, so IDs cannot be probed).
    pub fn not_found() -> Self {
        Self::new(404, "not_found", "Not found.")
    }
    pub fn unauthenticated() -> Self {
        Self::new(401, "unauthenticated", "Sign in to use chat.")
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, "forbidden", message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(409, "conflict", message)
    }
    pub fn invalid(field: &str, message: impl Into<String>) -> Self {
        let message = message.into();
        let mut e = Self::new(422, "invalid", message.clone());
        e.details = Some(BTreeMap::from([(field.to_string(), message)]));
        e
    }
    /// An internal error (answered as 500 "Something went wrong.").
    pub fn internal(message: impl Into<String>) -> Self {
        let mut e = Self::new(500, "error", "Something went wrong.");
        e.internal = Some(message.into());
        e
    }
    pub(crate) fn unchanged() -> Self {
        Self::new(200, "__unchanged", "")
    }
    pub(crate) fn is_unchanged(&self) -> bool {
        self.code == "__unchanged"
    }
    /// True for a unique-constraint violation from the store.
    pub fn is_unique(&self) -> bool {
        self.unique
    }
    pub fn is_not_found(&self) -> bool {
        self.code == "not_found"
    }
}

impl From<DbError> for Error {
    fn from(e: DbError) -> Self {
        let mut out = Self::internal(e.message);
        out.unique = e.unique;
        out
    }
}

/// The private channel of a conversation's hints.
pub fn conversation_channel(id: &str) -> String {
    format!("private-chat.{id}")
}

/// The private channel of a user's conversation-list hints.
pub fn user_channel(user_id: &str) -> String {
    format!("private-chat-user.{user_id}")
}
