use std::fmt;

/// Failure of the Matrix transport.
///
/// `Debug` is written by hand so an access token never reaches logs or error reports,
/// even when the error is built from a request that carried one.
#[derive(Clone, PartialEq, Eq)]
pub enum MatrixError {
    /// The homeserver or token settings cannot form a client.
    Config(String),
    /// HTTP or network failure while talking to the homeserver.
    Transport(String),
    /// The homeserver answered with an error code (`errcode`) and a message.
    Api {
        status: u16,
        errcode: Option<String>,
        message: String,
    },
    /// The homeserver answered with JSON this client cannot read.
    Decode(String),
    /// The requested room is not in the client's snapshot.
    UnknownRoom(String),
    /// An opaque history cursor the client does not hand out, or one the homeserver refused.
    StaleCursor,
    /// A history cursor issued for another room, or a shape this client does not issue.
    CursorMismatch { expected: String },
    /// The operation is outside what the Matrix MVP supports.
    Unsupported(&'static str),
    /// A reaction removal could not find an own matching reaction to redact.
    ReactionNotFound,
}

impl MatrixError {
    pub fn config(message: impl Into<String>) -> Self {
        MatrixError::Config(message.into())
    }

    pub fn transport(message: impl Into<String>) -> Self {
        MatrixError::Transport(message.into())
    }

    pub fn decode(message: impl Into<String>) -> Self {
        MatrixError::Decode(message.into())
    }

    pub fn is_stale_cursor(&self) -> bool {
        matches!(self, MatrixError::StaleCursor)
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            MatrixError::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Debug for MatrixError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MatrixError::Config(message) => formatter.debug_tuple("Config").field(message).finish(),
            MatrixError::Transport(message) => {
                formatter.debug_tuple("Transport").field(message).finish()
            }
            MatrixError::Api {
                status,
                errcode,
                message,
            } => formatter
                .debug_struct("Api")
                .field("status", status)
                .field("errcode", errcode)
                .field("message", message)
                .finish(),
            MatrixError::Decode(message) => formatter.debug_tuple("Decode").field(message).finish(),
            MatrixError::UnknownRoom(room_id) => {
                formatter.debug_tuple("UnknownRoom").field(room_id).finish()
            }
            MatrixError::StaleCursor => formatter.write_str("StaleCursor"),
            MatrixError::CursorMismatch { expected } => formatter
                .debug_struct("CursorMismatch")
                .field("expected", expected)
                .finish(),
            MatrixError::Unsupported(feature) => {
                formatter.debug_tuple("Unsupported").field(feature).finish()
            }
            MatrixError::ReactionNotFound => formatter.write_str("ReactionNotFound"),
        }
    }
}

impl fmt::Display for MatrixError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MatrixError::Config(message) => write!(formatter, "matrix configuration: {message}"),
            MatrixError::Transport(message) => {
                write!(formatter, "matrix request failed: {message}")
            }
            MatrixError::Api {
                status,
                errcode,
                message,
            } => match errcode {
                Some(errcode) => write!(
                    formatter,
                    "matrix homeserver answered HTTP {status} ({errcode}): {message}"
                ),
                None => write!(
                    formatter,
                    "matrix homeserver answered HTTP {status}: {message}"
                ),
            },
            MatrixError::Decode(message) => write!(formatter, "bad matrix answer: {message}"),
            MatrixError::UnknownRoom(room_id) => write!(formatter, "unknown matrix room {room_id}"),
            MatrixError::StaleCursor => {
                formatter.write_str("the matrix history cursor is no longer usable")
            }
            MatrixError::CursorMismatch { expected } => write!(
                formatter,
                "the matrix history cursor does not belong to room {expected}"
            ),
            MatrixError::Unsupported(feature) => {
                write!(formatter, "matrix does not support {feature}")
            }
            MatrixError::ReactionNotFound => {
                formatter.write_str("no own matching matrix reaction to remove")
            }
        }
    }
}

impl std::error::Error for MatrixError {}
