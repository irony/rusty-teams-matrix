# Matrix backend

`crates/matrix` is the Matrix transport for Rusty Teams. It talks the Matrix Client-Server
v3 API directly over `reqwest` and implements the `teams_core::Remote` trait so the existing
chat, sidebar and message UI can run against a Matrix homeserver under `--matrix`.

It is **not** an external plugin yet: it is an in-tree crate selected at compile time. The
`Remote` trait and `dyn Remote` in `SyncEngine` are the extension seam a dynamic plugin would
have to implement. 
## Layout

| File | Purpose |
|---|---|
| `src/client.rs` | `MatrixClient`: HTTP, authentication, `/sync`, history, send/edit/redact, reactions, typing, receipts, media, OAuth metadata and token exchange/refresh helpers. |
| `src/remote.rs` | `impl Remote for MatrixClient`: maps Matrix rooms and events onto Graph-like chats, messages and operations. Unsupported Teams features return `Error::Unsupported`. |
| `src/mapping.rs` | Matrix event JSON to `graph::Message`, HTML/plain body handling, relations, edits, redactions, reactions and opaque history cursors. |
| `src/model.rs` | Serde models for Matrix sync responses, events, rooms, auth metadata and OAuth token responses. |
| `src/media.rs` | `mxc://` parsing and authenticated `/_matrix/client/v1/media/download` URLs. |
| `src/error.rs` | `MatrixError` and conversion into `teams_core::Error::Backend`. |
| `tests/homeserver.rs` | A synthetic loopback homeserver used by the HTTP and OAuth tests. |
| `tests/remote_contract.rs` | Contract tests that exercise the backend through `Remote` and `SyncEngine`. |

## How it fits into the app

```
app views + app-state
        │
        ▼
teams_core::Remote (dyn)
        │
        ├── Graph / Teams backend
        └── matrix::MatrixClient
                  │
                  ▼
          Matrix homeserver + MAS
```

- `crates/core` owns the object-safe `Remote` trait and `SyncEngine<R: Remote + ?Sized>`.
- `app-state` stores an `Engine = SyncEngine<dyn Remote>` and selects either the Teams/Graph
  client or the Matrix client at startup.
- `SyncEngine::as_graph()` and `teams_session()` are available only for the Teams backend;
  Matrix-only code must not depend on them.
- Teams-only surfaces (browser, calls, calendar, presence, agents, drive, search and similar
  operations) are hidden or return `Unsupported` while `--matrix` is active.

## Sign-in

Matrix authentication is delegated to a Matrix Authentication Service (MAS) using OAuth 2.0
Authorization Code with PKCE (`S256`). The flow lives in `crates/app-state/src/matrix_auth.rs`
and uses these client helpers:

1. Read the homeserver auth metadata (`/_matrix/client/v1/auth_metadata`) to find the
   authorization and token endpoints and the issuer.
2. Dynamically register a native public client at the MAS registration endpoint.
3. Create a high-entropy PKCE verifier and its `S256` challenge, and bind a random OAuth
   `state` to the pending login.
4. Open the authorization URL in an app-managed sign-in window when available, with the
   system browser as fallback.
5. Listen on a loopback callback on an ephemeral local port. The callback must carry the
   matching state and an authorization code; errors and timeouts cancel the attempt.
6. Exchange the code as form-encoded data at the MAS `/oauth2/token` endpoint, then store the
   access token and refresh token only in the OS keyring.

The non-secret `matrix-session.json` file stores only the homeserver, user id, device id and
client id. Tokens are never written to SQLite, logs, command-line arguments, environment
variables or documentation. Refreshing a session uses the saved refresh token and rotates the
keyring entries; the running `MatrixClient` can receive the new access token without being
recreated through `MatrixClient::update_tokens`.

## Sync and messages

`MatrixClient::sync` sends `since` after the first call and returns changed rooms, next batch,
left rooms and timeline events. `remote.rs` turns each room into a chat, members and a message
snapshot. History paging uses opaque cursors that encode the room id and pagination token, so
a cursor cannot be sent to another room or mistaken for a Matrix access token.

Message operations map as follows:

- send: `m.room.message` with plain and HTML bodies; mentions become `matrix.to` links
- channel posts: group rooms (three or more joined members and not `m.direct`) are exposed as
  Matrix teams with one channel each, so the existing channel composer can post to them
- channel replies: room messages with `m.relates_to.rel_type = m.thread` and `m.in_reply_to`;
  incoming thread events map back to the root for channel grouping
- edit: replacement event referencing the original event
- delete: redaction of the original event
- reaction: `m.annotation` relation, unset through a redaction
- typing and read horizon: Matrix typing and read-receipt endpoints
- media: `mxc://` resolution through the authenticated media endpoint

The backend intentionally returns `Error::Unsupported` for Teams concepts the Matrix API has
no equivalent for instead of pretending the operation succeeded.

## Configuration and running

The app accepts:

```text
teams --matrix --matrix-homeserver https://matrix.example.org
TEAMS_MATRIX_HOMESERVER=https://matrix.example.org teams --matrix
```

`MatrixConfig` holds the homeserver, access token, optional refresh token, optional device id
and sync timeout. A homeserver must be configured with `--matrix-homeserver` or
`TEAMS_MATRIX_HOMESERVER` and must be HTTP(S). Debug output redacts the access token.

## Tests

Run the crate's tests without rebuilding unrelated packages:

```text
cargo +1.98.0 test --manifest-path crates/matrix/Cargo.toml
```

The tests cover the sync cursor, history paging, send/edit/delete, reactions, typing,
receipts, media authentication, error redaction, OAuth metadata and authorization URL
construction, and the `Remote` contract. Tests use a local synthetic homeserver and never
connect to a real account.

## Status and limits

This is an experimental backend. Current limitations include:

- no dynamic plugin loading; the Matrix backend is compiled into the app
- no Matrix Spaces, threads, encrypted rooms or call support
- Matrix rooms are presented with Teams-like chat semantics; group rooms are shown as
  channels, direct/two-person rooms as chats, and unsupported Graph features are disabled
- channel attachments and announcement banners are not implemented yet
- the MAS callback, refresh rotation and keyring storage need more end-to-end coverage
- the sign-in flow currently uses the managed browser window when available and falls back to
  the OS browser; a fully embedded webview is not implemented yet

Changes that add a new backend capability should update the `Remote` contract and
`tests/remote_contract.rs` alongside the implementation.
