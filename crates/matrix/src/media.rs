//! Matrix content URIs (`mxc://server/media`) and authenticated media downloads.
//!
//! Matrix 1.11 moved media behind `/_matrix/client/v1/media/download/{server}/{media}`,
//! which needs the access token. `mxc://` is expanded to that endpoint; a plain HTTPS
//! URL that some homeservers still hand out is returned as its authenticated variant
//! when it points at the same homeserver.

use crate::error::MatrixError;

/// The parts of an `mxc://` URI: the homeserver name and the opaque media id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MxcUri {
    pub server: String,
    pub media: String,
}

impl MxcUri {
    pub fn as_string(&self) -> String {
        format!("mxc://{}/{}", self.server, self.media)
    }
}

/// Parses `mxc://server/media`. Anything else, including an empty server or media
/// segment, is not an MXC URI.
pub fn parse_mxc(value: &str) -> Option<MxcUri> {
    let rest = value.strip_prefix("mxc://")?;
    let (server, media) = rest.split_once('/')?;
    if server.is_empty() || media.is_empty() || media.contains('/') {
        return None;
    }
    Some(MxcUri {
        server: server.to_owned(),
        media: media.to_owned(),
    })
}

/// Expands an `mxc://` URI into the authenticated Matrix media download endpoint.
pub fn download_url_for_mxc(homeserver: &str, value: &str) -> Result<String, MatrixError> {
    let mxc = parse_mxc(value).ok_or_else(|| {
        MatrixError::decode(format!("not an mxc:// uri: {}", truncate(value, 80)))
    })?;
    let base = homeserver.trim_end_matches('/');
    Ok(format!(
        "{base}/_matrix/client/v1/media/download/{}/{}",
        encode_segment(&mxc.server),
        encode_segment(&mxc.media)
    ))
}

/// Whether `value` already is an authenticated media download path on `homeserver`.
pub fn is_homeserver_media_url(homeserver: &str, value: &str) -> bool {
    let base = homeserver.trim_end_matches('/');
    value.starts_with(&format!("{base}/_matrix/client/v1/media/download/"))
        || value.starts_with(&format!("{base}/_matrix/media/v3/download/"))
        || value.starts_with(&format!("{base}/_matrix/media/r0/download/"))
}

fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn truncate(value: &str, length: usize) -> String {
    value.chars().take(length).collect()
}
