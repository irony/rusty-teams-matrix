//! HTTP client for the standard Matrix Client-Server API (v3).
//!
//! No Matrix SDK is involved: each request is one `reqwest` call against a documented
//! endpoint, and the client keeps only the state the `Remote` adapter needs: the
//! `since` token of `/sync` and the room snapshot the last sync produced.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::error::MatrixError;
use crate::mapping::RelatesTo;
use crate::model::{
    AuthMetadata, ClientRegistrationResponse, CreateRoomResponse, JoinedRoom, JoinedRoomsResponse,
    LoginFlowsResponse, LoginResponse, MatrixMember, MatrixRoomSnapshot, MatrixSyncResponse,
    MessagesResponse, OAuthTokenResponse, ProfileResponse, RoomEvent, SendResponse, WhoamiResponse,
};

pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A sync page is the complete newest window; `/messages` is used for older history only.
pub const FIRST_SYNC_TIMELINE_LIMIT: usize = 50;
/// MAS' native public client used for the Authorization Code + PKCE flow.
pub const MATRIX_CLIENT_ID: &str = "01MAXZN6QVCVDDVFXCAH14TZRW";

/// How the client talks to its homeserver.
///
/// The access token lives only in this struct and is redacted from `Debug`. It is sent
/// as `Authorization: Bearer …` on every request and is never included in an error.
#[derive(Clone)]
pub struct MatrixConfig {
    pub homeserver: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub device_id: Option<String>,
    pub sync_timeout: Duration,
}

impl MatrixConfig {
    /// Builds a config for a homeserver; the token is passed explicitly by the caller.
    pub fn new(
        homeserver: impl AsRef<str>,
        access_token: impl Into<String>,
        sync_timeout: Duration,
    ) -> Self {
        MatrixConfig {
            homeserver: homeserver.as_ref().to_owned(),
            access_token: access_token.into(),
            refresh_token: None,
            device_id: None,
            sync_timeout,
        }
    }

    pub fn with_sync_timeout(mut self, sync_timeout: Duration) -> Self {
        self.sync_timeout = sync_timeout;
        self
    }

    pub fn with_refresh_token(mut self, refresh_token: Option<String>) -> Self {
        self.refresh_token = refresh_token;
        self
    }

    pub fn with_device_id(mut self, device_id: Option<String>) -> Self {
        self.device_id = device_id;
        self
    }

    pub fn homeserver_url(&self) -> Result<Url, MatrixError> {
        let trimmed = self.homeserver.trim().trim_end_matches('/');
        let parsed = Url::parse(trimmed)
            .map_err(|_| MatrixError::config("the homeserver is not a valid URL"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MatrixError::config("the homeserver must be http or https"));
        }
        if parsed.host_str().is_none() {
            return Err(MatrixError::config("the homeserver has no host"));
        }
        Ok(parsed)
    }
}

impl std::fmt::Debug for MatrixConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MatrixConfig")
            .field("homeserver", &self.homeserver)
            .field("access_token", &"<redacted>")
            .field("sync_timeout", &self.sync_timeout)
            .finish()
    }
}

/// Result of one `/sync` round: the newer batch token and the rooms whose timeline or
/// state changed since the previous round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub next_batch: String,
    pub changed_rooms: Vec<String>,
    pub left_rooms: Vec<String>,
    pub first_sync: bool,
}

/// The raw bytes of a media download with the content type the homeserver sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedMedia {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// A user from `GET /user_directory/search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDirectoryResult {
    pub user_id: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct UserDirectoryResponse {
    #[serde(default)]
    results: Vec<UserDirectoryEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct UserDirectoryEntry {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct JoinAliasResponse {
    #[serde(default)]
    room_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct MembersResponse {
    #[serde(default)]
    chunk: Vec<RoomEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RelationsResponse {
    #[serde(default)]
    chunk: Vec<RoomEvent>,
}

/// The homeserver path the sync endpoint uses, split out so `sync_query` can be tested.
pub fn sync_path(since: Option<&str>, timeout: Duration, first_sync: bool) -> String {
    let timeout_ms = timeout.as_millis().min(u128::from(u64::MAX)) as u64;
    let filter = if first_sync {
        "{\"room\":{\"state\":{\"types\":[\"m.room.name\",\"m.room.topic\",\"m.room.avatar\",\"m.room.member\",\"m.room.canonical_alias\",\"m.room.create\"]},\"timeline\":{\"limit\":50,\"types\":[\"m.room.message\",\"m.room.member\",\"m.room.name\",\"m.room.topic\",\"m.room.avatar\",\"m.room.redaction\",\"m.reaction\"]}}}"
    } else {
        "{\"room\":{\"timeline\":{\"limit\":50,\"types\":[\"m.room.message\",\"m.room.member\",\"m.room.name\",\"m.room.topic\",\"m.room.avatar\",\"m.room.redaction\",\"m.reaction\"]}}}"
    };
    let mut query = format!("filter={}&timeout={timeout_ms}", encode_query(filter));
    if let Some(since) = since.filter(|token| !token.is_empty()) {
        query.push_str(&format!("&since={}", encode_query(since)));
    }
    format!("/_matrix/client/v3/sync?{query}")
}

type TransactionIdFactory = dyn Fn(u64) -> String + Send + Sync;

#[derive(Clone)]
pub struct MatrixClient {
    config: Arc<RwLock<MatrixConfig>>,
    http: reqwest::Client,
    since: Arc<Mutex<Option<String>>>,
    rooms: Arc<RwLock<BTreeMap<String, MatrixRoomSnapshot>>>,
    my_user_id: Arc<Mutex<Option<String>>>,
    direct_rooms: Arc<Mutex<BTreeSet<String>>>,
    transaction_counter: Arc<AtomicU64>,
    transaction_id: Arc<TransactionIdFactory>,
}

impl std::fmt::Debug for MatrixClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MatrixClient")
            .field(
                "config",
                &*self
                    .config
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
            .finish_non_exhaustive()
    }
}

impl MatrixClient {
    /// Builds a client after validating the homeserver URL. The token is not checked
    /// against the network here; the first request will surface an invalid one.
    pub fn new(config: MatrixConfig) -> Result<MatrixClient, MatrixError> {
        config.homeserver_url()?;
        if config.access_token.trim().is_empty() {
            return Err(MatrixError::config("an access token is required"));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .build()
            .map_err(|error| MatrixError::transport(error.to_string()))?;
        Ok(MatrixClient::with_http(config, http))
    }

    /// Builds a client with a preconfigured `reqwest::Client`, used by tests with a
    /// synthetic homeserver and by callers that share one connection pool.
    pub fn with_http(config: MatrixConfig, http: reqwest::Client) -> MatrixClient {
        MatrixClient {
            config: Arc::new(RwLock::new(config)),
            http,
            since: Arc::new(Mutex::new(None)),
            rooms: Arc::new(RwLock::new(BTreeMap::new())),
            my_user_id: Arc::new(Mutex::new(None)),
            direct_rooms: Arc::new(Mutex::new(BTreeSet::new())),
            transaction_counter: Arc::new(AtomicU64::new(0)),
            transaction_id: Arc::new(|_| uuid::Uuid::new_v4().to_string()),
        }
    }

    /// Replaces the transaction-id generator. The default is fresh UUID v4 ids; tests
    /// inject a deterministic generator so request bodies can be asserted verbatim.
    pub fn with_transaction_id(
        mut self,
        transaction_id: impl Fn(u64) -> String + Send + Sync + 'static,
    ) -> MatrixClient {
        self.transaction_id = Arc::new(transaction_id);
        self
    }

    pub fn config(&self) -> MatrixConfig {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn update_tokens(&self, access_token: impl Into<String>, refresh_token: Option<String>) {
        let mut config = self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        config.access_token = access_token.into();
        if refresh_token.is_some() {
            config.refresh_token = refresh_token;
        }
    }

    pub fn homeserver(&self) -> String {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .homeserver
            .trim_end_matches('/')
            .to_owned()
    }

    /// The `since` token kept between syncs, if any.
    pub fn since_token(&self) -> Option<String> {
        lock(&self.since).clone()
    }

    /// The current room snapshot, cloned out of the shared map.
    pub fn rooms(&self) -> BTreeMap<String, MatrixRoomSnapshot> {
        self.rooms
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// One room's snapshot, when the client has synced it.
    pub fn room(&self, room_id: &str) -> Option<MatrixRoomSnapshot> {
        self.rooms
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(room_id)
            .cloned()
    }

    /// The Matrix user id of the signed-in account, set by [`Self::whoami`].
    pub fn my_user_id(&self) -> Option<String> {
        lock(&self.my_user_id).clone()
    }

    /// Whether the last sync's `m.direct` account data listed `room_id` as a direct chat.
    pub fn is_direct_room(&self, room_id: &str) -> bool {
        lock(&self.direct_rooms).contains(room_id)
    }

    pub fn set_my_user_id(&self, user_id: impl Into<String>) {
        *lock(&self.my_user_id) = Some(user_id.into());
    }

    fn next_transaction_id(&self) -> String {
        let counter = self.transaction_counter.fetch_add(1, Ordering::Relaxed);
        (self.transaction_id)(counter)
    }

    // ---- HTTP plumbing -----------------------------------------------------

    async fn send_json(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Value>,
    ) -> Result<Value, MatrixError> {
        let url = format!("{}{path_and_query}", &self.homeserver());
        let request = self.authorized_request(method, &url, body);
        let response = request
            .send()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|error| MatrixError::decode(error.to_string()))
    }

    async fn send_deserialized<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Value>,
    ) -> Result<T, MatrixError> {
        let value = self.send_json(method, path_and_query, body).await?;
        serde_json::from_value(value).map_err(|error| MatrixError::decode(error.to_string()))
    }

    fn authorized_request(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> reqwest::RequestBuilder {
        let request = self.http.request(method, url).bearer_auth(
            &self
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .access_token,
        );
        match body {
            Some(body) => request.json(&body),
            None => request,
        }
    }

    /// Raw GET to a same-origin URL (media downloads). Anything on another origin is
    /// refused so a hostile URL never receives the account's bearer token.
    async fn get_bytes(&self, absolute_url: &str) -> Result<DownloadedMedia, MatrixError> {
        self.ensure_homeserver_url(absolute_url)?;
        let access_token = self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .access_token
            .clone();
        let response = self
            .http
            .get(absolute_url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or(value).trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_owned());
        let bytes = response
            .bytes()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        Ok(DownloadedMedia {
            bytes: bytes.to_vec(),
            content_type,
        })
    }

    fn ensure_homeserver_url(&self, absolute_url: &str) -> Result<(), MatrixError> {
        let allowed = self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .homeserver_url()?;
        let candidate = Url::parse(absolute_url)
            .map_err(|_| MatrixError::config("the media url is not a valid url"))?;
        let same_origin = candidate.scheme() == allowed.scheme()
            && candidate.host_str() == allowed.host_str()
            && candidate.port_or_known_default() == allowed.port_or_known_default();
        if !same_origin {
            return Err(MatrixError::Unsupported(
                "media from another origin with the account token",
            ));
        }
        Ok(())
    }

    // ---- Discovery and identity -------------------------------------------

    /// `GET /account/whoami`: the Matrix user id behind the access token.
    pub async fn whoami(&self) -> Result<WhoamiResponse, MatrixError> {
        let answer: WhoamiResponse = self
            .send_deserialized(Method::GET, "/_matrix/client/v3/account/whoami", None)
            .await?;
        if !answer.user_id.is_empty() {
            self.set_my_user_id(answer.user_id.clone());
        }
        Ok(answer)
    }

    /// `GET /profile/{userId}`: display name and avatar of one user.
    pub async fn profile(&self, user_id: &str) -> Result<ProfileResponse, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/profile/{}",
            encode_path_segment(user_id)
        );
        self.send_deserialized(Method::GET, &path, None).await
    }

    // ---- Sync ---------------------------------------------------------------

    /// `GET /sync` and folds the answer into the room snapshot.
    ///
    /// The first call sends a filter that asks for full room state and a bounded
    /// timeline; later calls send the stored `since` token. A long poll that the server
    /// cuts off with 408/504 is retried once without `since`.
    pub async fn sync(&self, timeout: Duration) -> Result<SyncOutcome, MatrixError> {
        let since = self.since_token();
        let first_sync = since.is_none();
        let path = sync_path(since.as_deref(), timeout, first_sync);
        let response = match self
            .send_deserialized::<MatrixSyncResponse>(Method::GET, &path, None)
            .await
        {
            Ok(response) => response,
            Err(MatrixError::Api { status, .. })
                if since.is_some() && matches!(status, 408 | 504) =>
            {
                let shorter = timeout.min(Duration::from_secs(5));
                let retry_path = sync_path(None, shorter, false);
                self.send_deserialized::<MatrixSyncResponse>(Method::GET, &retry_path, None)
                    .await?
            }
            Err(error) => return Err(error),
        };
        self.apply_sync(response, first_sync)
    }

    /// Applies a parsed `/sync` answer to the shared snapshot. Kept separate so the
    /// mapping and tests can feed synthetic JSON without a socket.
    pub fn apply_sync(
        &self,
        response: MatrixSyncResponse,
        first_sync: bool,
    ) -> Result<SyncOutcome, MatrixError> {
        if response.next_batch.is_empty() {
            return Err(MatrixError::decode("sync answer has no next_batch"));
        }
        let direct_rooms = direct_room_ids(&response.account_data);
        let mut changed_rooms = Vec::new();
        let mut left_rooms = Vec::new();
        {
            let mut rooms = write_lock(&self.rooms);
            for (room_id, joined) in &response.rooms.join {
                let before = rooms.get(room_id).cloned();
                let mut snapshot = apply_joined_room(room_id, joined, before.as_ref());
                snapshot.direct = direct_rooms
                    .as_ref()
                    .is_some_and(|direct| direct.contains(room_id))
                    || before.as_ref().is_some_and(|previous| previous.direct);
                let changed = before.as_ref() != Some(&snapshot);
                rooms.insert(room_id.clone(), snapshot);
                if changed {
                    changed_rooms.push(room_id.clone());
                }
            }
            if let Some(direct) = direct_rooms {
                for room_id in &direct {
                    if let Some(snapshot) = rooms.get_mut(room_id)
                        && !snapshot.direct
                    {
                        snapshot.direct = true;
                        if !changed_rooms.contains(room_id) {
                            changed_rooms.push(room_id.clone());
                        }
                    }
                }
                *lock(&self.direct_rooms) = direct;
            }
            for room_id in response.rooms.leave.keys() {
                let existed = rooms.remove(room_id).is_some();
                if existed || first_sync {
                    left_rooms.push(room_id.clone());
                }
            }
            if first_sync {
                // A room the server no longer lists as joined was left during the gap.
                let joined: BTreeSet<&String> = response.rooms.join.keys().collect();
                let stale: Vec<String> = rooms
                    .keys()
                    .filter(|room_id| !joined.contains(room_id))
                    .cloned()
                    .collect();
                for room_id in stale {
                    rooms.remove(&room_id);
                    if !left_rooms.contains(&room_id) {
                        left_rooms.push(room_id);
                    }
                }
            }
        }
        let next_batch = response.next_batch.clone();
        {
            let mut rooms = write_lock(&self.rooms);
            for room_id in &changed_rooms {
                if let Some(snapshot) = rooms.get_mut(room_id) {
                    snapshot.timeline_changed = true;
                    snapshot.sync_batch = Some(next_batch.clone());
                    snapshot.timeline_oldest = snapshot
                        .timeline
                        .iter()
                        .filter_map(|event| event.origin_server_ts)
                        .min();
                }
            }
        }
        *lock(&self.since) = Some(next_batch.clone());
        Ok(SyncOutcome {
            next_batch: response.next_batch,
            changed_rooms,
            left_rooms,
            first_sync,
        })
    }

    fn existing_direct_room(&self, user_id: &str) -> Option<String> {
        let my_user_id = self.my_user_id()?;
        let rooms = self.rooms();
        rooms
            .values()
            .filter(|snapshot| snapshot.joined)
            .find(|snapshot| {
                let direct = snapshot.direct || self.is_direct_room(&snapshot.room_id);
                let joined: Vec<&str> = snapshot
                    .members
                    .iter()
                    .filter(|(_, member)| member.joined())
                    .map(|(id, _)| id.as_str())
                    .collect();
                direct
                    && joined.len() == 2
                    && joined.contains(&my_user_id.as_str())
                    && joined.contains(&user_id)
            })
            .map(|snapshot| snapshot.room_id.clone())
    }

    /// `POST /createRoom`: a one-to-one room with `user_id` invited, marked `is_direct`.
    /// Existing one-to-one rooms from `m.direct` or with exactly the same two members are
    /// reused instead of creating a duplicate room on every send.
    pub async fn create_direct_room(&self, user_id: &str) -> Result<String, MatrixError> {
        if let Some(existing) = self.existing_direct_room(user_id) {
            return Ok(existing);
        }
        let body = json!({
            "preset": "trusted_private_chat",
            "is_direct": true,
            "invite": [user_id],
        });
        let answer: CreateRoomResponse = self
            .send_deserialized(Method::POST, "/_matrix/client/v3/createRoom", Some(body))
            .await?;
        if answer.room_id.is_empty() {
            return Err(MatrixError::decode("createRoom answer has no room_id"));
        }
        Ok(answer.room_id)
    }

    /// `POST /createRoom`: a group room with `user_ids` invited and an optional name.
    pub async fn create_group_room(
        &self,
        user_ids: &[String],
        topic: Option<&str>,
    ) -> Result<String, MatrixError> {
        let mut body = json!({
            "preset": "private_chat",
            "invite": user_ids,
        });
        if let Some(name) = topic.map(str::trim).filter(|name| !name.is_empty()) {
            body["name"] = json!(name);
        }
        let answer: CreateRoomResponse = self
            .send_deserialized(Method::POST, "/_matrix/client/v3/createRoom", Some(body))
            .await?;
        if answer.room_id.is_empty() {
            return Err(MatrixError::decode("createRoom answer has no room_id"));
        }
        Ok(answer.room_id)
    }

    /// `GET /joined_rooms`: every room the account participates in.
    pub async fn joined_rooms(&self) -> Result<Vec<String>, MatrixError> {
        let answer: JoinedRoomsResponse = self
            .send_deserialized(Method::GET, "/_matrix/client/v3/joined_rooms", None)
            .await?;
        Ok(answer.joined_rooms)
    }

    /// `GET /user_directory/search`: people matching `query`.
    pub async fn search_users(&self, query: &str) -> Result<Vec<UserDirectoryResult>, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/user_directory/search?query={}&limit=20",
            encode_query(query.trim())
        );
        let answer: UserDirectoryResponse =
            self.send_deserialized(Method::GET, &path, None).await?;
        Ok(answer
            .results
            .into_iter()
            .filter(|entry| !entry.user_id.is_empty())
            .map(|entry| UserDirectoryResult {
                user_id: entry.user_id,
                display_name: entry.display_name,
                avatar_url: entry.avatar_url,
            })
            .collect())
    }

    // ---- Login and discovery -----------------------------------------------

    /// `GET /login`: login flows and the identity providers for SSO.
    pub async fn login_flows(&self) -> Result<LoginFlowsResponse, MatrixError> {
        self.send_deserialized(Method::GET, "/_matrix/client/v3/login", None)
            .await
    }

    /// `GET /_matrix/client/v1/auth_metadata`: delegated OIDC/MAS endpoints.
    pub async fn auth_metadata(&self) -> Result<AuthMetadata, MatrixError> {
        self.send_deserialized(Method::GET, "/_matrix/client/v1/auth_metadata", None)
            .await
    }

    /// `POST /oauth2/token`: exchanges an authorization code (with PKCE verifier) for
    /// Matrix access and refresh tokens. The returned access token is sent as Bearer.
    pub async fn exchange_oauth_code(
        &self,
        metadata: &AuthMetadata,
        client_id: &str,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<OAuthTokenResponse, MatrixError> {
        self.send_oauth_form(
            &metadata.token_endpoint,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("redirect_uri", redirect_uri),
                ("code", code),
                ("code_verifier", code_verifier),
            ],
        )
        .await
    }

    /// `POST /oauth2/token` with `grant_type=refresh_token`.
    pub async fn refresh_oauth_session(
        &self,
        metadata: &AuthMetadata,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<OAuthTokenResponse, MatrixError> {
        self.send_oauth_form(
            &metadata.token_endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh_token),
            ],
        )
        .await
    }

    async fn send_oauth_form(
        &self,
        absolute_url: &str,
        form: &[(&str, &str)],
    ) -> Result<OAuthTokenResponse, MatrixError> {
        let url =
            Url::parse(absolute_url).map_err(|_| MatrixError::config("invalid OAuth endpoint"))?;
        if url.scheme() != "https" && !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
            return Err(MatrixError::config("OAuth endpoint must use https"));
        }
        let response = self
            .http
            .post(absolute_url)
            .form(form)
            .send()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        serde_json::from_slice(&bytes).map_err(|error| MatrixError::decode(error.to_string()))
    }

    /// `POST /oauth2/registration`: registers a native public client with PKCE support.
    pub async fn register_native_client(
        &self,
        metadata: &AuthMetadata,
        redirect_uri: &str,
    ) -> Result<ClientRegistrationResponse, MatrixError> {
        let Some(endpoint) = metadata.registration_endpoint.as_deref() else {
            return Err(MatrixError::Unsupported(
                "OAuth dynamic client registration",
            ));
        };
        let body = json!({
            "application_type": "native",
            "client_name": "Rusty Teams",
            "client_uri": "https://github.com/irony/rusty-teams-matrix",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        self.send_json_to(Method::POST, endpoint, Some(body))
            .await
            .and_then(|value| {
                serde_json::from_value(value)
                    .map_err(|error| MatrixError::decode(error.to_string()))
            })
    }

    /// Builds the MAS Authorization Code URL with PKCE S256.
    pub fn oauth_authorize_url(
        metadata: &AuthMetadata,
        client_id: &str,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
        device_id: &str,
    ) -> Result<String, MatrixError> {
        let mut url = Url::parse(&metadata.authorization_endpoint)
            .map_err(|_| MatrixError::config("invalid authorization endpoint"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("client_id", client_id);
            query.append_pair("redirect_uri", redirect_uri);
            query.append_pair("response_type", "code");
            query.append_pair(
                "scope",
                &format!("openid urn:matrix:client:api:* urn:matrix:client:device:{device_id}"),
            );
            query.append_pair("state", state);
            query.append_pair("code_challenge", code_challenge);
            query.append_pair("code_challenge_method", "S256");
        }
        Ok(url.into())
    }

    async fn send_json_to(
        &self,
        method: Method,
        absolute_url: &str,
        body: Option<Value>,
    ) -> Result<Value, MatrixError> {
        let url =
            Url::parse(absolute_url).map_err(|_| MatrixError::config("invalid OAuth endpoint"))?;
        if url.scheme() != "https" && !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
            return Err(MatrixError::config("OAuth endpoint must use https"));
        }
        let response = self
            .http
            .request(method, absolute_url)
            .json(&body.unwrap_or(Value::Null))
            .send()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| MatrixError::transport(sanitize_transport_error(&error)))?;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        serde_json::from_slice(&bytes).map_err(|error| MatrixError::decode(error.to_string()))
    }

    /// Exchanges a login token returned by the homeserver SSO callback for a session.
    pub async fn login_with_token(
        &self,
        login_token: &str,
        initial_device_display_name: Option<&str>,
    ) -> Result<LoginResponse, MatrixError> {
        let mut body = json!({
            "type": "m.login.token",
            "token": login_token,
        });
        if let Some(name) = initial_device_display_name {
            body["initial_device_display_name"] = json!(name);
        }
        self.send_deserialized(Method::POST, "/_matrix/client/v3/login", Some(body))
            .await
    }

    /// Builds the URL for an SSO login callback on the homeserver.
    pub fn sso_login_url(
        &self,
        redirect_url: &str,
        idp: Option<&str>,
        initial_device_display_name: Option<&str>,
    ) -> Result<String, MatrixError> {
        let base = self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .homeserver_url()?;
        let mut url = base;
        url.set_path("/_matrix/client/v3/login/sso/redirect");
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("redirectUrl", redirect_url);
            if let Some(idp) = idp.filter(|idp| !idp.trim().is_empty()) {
                query.append_pair("idp", idp);
            }
            if let Some(name) = initial_device_display_name {
                query.append_pair("initial_device_display_name", name);
            }
        }
        Ok(url.into())
    }

    /// `POST /login` with a Matrix login token flow. Also writes the token to an already
    /// authenticated client so callers can reuse it after the SSO callback.
    pub async fn complete_sso(
        &self,
        login_token: &str,
        initial_device_display_name: Option<&str>,
    ) -> Result<LoginResponse, MatrixError> {
        self.login_with_token(login_token, initial_device_display_name)
            .await
    }

    /// `GET /_matrix/client/v1/directory/room/{alias}`: resolve a room alias.
    pub async fn resolve_room_alias(&self, alias: &str) -> Result<String, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/directory/room/{}",
            encode_path_segment(alias)
        );
        let answer: JoinAliasResponse = self.send_deserialized(Method::GET, &path, None).await?;
        if answer.room_id.is_empty() {
            return Err(MatrixError::decode("directory lookup has no room_id"));
        }
        Ok(answer.room_id)
    }

    /// `POST /join/{roomId}`: joins a room by id or alias.
    pub async fn join_room(&self, room_id: &str) -> Result<String, MatrixError> {
        let path = format!("/_matrix/client/v3/join/{}", encode_path_segment(room_id));
        let answer: JoinAliasResponse = self
            .send_deserialized(Method::POST, &path, Some(json!({})))
            .await?;
        Ok(answer.room_id)
    }

    /// `POST /rooms/{roomId}/leave`: leaves a room.
    pub async fn leave_room(&self, room_id: &str) -> Result<(), MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/leave",
            encode_path_segment(room_id)
        );
        self.send_json(Method::POST, &path, Some(json!({})))
            .await
            .map(|_| ())
    }

    /// `GET /user/{userId}`: the account's profile, including Matrix exact id.
    pub async fn account_profile(&self) -> Result<ProfileResponse, MatrixError> {
        self.send_deserialized(Method::GET, "/_matrix/client/v3/account/profile", None)
            .await
    }

    /// `PUT /rooms/{roomId}/state/m.room.topic` and optional name for a renamed group.
    pub async fn set_room_topic(&self, room_id: &str, topic: &str) -> Result<(), MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/state/m.room.topic",
            encode_path_segment(room_id)
        );
        self.send_json(Method::PUT, &path, Some(json!({ "topic": topic })))
            .await
            .map(|_| ())
    }

    /// `POST /logout`: invalidates the current Matrix session.
    pub async fn logout(&self) -> Result<(), MatrixError> {
        self.send_json(Method::POST, "/_matrix/client/v3/logout", Some(json!({})))
            .await
            .map(|_| ())
    }

    /// `PUT /rooms/{roomId}/state/m.room.name`: renames the room.
    pub async fn set_room_name(&self, room_id: &str, name: &str) -> Result<(), MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/state/m.room.name",
            encode_path_segment(room_id)
        );
        self.send_json(Method::PUT, &path, Some(json!({ "name": name })))
            .await
            .map(|_| ())
    }

    /// `PUT /rooms/{roomId}/send/m.room.message/{txnId}`: sends an HTML body as
    /// `org.matrix.custom.html` with the plain `body` alongside it. Returns the event id.
    pub async fn send_message(
        &self,
        room_id: &str,
        html: &str,
        plain: &str,
    ) -> Result<String, MatrixError> {
        self.send_message_event(room_id, html, plain, None, None)
            .await
    }

    /// Sends a message with optional `m.relates_to` content. A thread reply carries the
    /// Matrix `m.thread` relation and a team thread root; a plain `m.in_reply_to` fallback is
    /// used when the conversation is not represented as a thread.
    pub async fn send_message_event(
        &self,
        room_id: &str,
        html: &str,
        plain: &str,
        relates_to: Option<Value>,
        subject: Option<&str>,
    ) -> Result<String, MatrixError> {
        let transaction = self.next_transaction_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            encode_path_segment(room_id),
            encode_path_segment(&transaction)
        );
        let mut body = json!({
            "msgtype": "m.text",
            "body": plain,
            "format": "org.matrix.custom.html",
            "formatted_body": html,
        });
        if let Some(subject) = subject.filter(|subject| !subject.trim().is_empty()) {
            body["subject"] = json!(subject.trim());
        }
        if let Some(relates_to) = relates_to {
            body["m.relates_to"] = relates_to;
        }
        let answer: SendResponse = self
            .send_deserialized(Method::PUT, &path, Some(body))
            .await?;
        if answer.event_id.is_empty() {
            return Err(MatrixError::decode("send answer has no event_id"));
        }
        Ok(answer.event_id)
    }

    /// `PUT /rooms/{roomId}/send/m.reaction/{txnId}`: annotates `event_id` with `key`.
    pub async fn send_reaction(
        &self,
        room_id: &str,
        event_id: &str,
        key: &str,
    ) -> Result<String, MatrixError> {
        let transaction = self.next_transaction_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.reaction/{}",
            encode_path_segment(room_id),
            encode_path_segment(&transaction)
        );
        let body = json!({
            "m.relates_to": {
                "rel_type": "m.annotation",
                "event_id": event_id,
                "key": key,
            }
        });
        let answer: SendResponse = self
            .send_deserialized(Method::PUT, &path, Some(body))
            .await?;
        if answer.event_id.is_empty() {
            return Err(MatrixError::decode("reaction answer has no event_id"));
        }
        Ok(answer.event_id)
    }

    /// `PUT /rooms/{roomId}/send/m.room.message/{txnId}` with `m.new_content` and
    /// `m.relates_to.rel_type = m.replace`: Matrix's replacement event. Returns the new
    /// event id.
    pub async fn edit_message(
        &self,
        room_id: &str,
        event_id: &str,
        html: &str,
        plain: &str,
    ) -> Result<String, MatrixError> {
        let transaction = self.next_transaction_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            encode_path_segment(room_id),
            encode_path_segment(&transaction)
        );
        let new_content = json!({
            "msgtype": "m.text",
            "body": plain,
            "format": "org.matrix.custom.html",
            "formatted_body": html,
        });
        let body = json!({
            "msgtype": "m.text",
            "body": format!("* {plain}"),
            "format": "org.matrix.custom.html",
            "formatted_body": html,
            "m.new_content": new_content,
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": event_id,
            }
        });
        let answer: SendResponse = self
            .send_deserialized(Method::PUT, &path, Some(body))
            .await?;
        Ok(answer.event_id)
    }

    /// `PUT /rooms/{roomId}/redact/{eventId}/{txnId}`: tombstones an event. Returns the
    /// redaction event id.
    pub async fn redact(
        &self,
        room_id: &str,
        event_id: &str,
        reason: Option<&str>,
    ) -> Result<String, MatrixError> {
        let transaction = self.next_transaction_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/redact/{}/{}",
            encode_path_segment(room_id),
            encode_path_segment(event_id),
            encode_path_segment(&transaction)
        );
        let body = match reason {
            Some(reason) => json!({ "reason": reason }),
            None => json!({}),
        };
        let answer: SendResponse = self
            .send_deserialized(Method::PUT, &path, Some(body))
            .await?;
        Ok(answer.event_id)
    }

    /// `PUT /rooms/{roomId}/typing/{userId}`: typing state.
    pub async fn send_typing(
        &self,
        room_id: &str,
        user_id: &str,
        typing: bool,
    ) -> Result<(), MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/typing/{}",
            encode_path_segment(room_id),
            encode_path_segment(user_id)
        );
        let timeout = if typing { 30_000u64 } else { 0 };
        self.send_json(
            Method::PUT,
            &path,
            Some(json!({ "typing": typing, "timeout": timeout })),
        )
        .await
        .map(|_| ())
    }

    /// `POST /rooms/{roomId}/read_markers` with `m.read`: marks the room read up to
    /// `event_id`.
    pub async fn set_read_marker(&self, room_id: &str, event_id: &str) -> Result<(), MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/read_markers",
            encode_path_segment(room_id)
        );
        self.send_json(Method::POST, &path, Some(json!({ "m.read": event_id })))
            .await
            .map(|_| ())
    }

    /// `GET /rooms/{roomId}/event/{eventId}`: one event in the room.
    pub async fn room_event(
        &self,
        room_id: &str,
        event_id: &str,
    ) -> Result<RoomEvent, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/event/{}",
            encode_path_segment(room_id),
            encode_path_segment(event_id)
        );
        self.send_deserialized(Method::GET, &path, None).await
    }

    /// `GET /rooms/{roomId}/messages`: one history page.
    ///
    /// `from` is the raw Matrix pagination token; `None` asks for the newest page. The
    /// direction is always `b` (older history) for the chat timeline.
    pub async fn room_messages(
        &self,
        room_id: &str,
        from: Option<&str>,
        limit: usize,
    ) -> Result<MessagesResponse, MatrixError> {
        let mut path = format!(
            "/_matrix/client/v3/rooms/{}/messages?dir=b&limit={}",
            encode_path_segment(room_id),
            limit.max(1)
        );
        if let Some(from) = from {
            path.push_str(&format!("&from={}", encode_query(from)));
        }
        self.send_deserialized(Method::GET, &path, None).await
    }

    /// `GET /rooms/{roomId}/members`: the room's membership list.
    pub async fn room_members(&self, room_id: &str) -> Result<Vec<RoomEvent>, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/members",
            encode_path_segment(room_id)
        );
        let answer: MembersResponse = self.send_deserialized(Method::GET, &path, None).await?;
        Ok(answer.chunk)
    }

    /// `GET /rooms/{roomId}/relations/{eventId}/{rel_type}`: events related to `event_id`.
    /// The client reads `m.annotation` to show reactions a page did not carry inline.
    pub async fn room_relation_events(
        &self,
        room_id: &str,
        event_id: &str,
        relation_type: &str,
    ) -> Result<Vec<RoomEvent>, MatrixError> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/relations/{}/{}?limit=100",
            encode_path_segment(room_id),
            encode_path_segment(event_id),
            encode_path_segment(relation_type)
        );
        let answer: RelationsResponse = self.send_deserialized(Method::GET, &path, None).await?;
        Ok(answer.chunk)
    }

    /// Finds the own `m.reaction` event for `event_id` with `key` by reading the room's
    /// relations endpoint. Matrix removes reactions by redacting the reaction event, so
    /// `unset_reaction` needs its event id. The key is split into chunks of 200 bytes
    /// because a Matrix URL path segment is limited.
    pub async fn find_own_reaction(
        &self,
        room_id: &str,
        event_id: &str,
        key: &str,
        my_user_id: &str,
    ) -> Result<Option<String>, MatrixError> {
        let characters: Vec<char> = key.chars().collect();
        for chunk in characters.chunks(200) {
            let chunk: String = chunk.iter().collect();
            let path = format!(
                "/_matrix/client/v3/rooms/{}/relations/{}/m.annotation/{}/{}?limit=100",
                encode_path_segment(room_id),
                encode_path_segment(event_id),
                encode_path_segment(my_user_id),
                encode_path_segment(&chunk)
            );
            match self
                .send_deserialized::<RelationsResponse>(Method::GET, &path, None)
                .await
            {
                Ok(response) => {
                    for event in response.chunk {
                        let relates = RelatesTo::from_content(&event.content);
                        if relates.event_id.as_deref() == Some(event_id)
                            && relates.key.as_deref() == Some(key)
                            && event.sender.as_deref() == Some(my_user_id)
                            && let Some(event_id) = event.event_id
                        {
                            return Ok(Some(event_id));
                        }
                    }
                }
                Err(MatrixError::Api {
                    status: 400 | 404, ..
                }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Downloads a Matrix media URL. Accepts `mxc://…` (expanded to the authenticated
    /// download endpoint) and same-homeserver HTTPS media URLs. An HTTPS URL on any other
    /// host is refused rather than sent the account's bearer token.
    pub async fn download_media(&self, url: &str) -> Result<DownloadedMedia, MatrixError> {
        if url.starts_with("mxc://") {
            let absolute = crate::media::download_url_for_mxc(&self.homeserver(), url)?;
            return self.get_bytes(&absolute).await;
        }
        if url.starts_with("https://") || url.starts_with("http://") {
            return self.get_bytes(url).await;
        }
        Err(MatrixError::Unsupported("this media url"))
    }

    /// The download endpoint for a `mxc://` URI, or the same-homeserver URL as sent.
    pub fn media_url(&self, value: &str) -> Result<String, MatrixError> {
        if value.starts_with("mxc://") {
            crate::media::download_url_for_mxc(&self.homeserver(), value)
        } else if value.starts_with("https://") || value.starts_with("http://") {
            self.ensure_homeserver_url(value)?;
            Ok(value.to_owned())
        } else {
            Err(MatrixError::Unsupported("this media url"))
        }
    }
}

fn apply_joined_room(
    room_id: &str,
    joined: &JoinedRoom,
    before: Option<&MatrixRoomSnapshot>,
) -> MatrixRoomSnapshot {
    let mut snapshot = before.cloned().unwrap_or_else(|| MatrixRoomSnapshot {
        room_id: room_id.to_owned(),
        ..MatrixRoomSnapshot::default()
    });
    snapshot.room_id = room_id.to_owned();
    snapshot.joined = true;
    for event in joined
        .state
        .events
        .iter()
        .chain(joined.timeline.events.iter())
    {
        apply_event(&mut snapshot, event);
    }
    snapshot
}

/// Folds one timeline or state event into the room snapshot. State events replace their
/// field, timeline messages are kept in order, redactions tombstone their target and
/// edits replace the target's content while keeping the original event id.
fn apply_event(snapshot: &mut MatrixRoomSnapshot, event: &RoomEvent) {
    match event.event_type.as_str() {
        "m.room.name" => {
            snapshot.name = event
                .content
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "m.room.topic" => {
            snapshot.topic = event
                .content
                .get("topic")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "m.room.avatar" => {
            snapshot.avatar_mxc = event
                .content
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "m.room.canonical_alias" => {
            snapshot.canonical_alias = event
                .content
                .get("alias")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "m.room.create" => {
            snapshot.room_type = event
                .content
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "m.space.child" => {
            let child = event
                .content
                .get("via")
                .and_then(Value::as_array)
                .and_then(|via| via.first())
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            if let Some(child_id) = event.state_key.as_deref() {
                if child.is_empty() {
                    snapshot.space_children.remove(child_id);
                } else {
                    snapshot.space_children.insert(child_id.to_owned());
                }
            }
        }
        "m.room.member" => {
            if let Some(user_id) = event.state_key.as_deref() {
                let member: MatrixMember =
                    serde_json::from_value(event.content.clone()).unwrap_or_default();
                snapshot.members.insert(user_id.to_owned(), member);
            }
        }
        "m.room.message" | "m.room.encrypted" => {
            if relates_to_replace_target(event) {
                if let Some(target) = replacement_target(event)
                    && let Some(existing) = snapshot
                        .timeline
                        .iter_mut()
                        .find(|known| known.event_id.as_deref() == Some(target.as_str()))
                {
                    existing.content = replacement_content(event);
                }
                return;
            }
            if event
                .unsigned
                .as_ref()
                .and_then(|unsigned| unsigned.redacted_because.as_ref())
                .is_some()
            {
                if let Some(existing) = timeline_event_mut(snapshot, event.event_id.as_deref()) {
                    let event_id = existing.event_id.clone().unwrap_or_default();
                    redact_event_content(existing, &event_id);
                }
                return;
            }
            match event.event_id.as_deref().and_then(|id| {
                snapshot
                    .timeline
                    .iter()
                    .position(|known| known.event_id.as_deref() == Some(id))
            }) {
                Some(index) => snapshot.timeline[index] = event.clone(),
                None => snapshot.timeline.push(event.clone()),
            }
            snapshot.last_event_id = event.event_id.clone().or(snapshot.last_event_id.clone());
        }
        "m.room.redaction" => {
            if let Some(target) = event.content.get("redacts").and_then(Value::as_str)
                && let Some(existing) = timeline_event_mut(snapshot, Some(target))
            {
                redact_event_content(existing, target);
            }
        }
        _ => {}
    }
}

fn timeline_event_mut<'a>(
    snapshot: &'a mut MatrixRoomSnapshot,
    event_id: Option<&str>,
) -> Option<&'a mut RoomEvent> {
    let event_id = event_id?;
    snapshot
        .timeline
        .iter_mut()
        .find(|known| known.event_id.as_deref() == Some(event_id))
}

fn replacement_target(event: &RoomEvent) -> Option<String> {
    let relates = RelatesTo::from_content(&event.content);
    relates.is_replace().then_some(relates.event_id).flatten()
}

fn relates_to_replace_target(event: &RoomEvent) -> bool {
    RelatesTo::from_content(&event.content).is_replace()
}

fn replacement_content(event: &RoomEvent) -> Value {
    event
        .content
        .get("m.new_content")
        .cloned()
        .unwrap_or_else(|| event.content.clone())
}

/// Empties the content but keeps `redacts` so `poll_messages` still sees which event
/// the marker belongs to, and records the `redacted_because` marker the way a homeserver
/// sends a redacted event.
fn redact_event_content(event: &mut RoomEvent, target: &str) {
    let event_id = event.event_id.clone().unwrap_or_default();
    event.content = json!({ "redacts": target });
    event.unsigned = Some(crate::model::Unsigned {
        redacted_because: Some(Box::new(RoomEvent {
            event_type: "m.room.redaction".to_owned(),
            event_id: None,
            sender: None,
            origin_server_ts: None,
            state_key: None,
            unsigned: None,
            content: json!({ "redacts": event_id }),
        })),
        relations: None,
    });
}

/// Reads `m.direct` from the sync account data: a map of user id to room ids.
fn direct_room_ids(account_data: &crate::model::TimelinePart) -> Option<BTreeSet<String>> {
    let event = account_data
        .events
        .iter()
        .rev()
        .find(|event| event.event_type == "m.direct")?;
    let mut rooms = BTreeSet::new();
    if let Some(map) = event.content.as_object() {
        for value in map.values() {
            if let Some(list) = value.as_array() {
                for room in list {
                    if let Some(room_id) = room.as_str() {
                        rooms.insert(room_id.to_owned());
                    }
                }
            }
        }
    }
    Some(rooms)
}

fn api_error(status: StatusCode, body: &[u8]) -> MatrixError {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let errcode = parsed
        .as_ref()
        .and_then(|value| value.get("errcode"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(body);
            text.chars().take(200).collect()
        });
    MatrixError::Api {
        status: status.as_u16(),
        errcode,
        message,
    }
}

fn sanitize_transport_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "timed out".to_owned();
    }
    if error.is_connect() {
        return "could not connect".to_owned();
    }
    if error.is_decode() {
        return "malformed response".to_owned();
    }
    // The URL in a reqwest error is the request URL, never the Authorization header.
    let mut text = error.to_string();
    if let Some(source) = std::error::Error::source(error) {
        let source = source.to_string();
        if !source.is_empty() && !text.contains(&source) {
            text = format!("{text}: {source}");
        }
    }
    text
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'!'
            | b'$'
            | b'@'
            | b':' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn encode_query(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(value: Value) -> MatrixSyncResponse {
        serde_json::from_value(value).unwrap()
    }

    fn client() -> MatrixClient {
        let config = MatrixConfig::new(
            "https://matrix.example",
            "super-secret-token",
            Duration::from_secs(1),
        );
        MatrixClient::new(config).unwrap()
    }

    #[test]
    fn debug_never_reveals_the_token() {
        let config = MatrixConfig::new(
            "https://matrix.example",
            "super-secret-token",
            Duration::from_secs(1),
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("<redacted>"));
        let client = MatrixClient::new(config).unwrap();
        let client_debug = format!("{client:?}");
        assert!(!client_debug.contains("super-secret-token"));
        let error = MatrixError::Api {
            status: 403,
            errcode: Some("M_FORBIDDEN".to_owned()),
            message: "invalid token".to_owned(),
        };
        let text = format!("{error:?} {error}");
        assert!(!text.contains("super-secret-token"));
        assert!(text.contains("M_FORBIDDEN"));
    }

    #[test]
    fn empty_token_is_a_configuration_error() {
        let config = MatrixConfig::new("https://matrix.example", "  ", Duration::from_secs(1));
        assert!(matches!(
            MatrixClient::new(config),
            Err(MatrixError::Config(_))
        ));
    }

    #[test]
    fn a_non_http_homeserver_is_refused() {
        let config = MatrixConfig::new("ftp://matrix.example", "token", Duration::from_secs(1));
        assert!(matches!(
            MatrixClient::new(config),
            Err(MatrixError::Config(_))
        ));
    }

    #[test]
    fn first_sync_sets_the_since_token_and_reports_changed_rooms() {
        let client = client();
        let response = parsed(json!({
            "next_batch": "s72595_4483_1934",
            "rooms": {
                "join": {
                    "!room:example": {
                        "state": {"events": [
                            {"type": "m.room.name", "state_key": "", "content": {"name": "General"}},
                            {"type": "m.room.topic", "state_key": "", "content": {"topic": "Talk"}},
                            {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join", "displayname": "Me"}},
                            {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join", "displayname": "Ada"}}
                        ]},
                        "timeline": {"events": [
                            {"type": "m.room.message", "event_id": "$m1", "sender": "@ada:example", "origin_server_ts": 1000, "content": {"msgtype": "m.text", "body": "hello"}}
                        ]}
                    }
                }
            }
        }));
        let outcome = client.apply_sync(response, true).unwrap();
        assert_eq!(outcome.next_batch, "s72595_4483_1934");
        assert_eq!(outcome.changed_rooms, vec!["!room:example".to_owned()]);
        assert!(outcome.first_sync);
        assert_eq!(client.since_token().as_deref(), Some("s72595_4483_1934"));
        let room = client.room("!room:example").unwrap();
        assert_eq!(room.name.as_deref(), Some("General"));
        assert_eq!(room.topic.as_deref(), Some("Talk"));
        assert_eq!(room.timeline.len(), 1);
        assert_eq!(room.members.len(), 2);
        assert_eq!(
            room.members
                .get("@ada:example")
                .unwrap()
                .display_name
                .as_deref(),
            Some("Ada")
        );
    }

    #[test]
    fn later_sync_without_changes_does_not_claim_changed_rooms() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {"!r": {"state": {"events": []}, "timeline": {"events": []}}}}
                })),
                true,
            )
            .unwrap();
        let outcome = client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"join": {"!r": {"timeline": {"events": []}}}}
                })),
                false,
            )
            .unwrap();
        assert!(outcome.changed_rooms.is_empty());
        assert!(!outcome.first_sync);
        assert_eq!(client.since_token().as_deref(), Some("b"));
    }

    #[test]
    fn new_timeline_event_and_state_change_are_reported() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {"!r": {"state": {"events": []}, "timeline": {"events": []}}}}
                })),
                true,
            )
            .unwrap();
        let outcome = client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"join": {"!r": {
                        "state": {"events": [
                            {"type": "m.room.name", "state_key": "", "content": {"name": "Renamed"}}
                        ]},
                        "timeline": {"events": [
                            {"type": "m.room.message", "event_id": "$m1", "sender": "@me:example", "origin_server_ts": 5, "content": {"msgtype": "m.text", "body": "hi"}}
                        ]}
                    }}}
                })),
                false,
            )
            .unwrap();
        assert_eq!(outcome.changed_rooms, vec!["!r".to_owned()]);
        let room = client.room("!r").unwrap();
        assert_eq!(room.name.as_deref(), Some("Renamed"));
        assert_eq!(room.timeline.len(), 1);
    }

    #[test]
    fn leaving_a_room_removes_it_and_reports_the_leave() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {"!r": {"state": {"events": []}, "timeline": {"events": []}}}}
                })),
                true,
            )
            .unwrap();
        let outcome = client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"leave": {"!r": {"state": {"events": []}, "timeline": {"events": []}}}}
                })),
                false,
            )
            .unwrap();
        assert_eq!(outcome.left_rooms, vec!["!r".to_owned()]);
        assert!(client.room("!r").is_none());
    }

    #[test]
    fn sync_seen_during_a_later_call_without_a_join_is_not_kept_on_a_full_sync() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {
                        "!one": {"state": {"events": []}, "timeline": {"events": []}},
                        "!two": {"state": {"events": []}, "timeline": {"events": []}}
                    }}
                })),
                true,
            )
            .unwrap();
        let outcome = client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"join": {"!one": {"state": {"events": []}, "timeline": {"events": []}}}}
                })),
                true,
            )
            .unwrap();
        assert!(client.room("!two").is_none());
        assert!(outcome.left_rooms.contains(&"!two".to_owned()));
    }

    #[test]
    fn sync_path_has_no_since_on_first_sync_and_keeps_timeout() {
        let first = sync_path(None, Duration::from_secs(5), true);
        assert!(first.contains("timeout=5000"));
        assert!(!first.contains("since="));
        let later = sync_path(Some("abc"), Duration::from_millis(500), false);
        assert!(later.contains("since=abc"));
        assert!(later.contains("timeout=500"));
    }

    #[test]
    fn sync_rejects_an_answer_without_next_batch() {
        let client = client();
        let response = parsed(json!({"rooms": {}}));
        assert!(matches!(
            client.apply_sync(response, true),
            Err(MatrixError::Decode(_))
        ));
        assert_eq!(client.since_token(), None);
    }

    #[test]
    fn encode_path_segment_keeps_matrix_identifiers_readable() {
        assert_eq!(encode_path_segment("!room:example"), "!room:example");
        assert_eq!(encode_path_segment("a b"), "a%20b");
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
    }

    #[test]
    fn api_error_parses_errcode_and_message() {
        let error = api_error(
            StatusCode::FORBIDDEN,
            br#"{"errcode":"M_FORBIDDEN","error":"bad token"}"#,
        );
        match error {
            MatrixError::Api {
                status,
                errcode,
                message,
            } => {
                assert_eq!(status, 403);
                assert_eq!(errcode.as_deref(), Some("M_FORBIDDEN"));
                assert_eq!(message, "bad token");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn redaction_in_timeline_tombstones_the_message() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {"!r": {
                        "timeline": {"events": [
                            {"type": "m.room.message", "event_id": "$m1", "sender": "@me:example", "origin_server_ts": 1, "content": {"msgtype": "m.text", "body": "secret"}}
                        ]}
                    }}}
                })),
                true,
            )
            .unwrap();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"join": {"!r": {
                        "timeline": {"events": [
                            {"type": "m.room.redaction", "event_id": "$r1", "sender": "@me:example", "origin_server_ts": 2, "content": {"redacts": "$m1"}}
                        ]}
                    }}}
                })),
                false,
            )
            .unwrap();
        let room = client.room("!r").unwrap();
        let event = &room.timeline[0];
        assert_eq!(event.content.get("body"), None);
        assert_eq!(
            event.content.get("redacts").and_then(Value::as_str),
            Some("$m1")
        );
        assert!(
            event
                .unsigned
                .as_ref()
                .and_then(|unsigned| unsigned.redacted_because.as_ref())
                .is_some()
        );
    }

    #[test]
    fn replacement_edit_updates_the_target_event_content() {
        let client = client();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "a",
                    "rooms": {"join": {"!r": {
                        "timeline": {"events": [
                            {"type": "m.room.message", "event_id": "$m1", "sender": "@me:example", "origin_server_ts": 1, "content": {"msgtype": "m.text", "body": "old"}}
                        ]}
                    }}}
                })),
                true,
            )
            .unwrap();
        client
            .apply_sync(
                parsed(json!({
                    "next_batch": "b",
                    "rooms": {"join": {"!r": {
                        "timeline": {"events": [
                            {"type": "m.room.message", "event_id": "$e1", "sender": "@me:example", "origin_server_ts": 2, "content": {
                                "msgtype": "m.text",
                                "body": "* new",
                                "m.new_content": {"msgtype": "m.text", "body": "new"},
                                "m.relates_to": {"rel_type": "m.replace", "event_id": "$m1"}
                            }}
                        ]}
                    }}}
                })),
                false,
            )
            .unwrap();
        let room = client.room("!r").unwrap();
        assert_eq!(room.timeline.len(), 1);
        assert_eq!(room.timeline[0].event_id.as_deref(), Some("$m1"));
        assert_eq!(room.timeline[0].content["body"], "new");
    }

    #[test]
    fn media_urls_only_allow_mxc_or_the_same_homeserver() {
        let client = client();
        assert_eq!(
            client.media_url("mxc://matrix.example/abc").unwrap(),
            "https://matrix.example/_matrix/client/v1/media/download/matrix.example/abc"
        );
        assert_eq!(
            client
                .media_url("https://matrix.example/_matrix/media/v3/download/x/y")
                .unwrap(),
            "https://matrix.example/_matrix/media/v3/download/x/y"
        );
        assert!(matches!(
            client.media_url("https://evil.example/x.png"),
            Err(MatrixError::Unsupported(_))
        ));
        assert!(matches!(
            client.media_url("file:///etc/passwd"),
            Err(MatrixError::Unsupported(_))
        ));
    }
}
