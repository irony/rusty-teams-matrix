//! Matrix sign-in and session storage for one account.
//!
//! Berget's homeserver offers SSO login through Element. The user pastes the resulting
//! Matrix access token into the sign-in dialog; it is validated with `/account/whoami`
//! and stored only in the OS keyring, never in the cache database, diagnostics, or logs.

#[cfg(unix)]
use std::io::Write;

use matrix::{MatrixClient, MatrixConfig};
use serde::{Deserialize, Serialize};

const KEYRING_SERVICE: &str = "rusty-teams.matrix";
const SESSION_FILE: &str = "matrix-session.json";

/// What survives across restarts. The access and refresh tokens live only in the keyring;
/// this record contains the homeserver, user id and device id needed to select them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixSessionRecord {
    pub homeserver: String,
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
}

impl MatrixSessionRecord {
    pub fn account_key(&self) -> String {
        format!("{}|{}", self.homeserver, self.user_id)
    }
}

/// A Matrix session read from the OS keyring and the non-secret session record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixSession {
    pub record: MatrixSessionRecord,
    pub access_token: String,
    pub refresh_token: Option<String>,
}

/// Failure while signing in or reading the saved session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixAuthError {
    NotSignedIn,
    Cancelled,
    Api(String),
    Storage(String),
}

impl std::fmt::Display for MatrixAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn => write!(formatter, "not signed in to Matrix"),
            Self::Cancelled => write!(formatter, "Matrix sign-in was cancelled"),
            Self::Api(message) => write!(formatter, "Matrix sign-in failed: {message}"),
            Self::Storage(message) => write!(formatter, "Matrix session storage failed: {message}"),
        }
    }
}

impl std::error::Error for MatrixAuthError {}

/// Location of the non-secret Matrix session record in an account's data folder.
pub fn session_file(account: &store::account::Account) -> Option<std::path::PathBuf> {
    account.data_local_dir().map(|folder| folder.join(SESSION_FILE))
}

pub fn load_record(account: &store::account::Account) -> Option<MatrixSessionRecord> {
    let bytes = std::fs::read(session_file(account)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_record(
    account: &store::account::Account,
    record: &MatrixSessionRecord,
) -> Result<(), MatrixAuthError> {
    let path = session_file(account).ok_or_else(|| {
        MatrixAuthError::Storage("the account has no local data folder".to_owned())
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
    }
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
        file.write_all(&bytes)
            .map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
    }
    #[cfg(not(unix))]
    std::fs::write(&path, bytes).map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
    Ok(())
}

fn keyring_entry(account_id: &str, field: &str) -> Result<keyring::Entry, MatrixAuthError> {
    keyring::Entry::new(KEYRING_SERVICE, &format!("{account_id}|{field}"))
        .map_err(|error| MatrixAuthError::Storage(error.to_string()))
}

async fn keyring_set(
    account_id: String,
    field: &'static str,
    value: String,
) -> Result<(), MatrixAuthError> {
    tokio::task::spawn_blocking(move || {
        let _turn = store::keyring_lock();
        keyring_entry(&account_id, field)?
            .set_password(&value)
            .map_err(|error| MatrixAuthError::Storage(error.to_string()))
    })
    .await
    .map_err(|error| MatrixAuthError::Storage(error.to_string()))?
}

async fn keyring_get(
    account_id: String,
    field: &'static str,
) -> Result<Option<String>, MatrixAuthError> {
    tokio::task::spawn_blocking(move || {
        let _turn = store::keyring_lock();
        match keyring_entry(&account_id, field)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(MatrixAuthError::Storage(error.to_string())),
        }
    })
    .await
    .map_err(|error| MatrixAuthError::Storage(error.to_string()))?
}

async fn keyring_delete(account_id: String, field: &'static str) -> Result<(), MatrixAuthError> {
    tokio::task::spawn_blocking(move || {
        let _turn = store::keyring_lock();
        match keyring_entry(&account_id, field)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(MatrixAuthError::Storage(error.to_string())),
        }
    })
    .await
    .map_err(|error| MatrixAuthError::Storage(error.to_string()))?
}

/// Loads the saved Matrix session and its tokens for the homeserver selected by `--matrix`.
pub async fn load_session(
    account: &store::account::Account,
    homeserver: &str,
) -> Result<MatrixSession, MatrixAuthError> {
    let record = load_record(account).ok_or(MatrixAuthError::NotSignedIn)?;
    let selected = crate::backend::validate_matrix_homeserver(homeserver)
        .map_err(MatrixAuthError::Storage)?;
    if record.homeserver.trim_end_matches('/') != selected {
        return Err(MatrixAuthError::NotSignedIn);
    }
    let account_id = record.account_key();
    let access_token = keyring_get(account_id.clone(), "access")
        .await?
        .ok_or(MatrixAuthError::NotSignedIn)?;
    let refresh_token = keyring_get(account_id, "refresh").await?;
    Ok(MatrixSession {
        record,
        access_token,
        refresh_token,
    })
}

/// Stores a newly exchanged or refreshed Matrix session.
pub async fn save_session(
    account: &store::account::Account,
    session: &MatrixSession,
) -> Result<(), MatrixAuthError> {
    let account_id = session.record.account_key();
    keyring_set(account_id.clone(), "access", session.access_token.clone()).await?;
    match &session.refresh_token {
        Some(token) => keyring_set(account_id, "refresh", token.clone()).await?,
        None => keyring_delete(account_id, "refresh").await?,
    }
    save_record(account, &session.record)
}

/// Removes the Matrix session and both tokens. Never touches Teams credentials.
pub async fn clear_session(account: &store::account::Account) {
    if let Some(record) = load_record(account) {
        let account_id = record.account_key();
        let _ = keyring_delete(account_id.clone(), "access").await;
        let _ = keyring_delete(account_id, "refresh").await;
    }
    if let Some(path) = session_file(account) {
        let _ = std::fs::remove_file(path);
    }
}

/// Builds a Matrix client from a stored session without performing a request.
pub fn client_for_session(session: &MatrixSession) -> Result<MatrixClient, MatrixAuthError> {
    let config = MatrixConfig::new(
        &session.record.homeserver,
        session.access_token.clone(),
        matrix::DEFAULT_SYNC_TIMEOUT,
    )
    .with_refresh_token(session.refresh_token.clone())
    .with_device_id(session.record.device_id.clone());
    MatrixClient::new(config).map_err(|error| MatrixAuthError::Api(error.to_string()))
}

/// Validates a token copied from Element/Matrix against `/account/whoami` and stores the
/// resulting session in the OS keyring. The token is never written to the session file.
pub async fn sign_in_with_token(
    account: &store::account::Account,
    homeserver: &str,
    access_token: &str,
) -> Result<MatrixSession, MatrixAuthError> {
    let homeserver = crate::backend::validate_matrix_homeserver(homeserver)
        .map_err(MatrixAuthError::Storage)?;
    let access_token = access_token.trim();
    if access_token.is_empty() {
        return Err(MatrixAuthError::Api("the access token is empty".to_owned()));
    }
    let config = MatrixConfig::new(&homeserver, access_token, matrix::DEFAULT_SYNC_TIMEOUT);
    let client = MatrixClient::new(config)
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let whoami = client
        .whoami()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if whoami.user_id.is_empty() {
        return Err(MatrixAuthError::Api(
            "the homeserver returned no Matrix user id".to_owned(),
        ));
    }
    let record = MatrixSessionRecord {
        homeserver,
        user_id: whoami.user_id,
        device_id: whoami.device_id,
    };
    let session = MatrixSession {
        record,
        access_token: access_token.to_owned(),
        refresh_token: None,
    };
    save_session(account, &session).await?;
    Ok(session)
}
