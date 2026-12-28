//! Opaque history cursors and the client-side rollup of raw room events.
//!
//! Matrix has no Teams "next link" and no guarantee that an engine understands Matrix
//! identifiers. Cursors are therefore opaque, URL-safe base64 tokens the engine only
//! stores and hands back. The token says which room the page was read from and the
//! `end` token the homeserver returned, so a page from another room or a token this
//! client did not issue is refused as stale.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;

use crate::error::MatrixError;
use crate::model::{MatrixMessageType, RoomEvent};

const CURSOR_PREFIX: &str = "mx1:";

/// Encodes `room_id` + Matrix `end` token as one URL-safe opaque cursor.
pub fn encode_cursor(room_id: &str, end: &str) -> String {
    let payload = serde_json::json!({ "r": room_id, "e": end }).to_string();
    format!("{CURSOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
}

/// Reads a cursor back. Anything this client did not write is stale.
pub fn decode_cursor(cursor: &str, room_id: &str) -> Result<String, MatrixError> {
    let encoded = cursor
        .strip_prefix(CURSOR_PREFIX)
        .ok_or(MatrixError::CursorMismatch {
            expected: room_id.to_owned(),
        })?;
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| MatrixError::StaleCursor)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| MatrixError::StaleCursor)?;
    let cursor_room = value
        .get("r")
        .and_then(Value::as_str)
        .ok_or(MatrixError::StaleCursor)?;
    if cursor_room != room_id {
        return Err(MatrixError::CursorMismatch {
            expected: room_id.to_owned(),
        });
    }
    value
        .get("e")
        .and_then(Value::as_str)
        .filter(|end| !end.is_empty())
        .map(str::to_owned)
        .ok_or(MatrixError::StaleCursor)
}

/// Reads `m.relates_to` from a timeline event, both the current `rel_type` shape and the
/// legacy `m.in_reply_to` / `m.replace` blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelatesTo {
    pub rel_type: Option<String>,
    pub event_id: Option<String>,
    pub key: Option<String>,
    pub reply_to: Option<String>,
}

impl RelatesTo {
    pub fn from_content(content: &Value) -> Self {
        let relates = content.get("m.relates_to");
        let rel_type = relates
            .and_then(|value| value.get("rel_type"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let event_id = relates
            .and_then(|value| value.get("event_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = relates
            .and_then(|value| value.get("key"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let thread_root = (rel_type.as_deref() == Some("m.thread"))
            .then_some(event_id.as_deref())
            .flatten()
            .map(str::to_owned);
        let reply_to = thread_root.clone().or_else(|| {
            relates
                .and_then(|value| value.get("m.in_reply_to"))
                .and_then(|reply| reply.get("event_id"))
                .and_then(Value::as_str)
                .or_else(|| {
                    content
                        .pointer("/m.relates_to/m.in_reply_to/event_id")
                        .and_then(Value::as_str)
                })
                .map(str::to_owned)
        });
        RelatesTo {
            rel_type,
            event_id,
            key,
            reply_to,
        }
    }

    pub fn is_replace(&self) -> bool {
        self.rel_type.as_deref() == Some("m.replace")
    }

    pub fn is_annotation(&self) -> bool {
        self.rel_type.as_deref() == Some("m.annotation")
    }

    pub fn is_reply(&self) -> bool {
        self.rel_type.as_deref() == Some("m.in_reply_to") || self.reply_to.is_some()
    }
}

/// The visible message text of a `m.room.message` event.
///
/// `format` of `org.matrix.custom.html` uses `formatted_body` as HTML; everything else is
/// escaped plain text turned into Teams-style HTML paragraphs.
pub fn message_html(content: &Value) -> String {
    let formatted = content
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|format| format == "org.matrix.custom.html");
    if formatted
        && let Some(html) = content
            .get("formatted_body")
            .and_then(Value::as_str)
            .filter(|html| !html.trim().is_empty())
    {
        return html.to_owned();
    }
    let body = content.get("body").and_then(Value::as_str).unwrap_or("");
    plain_text_html(body)
}

/// Escapes plain text and keeps line breaks the way Teams renders chat HTML.
pub fn plain_text_html(text: &str) -> String {
    let escaped = escape_html(text);
    if escaped.is_empty() {
        return String::new();
    }
    let mut html = String::from("<p>");
    for (index, line) in escaped.split('\n').enumerate() {
        if index > 0 {
            html.push_str("<br>");
        }
        html.push_str(line.trim_end_matches('\r'));
    }
    html.push_str("</p>");
    html
}

/// The plain-text form of a Matrix event used for the `body` field of sent events.
///
/// Teams hands the engine HTML, so the plain text is derived from it: tags become line
/// breaks and entities are decoded.
pub fn html_to_plain(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for character in html.chars() {
        match character {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if matches!(name.to_ascii_lowercase().as_str(), "p" | "div" | "li") {
                    if !text.ends_with('\n') && !text.is_empty() {
                        text.push('\n');
                    }
                } else if matches!(name.to_ascii_lowercase().as_str(), "br") {
                    text.push('\n');
                }
                tag.clear();
            }
            _ if in_tag => tag.push(character),
            _ => text.push(character),
        }
    }
    let decoded = decode_entities(&text);
    let mut lines: Vec<&str> = decoded.split('\n').map(str::trim_end).collect();
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

pub fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// One message after merging timeline redactions, edits and reactions.
#[derive(Debug, Clone)]
pub struct PolledMessage {
    pub event: RoomEvent,
    pub content: Value,
    pub redacted: bool,
    pub reactions: Vec<PolledReaction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolledReaction {
    pub event_id: String,
    pub sender: String,
    pub key: String,
}

impl PolledMessage {
    pub fn event_id(&self) -> Option<&str> {
        self.event.event_id.as_deref()
    }

    pub fn message_type(&self) -> MatrixMessageType {
        MatrixMessageType::parse(
            self.content
                .get("msgtype")
                .and_then(Value::as_str)
                .unwrap_or("m.text"),
        )
    }

    pub fn body(&self) -> Option<&str> {
        self.content.get("body").and_then(Value::as_str)
    }

    pub fn relates_to(&self) -> RelatesTo {
        RelatesTo::from_content(&self.content)
    }
}

/// Reduces a list of raw room events into timeline messages.
///
/// A redacted message stays in the list as a deleted marker (Teams shows a deleted line,
/// it does not hide the row). A `m.replace` event is folded into its target, and a
/// `m.reaction` event becomes a `PolledReaction` on the target message. Events that are
/// not messages are skipped.
pub fn poll_messages(events: &[RoomEvent]) -> Vec<PolledMessage> {
    poll_messages_with(events, &[])
}

/// Like [`poll_messages`], also merging `m.reaction` and `m.room.redaction` events the
/// homeserver returned outside the page (for example from `/relations`).
pub fn poll_messages_with(
    events: &[RoomEvent],
    extra_relations: &[RoomEvent],
) -> Vec<PolledMessage> {
    use std::collections::{BTreeSet, HashMap};

    // 1. Collect every redaction and replacement target first: a redaction or edit can
    //    sit before or after the message it changes in a backwards page.
    let mut redacted_ids: BTreeSet<String> = BTreeSet::new();
    let mut replacements: HashMap<String, Value> = HashMap::new();
    let mut reaction_events: Vec<&RoomEvent> = Vec::new();

    for event in events.iter().chain(extra_relations.iter()) {
        match event.event_type.as_str() {
            "m.room.redaction" => {
                if let Some(target) = event.content.get("redacts").and_then(Value::as_str) {
                    redacted_ids.insert(target.to_owned());
                }
            }
            "m.reaction" => reaction_events.push(event),
            "m.room.message" => {
                let relates = RelatesTo::from_content(&event.content);
                if relates.is_replace()
                    && let Some(target) = relates.event_id
                {
                    replacements.insert(target, event.content.clone());
                }
            }
            _ => {}
        }
    }

    // 2. Build the list of messages in page order, folding edits and redactions.
    let mut messages: Vec<PolledMessage> = Vec::new();
    let mut index_by_event: HashMap<String, usize> = HashMap::new();
    for event in events {
        if event.event_type == "m.room.message" {
            {
                let relates = RelatesTo::from_content(&event.content);
                if relates.is_replace() {
                    continue;
                }
                let event_id = event.event_id.clone();
                let server_redacted = event
                    .unsigned
                    .as_ref()
                    .and_then(|unsigned| unsigned.redacted_because.as_ref())
                    .is_some()
                    || event_id
                        .as_deref()
                        .is_some_and(|id| redacted_ids.contains(id));
                let mut content = event.content.clone();
                if !server_redacted
                    && let Some(edit) = event_id.as_deref().and_then(|id| replacements.get(id))
                {
                    content = edit
                        .get("m.new_content")
                        .cloned()
                        .unwrap_or_else(|| edit.clone());
                }
                if server_redacted {
                    content = Value::Null;
                }
                let position = messages.len();
                if let Some(id) = event_id {
                    index_by_event.insert(id, position);
                }
                messages.push(PolledMessage {
                    event: event.clone(),
                    content,
                    redacted: server_redacted,
                    reactions: Vec::new(),
                });
            }
        }
    }

    // 3. Attach every non-redacted reaction to its target message.
    for event in reaction_events {
        let relates = RelatesTo::from_content(&event.content);
        if !relates.is_annotation() {
            continue;
        }
        let (Some(target), Some(key)) = (relates.event_id, relates.key) else {
            continue;
        };
        let reaction_event_id = event.event_id.clone().unwrap_or_default();
        if redacted_ids.contains(&reaction_event_id) {
            continue;
        }
        let Some(&position) = index_by_event.get(&target) else {
            continue;
        };
        if messages[position]
            .reactions
            .iter()
            .any(|reaction| reaction.event_id == reaction_event_id)
        {
            continue;
        }
        messages[position].reactions.push(PolledReaction {
            event_id: reaction_event_id,
            sender: event.sender.clone().unwrap_or_default(),
            key,
        });
    }

    for message in &mut messages {
        message.reactions.sort_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| left.event_id.cmp(&right.event_id))
        });
    }

    messages
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(event_type: &str, event_id: &str, sender: &str, content: Value) -> RoomEvent {
        RoomEvent {
            event_type: event_type.to_owned(),
            event_id: Some(event_id.to_owned()),
            sender: Some(sender.to_owned()),
            origin_server_ts: Some(0),
            state_key: None,
            unsigned: None,
            content,
        }
    }

    #[test]
    fn plain_text_becomes_escaped_paragraphs_with_line_breaks() {
        assert_eq!(plain_text_html("a < b & c"), "<p>a &lt; b &amp; c</p>");
        assert_eq!(plain_text_html("one\ntwo"), "<p>one<br>two</p>");
        assert_eq!(plain_text_html(""), "");
    }

    #[test]
    fn custom_html_uses_formatted_body_and_plain_text_otherwise() {
        let html = message_html(&json!({
            "msgtype": "m.text",
            "body": "<script>",
            "format": "org.matrix.custom.html",
            "formatted_body": "<b>hi</b>"
        }));
        assert_eq!(html, "<b>hi</b>");
        let plain = message_html(&json!({
            "msgtype": "m.text",
            "body": "<script>"
        }));
        assert_eq!(plain, "<p>&lt;script&gt;</p>");
    }

    #[test]
    fn html_to_plain_decodes_entities_and_keeps_lines() {
        assert_eq!(html_to_plain("<p>a &amp; b</p><p>c</p>"), "a & b\nc");
        assert_eq!(html_to_plain("<p>x<br>y</p>"), "x\ny");
        assert_eq!(html_to_plain("<b>bold</b>"), "bold");
    }

    #[test]
    fn cursor_round_trips_and_rejects_other_rooms_or_garbage() {
        let cursor = encode_cursor("!room:example", "t47429-4392820_219380_26003");
        assert!(cursor.starts_with("mx1:"));
        assert!(
            cursor
                .chars()
                .all(|character| character.is_ascii_alphanumeric()
                    || matches!(character, '-' | '_' | ':'))
        );
        assert_eq!(
            decode_cursor(&cursor, "!room:example").unwrap(),
            "t47429-4392820_219380_26003"
        );
        assert!(matches!(
            decode_cursor(&cursor, "!other:example"),
            Err(MatrixError::CursorMismatch { .. })
        ));
        assert!(matches!(
            decode_cursor("chat-before:5", "!room:example"),
            Err(MatrixError::CursorMismatch { .. })
        ));
        assert!(matches!(
            decode_cursor("mx1:not-base64", "!room:example"),
            Err(MatrixError::StaleCursor)
        ));
    }

    #[test]
    fn poll_messages_merges_edits_redactions_and_reactions() {
        let events = vec![
            event(
                "m.room.message",
                "$m1",
                "@ada:example",
                json!({"msgtype": "m.text", "body": "hello"}),
            ),
            event(
                "m.room.message",
                "$m2",
                "@me:example",
                json!({"msgtype": "m.text", "body": "gone"}),
            ),
            event(
                "m.room.redaction",
                "$r1",
                "@me:example",
                json!({"redacts": "$m2"}),
            ),
            event(
                "m.room.message",
                "$e1",
                "@ada:example",
                json!({
                    "msgtype": "m.text",
                    "body": "* hello!",
                    "m.new_content": {"msgtype": "m.text", "body": "hello!"},
                    "m.relates_to": {"rel_type": "m.replace", "event_id": "$m1"}
                }),
            ),
            event(
                "m.reaction",
                "$rx1",
                "@me:example",
                json!({
                    "m.relates_to": {
                        "rel_type": "m.annotation",
                        "event_id": "$m1",
                        "key": "👍"
                    }
                }),
            ),
            event(
                "m.reaction",
                "$rx2",
                "@ada:example",
                json!({
                    "m.relates_to": {
                        "rel_type": "m.annotation",
                        "event_id": "$m1",
                        "key": "👍"
                    }
                }),
            ),
        ];
        let messages = poll_messages(&events);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].event_id(), Some("$m1"));
        assert_eq!(messages[0].body(), Some("hello!"));
        assert!(!messages[0].redacted);
        assert_eq!(messages[0].reactions.len(), 2);
        assert_eq!(messages[0].reactions[0].key, "👍");
        assert!(messages[1].redacted);
        assert_eq!(messages[1].body(), None);
    }

    #[test]
    fn a_redacted_reaction_is_not_counted() {
        let events = vec![
            event(
                "m.room.message",
                "$m1",
                "@ada:example",
                json!({"msgtype": "m.text", "body": "hello"}),
            ),
            event(
                "m.reaction",
                "$rx1",
                "@me:example",
                json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": "$m1", "key": "👍"}}),
            ),
            event(
                "m.room.redaction",
                "$r1",
                "@me:example",
                json!({"redacts": "$rx1"}),
            ),
        ];
        let messages = poll_messages(&events);
        assert!(messages[0].reactions.is_empty());
    }

    #[test]
    fn relations_from_the_page_merge_into_message_reactions() {
        let events = vec![event(
            "m.room.message",
            "$m1",
            "@ada:example",
            json!({"msgtype": "m.text", "body": "hello"}),
        )];
        let relations = vec![event(
            "m.reaction",
            "$rx1",
            "@me:example",
            json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": "$m1", "key": "🎉"}}),
        )];
        let messages = poll_messages_with(&events, &relations);
        assert_eq!(messages[0].reactions.len(), 1);
        assert_eq!(messages[0].reactions[0].key, "🎉");
    }

    #[test]
    fn message_types_are_recognised() {
        assert_eq!(MatrixMessageType::parse("m.text"), MatrixMessageType::Text);
        assert_eq!(
            MatrixMessageType::parse("m.notice"),
            MatrixMessageType::Notice
        );
        assert_eq!(
            MatrixMessageType::parse("m.emote"),
            MatrixMessageType::Emote
        );
        assert_eq!(
            MatrixMessageType::parse("m.image"),
            MatrixMessageType::Image
        );
        assert_eq!(MatrixMessageType::parse("m.file"), MatrixMessageType::File);
        assert_eq!(
            MatrixMessageType::parse("m.location"),
            MatrixMessageType::Other
        );
    }
}
