//! Standard Matrix v3 sync, room and event shapes.
//!
//! Only the fields the client reads are modelled; everything else in an answer is
//! ignored by `serde` so newer homeservers do not break older clients.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MatrixSyncResponse {
    #[serde(default)]
    pub next_batch: String,
    #[serde(default)]
    pub rooms: SyncRooms,
    #[serde(default)]
    pub account_data: TimelinePart,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SyncRooms {
    #[serde(default)]
    pub join: BTreeMap<String, JoinedRoom>,
    #[serde(default)]
    pub leave: BTreeMap<String, LeftRoom>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct JoinedRoom {
    #[serde(default)]
    pub state: TimelinePart,
    #[serde(default)]
    pub timeline: TimelinePart,
    #[serde(default)]
    pub ephemeral: TimelinePart,
    #[serde(default)]
    pub account_data: TimelinePart,
    #[serde(default)]
    pub unread_notifications: Option<UnreadNotifications>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LeftRoom {
    #[serde(default)]
    pub state: TimelinePart,
    #[serde(default)]
    pub timeline: TimelinePart,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TimelinePart {
    #[serde(default)]
    pub events: Vec<RoomEvent>,
    #[serde(default)]
    pub limited: bool,
    #[serde(default)]
    pub prev_batch: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnreadNotifications {
    #[serde(default)]
    pub highlight_count: Option<u64>,
    #[serde(default)]
    pub notification_count: Option<u64>,
}

/// One room event. The `content` is kept as raw JSON: the shape depends on `type`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    #[serde(default)]
    pub origin_server_ts: Option<i64>,
    #[serde(default)]
    pub state_key: Option<String>,
    #[serde(default)]
    pub unsigned: Option<Unsigned>,
    #[serde(default)]
    pub content: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Unsigned {
    #[serde(default)]
    pub redacted_because: Option<Box<RoomEvent>>,
    #[serde(default)]
    pub relations: Option<Relations>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Relations {
    #[serde(default)]
    pub m_replace: Option<Box<RoomEvent>>,
    #[serde(default)]
    pub m_annotation: Option<Box<RoomEvent>>,
    #[serde(default)]
    pub m_thread: Option<Box<RoomEvent>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MessagesResponse {
    #[serde(default)]
    pub chunk: Vec<RoomEvent>,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub state: Vec<RoomEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthMetadata {
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub authorization_endpoint: String,
    #[serde(default)]
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OAuthTokenResponse {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClientRegistrationResponse {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendResponse {
    pub event_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhoamiResponse {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub is_guest: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProfileResponse {
    #[serde(default)]
    pub displayname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateRoomResponse {
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LoginFlowsResponse {
    #[serde(default)]
    pub flows: Vec<LoginFlow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LoginFlow {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub identity_providers: Vec<IdentityProvider>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IdentityProvider {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LoginResponse {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in_ms: Option<u64>,
    #[serde(default)]
    pub well_known: Option<WellKnown>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WellKnown {
    #[serde(default, rename = "m.homeserver")]
    pub homeserver: Option<WellKnownHomeserver>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WellKnownHomeserver {
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JoinedRoomsResponse {
    #[serde(default)]
    pub joined_rooms: Vec<String>,
}

/// The joined-room state the client keeps per room after a `/sync`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatrixRoomSnapshot {
    pub room_id: String,
    pub name: Option<String>,
    pub topic: Option<String>,
    pub avatar_mxc: Option<String>,
    pub canonical_alias: Option<String>,
    /// Latest `m.room.member` cast per user id.
    pub members: BTreeMap<String, MatrixMember>,
    /// Latest `m.room.message` / `m.room.encrypted` event per event id, in arrival order.
    pub timeline: Vec<RoomEvent>,
    /// The oldest timeline event still held in `timeline` (pagination boundary).
    pub timeline_oldest: Option<i64>,
    /// A timeline sync event arrived while this snapshot was being updated.
    pub timeline_changed: bool,
    /// The latest Matrix `/sync` batch token observed for this room.
    pub sync_batch: Option<String>,
    pub last_event_id: Option<String>,
    /// `m.room.create.room_type`; `m.space` marks a Matrix Space container.
    pub room_type: Option<String>,
    /// Child room ids from the latest `m.space.child` state events.
    pub space_children: BTreeSet<String>,
    /// Whether a sync or `createRoom` told the client this room is a direct chat.
    pub direct: bool,
    pub joined: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct MatrixMember {
    #[serde(default)]
    pub membership: String,
    #[serde(default, rename = "displayname")]
    pub display_name: Option<String>,
    #[serde(default, rename = "avatar_url")]
    pub avatar_url: Option<String>,
}

impl MatrixMember {
    pub fn joined(&self) -> bool {
        self.membership == "join"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixMembership {
    Join,
    Leave,
    Invite,
    Knock,
    Ban,
    Unknown,
}

impl MatrixMembership {
    pub fn parse(value: &str) -> Self {
        match value {
            "join" => MatrixMembership::Join,
            "leave" => MatrixMembership::Leave,
            "invite" => MatrixMembership::Invite,
            "knock" => MatrixMembership::Knock,
            "ban" => MatrixMembership::Ban,
            _ => MatrixMembership::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixMessageType {
    Text,
    Notice,
    Emote,
    Image,
    File,
    Other,
}

impl MatrixMessageType {
    pub fn parse(value: &str) -> Self {
        match value {
            "m.text" | "m.notice" | "m.emote" | "m.image" | "m.file" => match value {
                "m.text" => MatrixMessageType::Text,
                "m.notice" => MatrixMessageType::Notice,
                "m.emote" => MatrixMessageType::Emote,
                "m.image" => MatrixMessageType::Image,
                "m.file" => MatrixMessageType::File,
                _ => MatrixMessageType::Other,
            },
            _ => MatrixMessageType::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MatrixMessageType::Text => "m.text",
            MatrixMessageType::Notice => "m.notice",
            MatrixMessageType::Emote => "m.emote",
            MatrixMessageType::Image => "m.image",
            MatrixMessageType::File => "m.file",
            MatrixMessageType::Other => "m.text",
        }
    }
}
