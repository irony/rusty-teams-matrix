//! Matrix sign-in through Matrix Authentication Service (MAS) OAuth 2.0 + PKCE.
//!
//! The user signs in on the homeserver's authorization page in the OS browser. MAS redirects
//! back to a loopback callback for the same device; the code is exchanged for a short-lived
//! Matrix access token and a refresh token. Both tokens are stored only in the OS keyring.

#[cfg(unix)]
use std::io::Write;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use matrix::{MatrixClient, MatrixConfig};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const KEYRING_SERVICE: &str = "rusty-teams.matrix";
const SESSION_FILE: &str = "matrix-session.json";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What survives across restarts. The access and refresh tokens live only in the keyring;
/// this record contains the homeserver, user id and device id needed to select them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixSessionRecord {
    pub homeserver: String,
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub issuer: Option<String>,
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
    pub expires_at: Option<Instant>,
}

/// Failure while signing in or reading the saved session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixAuthError {
    NotSignedIn,
    Cancelled,
    InvalidCallback(String),
    Api(String),
    Storage(String),
}

impl std::fmt::Display for MatrixAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn => write!(formatter, "not signed in to Matrix"),
            Self::Cancelled => write!(formatter, "Matrix sign-in was cancelled"),
            Self::InvalidCallback(reason) => {
                write!(
                    formatter,
                    "the Matrix sign-in callback was invalid: {reason}"
                )
            }
            Self::Api(message) => write!(formatter, "Matrix sign-in failed: {message}"),
            Self::Storage(message) => write!(formatter, "Matrix session storage failed: {message}"),
        }
    }
}

impl std::error::Error for MatrixAuthError {}

/// Location of the non-secret Matrix session record in an account's data folder.
pub fn session_file(account: &store::account::Account) -> Option<std::path::PathBuf> {
    account
        .data_local_dir()
        .map(|folder| folder.join(SESSION_FILE))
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
    let selected =
        crate::backend::validate_matrix_homeserver(homeserver).map_err(MatrixAuthError::Storage)?;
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
        expires_at: None,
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

/// A pending OAuth authorization: state and PKCE verifier stay in the app, never in browser
/// history. MAS redirects back to a loopback listener with the authorization code.
pub struct PendingMatrixLogin {
    pub authorize_url: String,
    pub state: String,
    pub code_verifier: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub homeserver: String,
    pub issuer: String,
    pub device_id: String,
    pub listener: tokio::net::TcpListener,
}

impl std::fmt::Debug for PendingMatrixLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingMatrixLogin")
            .field("authorize_url", &"<redacted>")
            .field("homeserver", &self.homeserver)
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// Discovers MAS, registers (or reuses) a native public client, and returns the browser URL
/// plus the loopback listener that receives the authorization code.
pub async fn begin_sso(homeserver: &str) -> Result<PendingMatrixLogin, MatrixAuthError> {
    let homeserver =
        crate::backend::validate_matrix_homeserver(homeserver).map_err(MatrixAuthError::Storage)?;
    let probe = MatrixClient::new(MatrixConfig::new(
        &homeserver,
        "oauth-discovery",
        matrix::DEFAULT_SYNC_TIMEOUT,
    ))
    .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let metadata = probe
        .auth_metadata()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if metadata.authorization_endpoint.is_empty() || metadata.token_endpoint.is_empty() {
        return Err(MatrixAuthError::Api(
            "the homeserver did not advertise Matrix OAuth/MAS endpoints".to_owned(),
        ));
    }
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|error| MatrixAuthError::Storage(error.to_string()))?;
    let port = listener
        .local_addr()
        .map_err(|error| MatrixAuthError::Storage(error.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let registration = probe.register_native_client(&metadata, &redirect_uri).await;
    let client_id = match registration {
        Ok(registration) if !registration.client_id.is_empty() => registration.client_id,
        Ok(_) => {
            return Err(MatrixAuthError::Api(
                "MAS returned no client_id for the native sign-in client".to_owned(),
            ));
        }
        Err(error) => return Err(MatrixAuthError::Api(error.to_string())),
    };
    let state = random_token(32);
    let code_verifier = random_token(64);
    let code_challenge = pkce_challenge(&code_verifier);
    let device_id = format!("rustyteams{}", random_token(24).to_lowercase());
    let authorize_url = MatrixClient::oauth_authorize_url(
        &metadata,
        &client_id,
        &redirect_uri,
        &state,
        &code_challenge,
        &device_id,
    )
    .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    Ok(PendingMatrixLogin {
        authorize_url,
        state,
        code_verifier,
        client_id,
        redirect_uri,
        homeserver,
        issuer: metadata.issuer,
        device_id,
        listener,
    })
}

/// Waits for MAS' redirect, validates state, exchanges the code for tokens, and saves them.
pub async fn finish_sso(
    account: &store::account::Account,
    pending: PendingMatrixLogin,
) -> Result<MatrixSession, MatrixAuthError> {
    let code = wait_for_callback(&pending.listener, &pending.state).await?;
    let client = MatrixClient::new(MatrixConfig::new(
        &pending.homeserver,
        "oauth-pending",
        matrix::DEFAULT_SYNC_TIMEOUT,
    ))
    .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let metadata = client
        .auth_metadata()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let token = client
        .exchange_oauth_code(
            &metadata,
            &pending.client_id,
            &pending.redirect_uri,
            &code,
            &pending.code_verifier,
        )
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if token.access_token.trim().is_empty() {
        return Err(MatrixAuthError::Api(
            "the authorization server returned no access token".to_owned(),
        ));
    }
    let config = MatrixConfig::new(
        &pending.homeserver,
        token.access_token.clone(),
        matrix::DEFAULT_SYNC_TIMEOUT,
    )
    .with_refresh_token(token.refresh_token.clone())
    .with_device_id(Some(pending.device_id.clone()));
    let authed =
        MatrixClient::new(config).map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let whoami = authed
        .whoami()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if whoami.user_id.is_empty() {
        return Err(MatrixAuthError::Api(
            "the homeserver returned no Matrix user id".to_owned(),
        ));
    }
    let session = MatrixSession {
        record: MatrixSessionRecord {
            homeserver: pending.homeserver,
            user_id: whoami.user_id,
            device_id: Some(pending.device_id),
            client_id: Some(pending.client_id),
            issuer: Some(pending.issuer),
        },
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: token
            .expires_in
            .map(|seconds| Instant::now() + Duration::from_secs(seconds)),
    };
    save_session(account, &session).await?;
    Ok(session)
}

/// Finds the authorization token from a MAS redirect on the loopback listener. Browser
/// preconnect requests without a code are ignored.
async fn wait_for_callback(
    listener: &tokio::net::TcpListener,
    expected_state: &str,
) -> Result<String, MatrixAuthError> {
    let deadline = Instant::now() + CALLBACK_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err(MatrixAuthError::Cancelled);
        }
        let accept = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        let Ok(Ok((mut stream, _))) = accept else {
            continue;
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buffer = vec![0u8; 16 * 1024];
        let count = stream.read(&mut buffer).await.unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..count]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default();
        let Some((_, query)) = target.split_once('?') else {
            continue;
        };
        let mut code = None;
        let mut state = None;
        let mut error = None;
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match name.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => state = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                _ => {}
            }
        }
        let (status, message) = if let Some(error) = error.as_ref() {
            (200, format!("Matrix sign-in was not completed: {error}"))
        } else if state.as_deref() != Some(expected_state) {
            (400, "Matrix sign-in state did not match".to_owned())
        } else if code.is_none() {
            continue;
        } else {
            (
                200,
                "Matrix sign-in complete. You can close this tab and return to Rusty Teams."
                    .to_owned(),
            )
        };
        let body = format!(
            r#"<!doctype html><meta charset="utf-8"><title>Rusty Teams</title><p>{message}</p>"#
        );
        let response = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        if let Some(error) = error {
            return Err(MatrixAuthError::InvalidCallback(error));
        }
        if state.as_deref() != Some(expected_state) {
            // A browser probe to the wrong URL does not end a pending login.
            continue;
        }
        return code.ok_or(MatrixAuthError::Cancelled);
    }
}

fn random_token(byte_count: usize) -> String {
    let mut bytes = vec![0u8; byte_count];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Refreshes a saved access token using the stored refresh token. Used when a Matrix request
/// reports an expired token; the new tokens replace the old values in the OS keyring.
pub async fn refresh_session(
    account: &store::account::Account,
    session: &MatrixSession,
) -> Result<MatrixSession, MatrixAuthError> {
    let refresh = session
        .refresh_token
        .as_deref()
        .ok_or(MatrixAuthError::NotSignedIn)?;
    let client = client_for_session(session)?;
    let metadata = client
        .auth_metadata()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let token = client
        .refresh_oauth_session(
            &metadata,
            session
                .record
                .client_id
                .as_deref()
                .unwrap_or(matrix::MATRIX_CLIENT_ID),
            refresh,
        )
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if token.access_token.trim().is_empty() {
        return Err(MatrixAuthError::Api(
            "the refresh returned no access token".to_owned(),
        ));
    }
    let mut refreshed = session.clone();
    refreshed.access_token = token.access_token;
    if token.refresh_token.is_some() {
        refreshed.refresh_token = token.refresh_token;
    }
    refreshed.expires_at = token
        .expires_in
        .map(|seconds| Instant::now() + Duration::from_secs(seconds));
    save_session(account, &refreshed).await?;
    Ok(refreshed)
}

/// Validates a token copied from Element/Matrix against `/account/whoami` and stores the
/// resulting session in the OS keyring. Kept for scripted/manual migration only.
pub async fn sign_in_with_token(
    account: &store::account::Account,
    homeserver: &str,
    access_token: &str,
) -> Result<MatrixSession, MatrixAuthError> {
    let homeserver =
        crate::backend::validate_matrix_homeserver(homeserver).map_err(MatrixAuthError::Storage)?;
    let access_token = access_token.trim();
    if access_token.is_empty() {
        return Err(MatrixAuthError::Api("the access token is empty".to_owned()));
    }
    let config = MatrixConfig::new(&homeserver, access_token, matrix::DEFAULT_SYNC_TIMEOUT);
    let client =
        MatrixClient::new(config).map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    let whoami = client
        .whoami()
        .await
        .map_err(|error| MatrixAuthError::Api(error.to_string()))?;
    if whoami.user_id.is_empty() {
        return Err(MatrixAuthError::Api(
            "the homeserver returned no Matrix user id".to_owned(),
        ));
    }
    let session = MatrixSession {
        record: MatrixSessionRecord {
            homeserver,
            user_id: whoami.user_id,
            device_id: whoami.device_id,
            client_id: Some(matrix::MATRIX_CLIENT_ID.to_owned()),
            issuer: None,
        },
        access_token: access_token.to_owned(),
        refresh_token: None,
        expires_at: None,
    };
    save_session(account, &session).await?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_the_rfc_7636_s256_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
