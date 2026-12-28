//! Standalone Matrix Client-Server transport for Rusty Teams.
//!
//! The client speaks the standard Matrix v3 endpoints with `reqwest` and `serde` and
//! maps rooms, events and receipts onto the `teams_core::Remote` contract the chat UI
//! already uses. It does not depend on `matrix-sdk` and it never holds Teams tokens.

pub mod client;
pub mod error;
pub mod mapping;
pub mod media;
pub mod model;
pub mod remote;

pub use client::{
    DEFAULT_HOMESERVER, DEFAULT_SYNC_TIMEOUT, MATRIX_CLIENT_ID, MatrixClient, MatrixConfig, SyncOutcome,
};
pub use error::MatrixError;
pub use mapping::{decode_cursor, encode_cursor};
pub use media::{download_url_for_mxc, parse_mxc};
pub use model::{
    AuthMetadata, ClientRegistrationResponse, MatrixMembership, MatrixMessageType,
    MatrixRoomSnapshot, MatrixSyncResponse, OAuthTokenResponse, RoomEvent, SyncRooms,
};
