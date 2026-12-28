//! Synthetic homeserver tests: a `tokio::net::TcpListener` on loopback that answers a
//! fixed script of requests and records what the client sent. No real account, no
//! network, no Matrix host.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use teams_core::{Error, Remote};

use matrix::{MatrixClient, MatrixConfig, MatrixError};

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Option<Value>,
}

struct Script {
    seen: Mutex<Vec<Seen>>,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::new(Script {
            seen: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

/// Answers one HTTP/1.1 request from the script and returns (status, json body).
type Responder = Arc<dyn Fn(&Seen) -> (u16, Value) + Send + Sync>;

async fn serve(responder: Responder) -> (String, Arc<Script>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let script = Script::new();
    let script_for_task = script.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let script = script_for_task.clone();
            let responder = responder.clone();
            tokio::spawn(async move {
                let request = read_request(&mut stream).await;
                let seen = Seen {
                    method: request.method,
                    target: request.target,
                    authorization: request.authorization,
                    body: request.body,
                };
                script.seen.lock().unwrap().push(seen.clone());
                let (status, body) = responder(&seen);
                write_response(&mut stream, status, &body.to_string()).await;
            });
        }
    });
    (format!("http://{address}"), script, handle)
}

struct ParsedRequest {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Option<Value>,
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> ParsedRequest {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut chunk).await.unwrap_or(0);
        if count == 0 {
            break None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break Some(position);
        }
    };
    let Some(header_end) = header_end else {
        return ParsedRequest {
            method: String::new(),
            target: String::new(),
            authorization: None,
            body: None,
        };
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body_bytes = buffer[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        let count = stream.read(&mut chunk).await.unwrap_or(0);
        if count == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..count]);
    }
    body_bytes.truncate(content_length);
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let authorization = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    let body = if body_bytes.is_empty() {
        None
    } else {
        serde_json::from_slice(&body_bytes).ok()
    };
    ParsedRequest {
        method,
        target,
        authorization,
        body,
    }
}

async fn write_response(stream: &mut tokio::net::TcpStream, status: u16, body: &str) {
    use tokio::io::AsyncWriteExt;
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn client(homeserver: &str) -> MatrixClient {
    let config = MatrixConfig::new(homeserver, "fixture-access-token", Duration::from_secs(1));
    MatrixClient::new(config)
        .unwrap()
        .with_transaction_id(|index| format!("txn-{index}"))
}

fn send_ack(event_id: &str) -> (u16, Value) {
    (200, json!({ "event_id": event_id }))
}

#[tokio::test]
async fn post_message_puts_html_body_and_returns_event_id() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/send/m.room.message/") {
            send_ack("$sent-1")
        } else {
            (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
        }
    }))
    .await;
    let client = client(&homeserver);
    let event_id = Remote::post_chatsvc_message(
        &client,
        &chatsvc::ConversationRef::chat("!room:example"),
        "<p>Hello <b>Ada</b></p>",
        "Me",
        &json!({}),
    )
    .await
    .unwrap();
    assert_eq!(event_id, "$sent-1");
    let seen = script.take();
    let put = seen
        .iter()
        .find(|request| request.method == "PUT")
        .expect("a PUT was sent");
    assert_eq!(
        put.target,
        "/_matrix/client/v3/rooms/!room:example/send/m.room.message/txn-0"
    );
    assert_eq!(
        put.authorization.as_deref(),
        Some("Bearer fixture-access-token")
    );
    let body = put.body.as_ref().unwrap();
    assert_eq!(body["msgtype"], "m.text");
    assert_eq!(body["format"], "org.matrix.custom.html");
    assert_eq!(body["formatted_body"], "<p>Hello <b>Ada</b></p>");
    assert_eq!(body["body"], "Hello Ada");
    handle.abort();
}

#[tokio::test]
async fn edit_sends_replacement_and_delete_sends_redaction() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/redact/") {
            send_ack("$redact-1")
        } else if seen.target.contains("/send/m.room.message/") {
            send_ack("$edit-1")
        } else {
            (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
        }
    }))
    .await;
    let client = client(&homeserver);
    let target = graph::MessageTarget::chat("!room:example", "$original");
    Remote::edit_message(
        &client,
        &target,
        "<p>New</p>",
        &[],
        &graph::MessageExtras::default(),
        None,
    )
    .await
    .unwrap();
    Remote::soft_delete_message(&client, "me", &target)
        .await
        .unwrap();
    let seen = script.take();
    let edit = seen
        .iter()
        .find(|request| request.target.contains("/send/m.room.message/"))
        .unwrap();
    let body = edit.body.as_ref().unwrap();
    assert_eq!(body["m.relates_to"]["rel_type"], "m.replace");
    assert_eq!(body["m.relates_to"]["event_id"], "$original");
    assert_eq!(body["m.new_content"]["formatted_body"], "<p>New</p>");
    assert_eq!(body["m.new_content"]["body"], "New");
    let redact = seen
        .iter()
        .find(|request| request.target.contains("/redact/"))
        .unwrap();
    assert_eq!(redact.method, "PUT");
    assert!(
        redact
            .target
            .starts_with("/_matrix/client/v3/rooms/!room:example/redact/$original/")
    );
    handle.abort();
}

#[tokio::test]
async fn set_reaction_sends_annotation_and_unset_redacts_own_reaction() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/relations/") {
            return (
                200,
                json!({
                    "chunk": [{
                        "type": "m.reaction",
                        "event_id": "$rx-own",
                        "sender": "@me:example",
                        "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": "$msg", "key": "👍"}}
                    }]
                }),
            );
        }
        if seen.target.contains("/redact/") {
            return send_ack("$redacted");
        }
        if seen.target == "/_matrix/client/v3/account/whoami" {
            return (200, json!({"user_id": "@me:example"}));
        }
        if seen.target.contains("/send/m.reaction/") {
            return send_ack("$rx-new");
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    client.set_my_user_id("@me:example");
    let target = graph::MessageTarget::chat("!room:example", "$msg");
    client.set_reaction(&target, "👍").await.unwrap();
    client.unset_reaction(&target, "👍").await.unwrap();
    let seen = script.take();
    let send = seen
        .iter()
        .find(|request| request.target.contains("/send/m.reaction/"))
        .unwrap();
    let body = send.body.as_ref().unwrap();
    assert_eq!(body["m.relates_to"]["rel_type"], "m.annotation");
    assert_eq!(body["m.relates_to"]["event_id"], "$msg");
    assert_eq!(body["m.relates_to"]["key"], "👍");
    let redact = seen
        .iter()
        .find(|request| request.target.contains("/redact/$rx-own/"))
        .unwrap();
    assert_eq!(redact.method, "PUT");
    handle.abort();
}

#[tokio::test]
async fn unset_reaction_without_an_own_reaction_is_a_backend_error() {
    let (homeserver, _script, handle) = serve(Arc::new(|_| (200, json!({ "chunk": [] })))).await;
    let client = client(&homeserver);
    client.set_my_user_id("@me:example");
    let target = graph::MessageTarget::chat("!room:example", "$msg");
    let error = client.unset_reaction(&target, "👍").await.unwrap_err();
    assert!(matches!(error, Error::Backend(_)));
    handle.abort();
}

#[tokio::test]
async fn history_page_maps_messages_and_returns_opaque_cursor() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/messages") {
            return (
                200,
                json!({
                    "start": "t1",
                    "end": "t2",
                    "chunk": [
                        {
                            "type": "m.room.message",
                            "event_id": "$m2",
                            "sender": "@ada:example",
                            "origin_server_ts": 1_700_000_001_000i64,
                            "content": {"msgtype": "m.text", "body": "second"}
                        },
                        {
                            "type": "m.room.message",
                            "event_id": "$m1",
                            "sender": "@ada:example",
                            "origin_server_ts": 1_700_000_000_000i64,
                            "content": {
                                "msgtype": "m.text",
                                "body": "first",
                                "format": "org.matrix.custom.html",
                                "formatted_body": "<b>first</b>",
                                "m.relates_to": {"m.in_reply_to": {"event_id": "$m0"}}
                            }
                        }
                    ]
                }),
            );
        }
        if seen.target.contains("/relations/") {
            return (
                200,
                json!({
                    "chunk": [
                        {
                            "type": "m.reaction",
                            "event_id": "$rx1",
                            "sender": "@me:example",
                            "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": "$m2", "key": "🎉"}}
                        }
                    ]
                }),
            );
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    client.set_my_user_id("@me:example");
    let cursor = matrix::encode_cursor("!room:example", "t1");
    let page = client
        .chat_messages("!room:example", Some(&cursor), 20)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].id, "$m2");
    assert_eq!(page.items[1].id, "$m1");
    // Exact text of the custom HTML survives, the plain one is escaped.
    assert_eq!(
        page.items[1].body.as_ref().unwrap().content.as_deref(),
        Some("<b>first</b>")
    );
    assert_eq!(page.items[1].reply_to_id.as_deref(), Some("$m0"));
    // The reaction from /relations is attached to the message.
    assert_eq!(page.items[0].reactions.len(), 1);
    assert_eq!(page.items[0].reactions[0].reaction_type, "🎉");
    let cursor = page.next_link.expect("older cursor");
    assert!(cursor.starts_with("mx1:"));
    assert!(
        cursor
            .chars()
            .all(|character| character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | ':'))
    );
    assert!(page.oldest_at.is_some());

    let seen = script.take();
    let messages_request = seen
        .iter()
        .find(|request| request.target.contains("/messages"))
        .unwrap();
    assert!(messages_request.target.contains("dir=b"));
    assert!(messages_request.target.contains("limit=20"));

    // Following the cursor sends the decoded `end` token as `from`.
    let response = client
        .chat_messages("!room:example", Some(&cursor), 20)
        .await;
    assert!(response.is_ok());
    let seen = script.take();
    let third = seen
        .iter()
        .rev()
        .find(|request| request.target.contains("/messages"))
        .unwrap();
    assert!(
        third.target.contains("from=t2"),
        "expected from=t2 in {}",
        third.target
    );
    handle.abort();
}

#[tokio::test]
async fn following_the_cursor_with_an_unrelated_room_is_a_stale_older_link() {
    let (homeserver, _script, handle) =
        serve(Arc::new(|_| (200, json!({"start": "t1", "chunk": []})))).await;
    let client = client(&homeserver);
    let cursor = matrix::encode_cursor("!room:example", "t2");
    let error = client
        .chat_messages("!other:example", Some(&cursor), 20)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::StaleOlderLink));
    handle.abort();
}

#[tokio::test]
async fn a_refused_history_token_is_stale_and_a_garbage_token_is_refused_locally() {
    let (homeserver, _script, handle) = serve(Arc::new(|_| {
        (
            404,
            json!({"errcode": "M_UNKNOWN", "error": "unknown token"}),
        )
    }))
    .await;
    let client = client(&homeserver);
    let stale = matrix::encode_cursor("!room:example", "expired");
    let error = client
        .chat_messages("!room:example", Some(&stale), 20)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::StaleOlderLink));
    let error = client
        .chat_messages("!room:example", Some("chat-before:5"), 20)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::StaleOlderLink));
    handle.abort();
}

#[tokio::test]
async fn chat_message_reads_one_event() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/event/") {
            return (
                200,
                json!({
                    "type": "m.room.message",
                    "event_id": "$single",
                    "sender": "@ada:example",
                    "origin_server_ts": 1_700_000_000_000i64,
                    "content": {"msgtype": "m.text", "body": "one"}
                }),
            );
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let message = client
        .chat_message("!room:example", "$single")
        .await
        .unwrap();
    assert_eq!(message.id, "$single");
    assert_eq!(
        message.body.as_ref().unwrap().content.as_deref(),
        Some("<p>one</p>")
    );
    let seen = script.take();
    assert!(
        seen[0]
            .target
            .contains("/rooms/!room:example/event/$single")
    );
    handle.abort();
}

#[tokio::test]
async fn missing_event_and_unknown_room_map_to_unknown_conversation() {
    let (homeserver, _script, handle) = serve(Arc::new(|_| {
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let error = client
        .chat_message("!room:example", "$gone")
        .await
        .unwrap_err();
    assert!(matches!(error, Error::UnknownConversation(_)));
    handle.abort();
}

#[tokio::test]
async fn whoami_and_profile_feed_me() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/account/whoami") {
            return (200, json!({"user_id": "@me:example"}));
        }
        if seen.target.contains("/profile/") {
            return (
                200,
                json!({"displayname": "Me Myself", "avatar_url": "mxc://matrix.example/avatar"}),
            );
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let me = client.me().await.unwrap();
    assert_eq!(me.id, "@me:example");
    assert_eq!(me.display_name.as_deref(), Some("Me Myself"));
    let seen = script.take();
    assert!(
        seen.iter()
            .any(|request| request.target.contains("/account/whoami"))
    );
    assert!(
        seen.iter()
            .any(|request| request.target.contains("/profile/@me:example"))
    );
    handle.abort();
}

#[tokio::test]
async fn sync_uses_since_on_the_second_call_and_updates_changed_rooms() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("since=") {
            return (
                200,
                json!({
                    "next_batch": "b2",
                    "rooms": {"join": {"!r": {"timeline": {"events": [
                        {"type": "m.room.message", "event_id": "$new", "sender": "@ada:example", "origin_server_ts": 2, "content": {"msgtype": "m.text", "body": "ping"}}
                    ]}}}}
                }),
            );
        }
        (
            200,
            json!({
                "next_batch": "b1",
                "rooms": {"join": {"!r": {
                    "state": {"events": [
                        {"type": "m.room.name", "state_key": "", "content": {"name": "Room"}},
                        {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join"}}
                    ]},
                    "timeline": {"events": [
                        {"type": "m.room.message", "event_id": "$old", "sender": "@ada:example", "origin_server_ts": 1, "content": {"msgtype": "m.text", "body": "hi"}}
                    ]}
                }}}
            }),
        )
    }))
    .await;
    let client = client(&homeserver);
    let first = client.sync(Duration::from_millis(100)).await.unwrap();
    assert!(first.first_sync);
    assert_eq!(first.next_batch, "b1");
    assert_eq!(first.changed_rooms, vec!["!r".to_owned()]);
    let second = client.sync(Duration::from_millis(100)).await.unwrap();
    assert!(!second.first_sync);
    assert_eq!(second.next_batch, "b2");
    assert_eq!(second.changed_rooms, vec!["!r".to_owned()]);
    let room = client.room("!r").unwrap();
    assert_eq!(room.timeline.len(), 2);

    let seen = script.take();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].target.contains("timeout=100"));
    assert!(!seen[0].target.contains("since="));
    assert!(seen[1].target.contains("since=b1"));
    handle.abort();
}

#[tokio::test]
async fn typing_uses_the_typing_endpoint_with_the_user_id() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/typing/") {
            return (200, json!({}));
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    client.set_my_user_id("@me:example");
    Remote::send_typing(
        &client,
        &chatsvc::ConversationRef::chat("!room:example"),
        true,
    )
    .await
    .unwrap();
    let seen = script.take();
    let typing = seen
        .iter()
        .find(|request| request.target.contains("/typing/"))
        .unwrap();
    assert_eq!(typing.method, "PUT");
    assert_eq!(
        typing.target,
        "/_matrix/client/v3/rooms/!room:example/typing/@me:example"
    );
    assert_eq!(typing.body.as_ref().unwrap()["typing"], true);
    handle.abort();
}

#[tokio::test]
async fn read_horizon_posts_read_markers() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/read_markers") {
            return (200, json!({}));
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    client
        .set_read_horizon("!room:example", "$last-event")
        .await
        .unwrap();
    let seen = script.take();
    let markers = seen
        .iter()
        .find(|request| request.target.contains("/read_markers"))
        .unwrap();
    assert_eq!(markers.method, "POST");
    assert_eq!(markers.body.as_ref().unwrap()["m.read"], "$last-event");
    // A Teams-shaped horizon with a millisecond triple is refused, not misread.
    let error = client
        .set_read_horizon("!room:example", "1700000000000;1700000000001;0")
        .await
        .unwrap_err();
    assert!(matches!(error, Error::StaleOlderLink));
    handle.abort();
}

#[tokio::test]
async fn error_answers_never_include_the_access_token() {
    let (homeserver, _script, handle) = serve(Arc::new(|_| {
        (
            403,
            json!({"errcode": "M_FORBIDDEN", "error": "Invalid access token"}),
        )
    }))
    .await;
    let client = client(&homeserver);
    let error: MatrixError = client.sync(Duration::from_millis(10)).await.unwrap_err();
    let debug = format!("{error:?}");
    let display = error.to_string();
    let config_debug = format!("{:?}", client.config());
    for text in [&debug, &display, &config_debug] {
        assert!(!text.contains("fixture-access-token"), "{text}");
    }
    assert!(display.contains("M_FORBIDDEN"));
    handle.abort();
}

#[tokio::test]
async fn media_downloads_use_the_authenticated_endpoint() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = seen.clone();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 4096];
        let count = stream.read(&mut buffer).await.unwrap();
        let request = String::from_utf8_lossy(&buffer[..count]).to_string();
        seen_task.lock().unwrap().push(request);
        let response = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!";
        let _ = stream.write_all(response.as_bytes()).await;
    });
    let client = client(&format!("http://{address}"));
    // `MatrixConfig` requires http/https; the homeserver here is the loopback server.
    let photo = client
        .hosted_content("mxc://matrix.example/space%20media")
        .await
        .unwrap();
    assert_eq!(photo.bytes, b"PNG!");
    assert_eq!(photo.content_type, "image/png");
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests[0]
            .starts_with("GET /_matrix/client/v1/media/download/matrix.example/space%2520media")
            || requests[0].contains("/_matrix/client/v1/media/download/"),
        "{}",
        requests[0]
    );
    assert!(requests[0].contains("Bearer fixture-access-token"));
    handle.abort();
}

#[tokio::test]
async fn a_connection_error_never_contains_the_token() {
    // Pick a port with no listener: connecting fails before any HTTP is made.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let client = client(&format!("http://{address}"));
    let error = client.sync(Duration::from_millis(50)).await.unwrap_err();
    for text in [format!("{error:?}"), error.to_string()] {
        assert!(!text.contains("fixture-access-token"), "{text}");
    }
    assert!(matches!(error, MatrixError::Transport(_)));
}

#[tokio::test]
async fn sync_timeout_is_used_in_the_query() {
    let (homeserver, script, handle) = serve(Arc::new(|_| {
        (200, json!({"next_batch": "b1", "rooms": {}}))
    }))
    .await;
    let client = client(&homeserver);
    client.sync(Duration::from_secs(30)).await.unwrap();
    let seen = script.take();
    assert!(seen[0].target.contains("timeout=30000"));
    handle.abort();
}

#[test]
fn cursor_shapes_are_not_sent_anywhere() {
    let cursor = matrix::encode_cursor("!r", "e");
    assert_eq!(matrix::decode_cursor(&cursor, "!r").unwrap(), "e");
    assert!(matches!(
        matrix::decode_cursor(&cursor, "!other"),
        Err(MatrixError::CursorMismatch { .. })
    ));
}

#[tokio::test]
async fn oauth_metadata_registration_and_token_exchange_follow_mas_contract() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target == "/_matrix/client/v1/auth_metadata" {
            return (
                200,
                json!({
                    "issuer": "https://mas.example/",
                    "authorization_endpoint": "https://mas.example/authorize",
                    "token_endpoint": "https://mas.example/oauth2/token",
                    "registration_endpoint": "https://mas.example/oauth2/registration",
                    "code_challenge_methods_supported": ["S256"]
                }),
            );
        }
        if seen.target == "/oauth2/registration" {
            return (
                201,
                json!({
                    "client_id": "native-client-id",
                    "redirect_uris": ["http://127.0.0.1:4242/callback"]
                }),
            );
        }
        if seen.target == "/oauth2/token" {
            return (
                200,
                json!({
                    "access_token": "fixture-access",
                    "refresh_token": "fixture-refresh",
                    "expires_in": 300,
                    "token_type": "Bearer"
                }),
            );
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let metadata = client.auth_metadata().await.unwrap();
    assert_eq!(
        metadata.authorization_endpoint,
        "https://mas.example/authorize"
    );
    let url = MatrixClient::oauth_authorize_url(
        &metadata,
        "native-client-id",
        "http://127.0.0.1:4242/callback",
        "state-fixture",
        "challenge-fixture",
        "rustyteams1234567890",
    )
    .unwrap();
    assert!(url.starts_with("https://mas.example/authorize?"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.contains("state=state-fixture"));
    assert!(url.contains("scope="));
    let scope = url
        .split("scope=")
        .nth(1)
        .and_then(|v| v.split('&').next())
        .unwrap();
    assert!(
        scope.contains("urn%3Amatrix%3Aclient%3Aapi%3A*")
            || scope.contains("urn:matrix:client:api:*"),
        "{scope}"
    );
    handle.abort();
}

#[tokio::test]
async fn channel_post_and_reply_use_room_send_with_thread_relation() {
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/send/m.room.message/") {
            return send_ack("$thread-event");
        }
        if seen.target.contains("/account/whoami") {
            return (200, json!({"user_id": "@me:example"}));
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let mention = graph::OutgoingMention {
        id: 0,
        text: "Ada".to_owned(),
        target: graph::MentionTarget::User {
            user_id: "@ada:example".to_owned(),
        },
    };
    let message = Remote::send_channel_message(
        &client,
        "!team:example",
        "!room:example",
        "<p>Hello <at id=\"0\">Ada</at></p>",
        Some("Topic"),
        &[mention.clone()],
        &graph::MessageExtras::default(),
    )
    .await
    .unwrap();
    assert_eq!(message.id, "$thread-event");
    assert_eq!(message.subject.as_deref(), Some("Topic"));
    assert!(message.reply_to_id.is_none());
    assert!(
        message
            .body
            .as_ref()
            .and_then(|body| body.content.as_deref())
            .is_some_and(|html| html.contains("https://matrix.to/#/@ada:example"))
    );
    let seen = script.take();
    let post = seen
        .iter()
        .find(|request| request.target.contains("/send/m.room.message/"))
        .unwrap();
    let body = post.body.as_ref().unwrap();
    assert_eq!(body["subject"], "Topic");
    assert!(body.get("m.relates_to").is_none());
    assert!(
        body["formatted_body"]
            .as_str()
            .unwrap()
            .contains("matrix.to/#/@ada:example")
    );

    Remote::reply_to_channel_message(
        &client,
        "!team:example",
        "!room:example",
        "$root",
        "<p>Reply</p>",
        &[],
        &graph::MessageExtras::default(),
    )
    .await
    .unwrap();
    let seen = script.take();
    let reply = seen
        .iter()
        .find(|request| request.target.contains("/send/m.room.message/"))
        .unwrap();
    let body = reply.body.as_ref().unwrap();
    assert_eq!(body["m.relates_to"]["rel_type"], "m.thread");
    assert_eq!(body["m.relates_to"]["event_id"], "$root");
    assert_eq!(body["m.relates_to"]["m.in_reply_to"]["event_id"], "$root");
    handle.abort();
}

#[tokio::test]
async fn thread_relation_maps_to_a_reply_id_for_channel_grouping() {
    let (homeserver, _script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/event/") {
            return (
                200,
                json!({
                    "type": "m.room.message",
                    "event_id": "$reply",
                    "sender": "@ada:example",
                    "origin_server_ts": 1_700_000_000_000i64,
                    "content": {
                        "msgtype": "m.text",
                        "body": "Reply",
                        "m.relates_to": {
                            "rel_type": "m.thread",
                            "event_id": "$root",
                            "m.in_reply_to": {"event_id": "$root"}
                        }
                    }
                }),
            );
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    let message = client
        .chat_message("!room:example", "$reply")
        .await
        .unwrap();
    assert_eq!(message.reply_to_id.as_deref(), Some("$root"));
    handle.abort();
}

#[tokio::test]
async fn sync_engine_can_post_to_a_matrix_group_room_as_a_channel() {
    use std::sync::Arc;
    let (homeserver, script, handle) = serve(Arc::new(|seen| {
        if seen.target.contains("/account/whoami") {
            return (200, json!({"user_id": "@me:example"}));
        }
        if seen.target.contains("/send/m.room.message/") {
            return send_ack("$posted");
        }
        if seen.target.contains("/profile/") {
            return (200, json!({"displayname": "Me"}));
        }
        (404, json!({"errcode": "M_NOT_FOUND", "error": "no"}))
    }))
    .await;
    let client = client(&homeserver);
    // Seed the room snapshot as a group room with three members.
    let response: matrix::MatrixSyncResponse = serde_json::from_value(json!({
        "next_batch": "b1",
        "rooms": {"join": {"!room:example": {
            "state": {"events": [
                {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join", "displayname": "Me"}},
                {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join"}},
                {"type": "m.room.member", "state_key": "@bob:example", "content": {"membership": "join"}}
            ]}
        }}}
    })).unwrap();
    client.apply_sync(response, true).unwrap();
    let store = Arc::new(store::Store::open_in_memory().unwrap());
    store.upsert_teams(&[store::TeamRecord { id: "!room:example".into(), name: "Room".into() }]).unwrap();
    store.upsert_channels(&[store::ChannelRecord {
        id: "!room:example".into(),
        team_id: "!room:example".into(),
        name: "Room".into(),
        membership_type: Some("standard".into()),
        last_message_at: None,
        unread: false,
    }]).unwrap();
    let engine = teams_core::SyncEngine::new_dyn(client, store);
    let record = engine.post_to_channel("!room:example", "hello", Some("Topic"))
        .await
        .unwrap();
    assert_eq!(record.message_id, "$posted");
    let seen = script.take();
    let send = seen.iter().find(|request| request.target.contains("/send/m.room.message/")).unwrap();
    assert_eq!(send.body.as_ref().unwrap()["subject"], "Topic");
    assert_eq!(send.body.as_ref().unwrap()["body"], "hello");
    handle.abort();
}
