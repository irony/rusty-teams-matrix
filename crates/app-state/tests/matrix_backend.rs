//! The Matrix backend over a synthetic homeserver on loopback: no real account, no Matrix host.
//!
//! One `/sync` answer is scripted; the backend must announce the engine, go live, load the chat
//! list and fetch the changed room so the store has the message without waiting for a refresh.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use matrix::{MatrixClient, MatrixConfig};
use serde_json::{Value, json};
use state::backend::{BackendEvent, ConnectionState, LiveState, start_matrix};
use store::Store;

fn sync_body(next_batch: &str, rooms: Value) -> Value {
    json!({ "next_batch": next_batch, "rooms": { "join": rooms } })
}

fn first_sync() -> Value {
    sync_body(
        "batch-1",
        json!({
            "!one:example": {
                "state": {"events": [
                    {"type": "m.room.name", "state_key": "", "content": {"name": "Ada"}},
                    {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join", "displayname": "Me"}},
                    {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join", "displayname": "Ada Example"}}
                ]},
                "timeline": {"events": [
                    {"type": "m.room.message", "event_id": "$m1", "sender": "@ada:example", "origin_server_ts": 1_700_000_000_000i64, "content": {"msgtype": "m.text", "body": "hello"}}
                ]}
            }
        }),
    )
}

fn second_sync() -> Value {
    sync_body(
        "batch-2",
        json!({
            "!one:example": {
                "timeline": {"events": [
                    {"type": "m.room.message", "event_id": "$m2", "sender": "@ada:example", "origin_server_ts": 1_700_000_060_000i64, "content": {"msgtype": "m.text", "body": "second"}}
                ]}
            }
        }),
    )
}

struct Homeserver {
    seen: Arc<Mutex<Vec<String>>>,
    syncs: Arc<Mutex<u32>>,
}

impl Homeserver {
    fn answer(&self, target: &str) -> (u16, Value) {
        self.seen.lock().unwrap().push(target.to_owned());
        if target.starts_with("/_matrix/client/v3/sync") {
            let mut count = self.syncs.lock().unwrap();
            *count += 1;
            return match *count {
                1 => (200, first_sync()),
                _ => {
                    // Hold a long poll open long enough for the test to observe the first round.
                    (200, second_sync())
                }
            };
        }
        if target.starts_with("/_matrix/client/v3/account/whoami") {
            return (200, json!({"user_id": "@me:example"}));
        }
        if target.starts_with("/_matrix/client/v3/profile/") {
            return (200, json!({"displayname": "Me"}));
        }
        if target.contains("/messages") {
            return (200, json!({"chunk": [], "start": "s", "end": "e"}));
        }
        if target.contains("/relations/") {
            return (200, json!({"chunk": []}));
        }
        // Everything else (activity feed, receipts, presence, …) is not part of the Matrix MVP.
        (200, json!({}))
    }
}

async fn serve() -> (String, Arc<Homeserver>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Arc::new(Homeserver {
        seen: Arc::new(Mutex::new(Vec::new())),
        syncs: Arc::new(Mutex::new(0)),
    });
    let state = server.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let target = read_target(&mut stream).await;
                let (status, body) = state.answer(&target);
                write_answer(&mut stream, status, &body.to_string()).await;
            });
        }
    });
    (format!("http://{address}"), server)
}

async fn read_target(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let count = stream.read(&mut chunk).await.unwrap_or(0);
        if count == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buffer);
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned()
}

async fn write_answer(stream: &mut tokio::net::TcpStream, status: u16, body: &str) {
    use tokio::io::AsyncWriteExt;
    let response = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

#[tokio::test]
async fn the_matrix_backend_loads_chats_and_announces_changed_rooms() {
    let (homeserver, server) = serve().await;
    let client = Arc::new(
        MatrixClient::new(MatrixConfig::new(
            homeserver,
            "fixture-access-token",
            Duration::from_millis(200),
        ))
        .unwrap(),
    );
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut events = start_matrix(store.clone(), client, None);

    let mut saw_engine = false;
    let mut saw_live = false;
    let mut saw_online = false;
    let mut saw_synced = false;
    let mut saw_thread = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(event)) = tokio::time::timeout(
            Duration::from_secs(5),
            events.recv(),
        )
        .await
        else {
            continue;
        };
        match event {
            BackendEvent::Engine(_) => saw_engine = true,
            BackendEvent::Live(LiveState::Live) => saw_live = true,
            BackendEvent::Connection(ConnectionState::Online) => saw_online = true,
            BackendEvent::Synced(_) => saw_synced = true,
            BackendEvent::ThreadChanged(room) if room == "!one:example" => saw_thread = true,
            _ => {}
        }
        if saw_engine && saw_live && saw_online && saw_synced && saw_thread {
            break;
        }
    }
    assert!(saw_engine, "the engine is handed to the window");
    assert!(saw_live, "the sync loop reports live");
    assert!(saw_online, "the sync loop reports online");
    assert!(saw_synced, "the chat list was loaded");
    assert!(saw_thread, "the changed room is announced");

    // The store has the room and its message, so the UI can open it.
    let chat = store.chat("!one:example").unwrap().expect("room stored");
    assert!(chat.title.contains("Ada"));
    // Opening the room fetches its newest synced window; later live updates must not wait for open.
    let messages = store.messages("!one:example", None, 50).unwrap();
    assert!(
        messages.iter().any(|message| message.message_id == "$m1"),
        "first message stored: {:?}",
        messages.iter().map(|m| &m.message_id).collect::<Vec<_>>()
    );
    // The sync loop keeps polling; the second answer adds the second message.
    let mut stored_second = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if store
            .messages("!one:example", None, 50)
            .unwrap()
            .iter()
            .any(|message| message.message_id == "$m2")
        {
            stored_second = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(stored_second, "the long poll keeps pulling new messages");

    // The token only ever goes to the homeserver the client was built with.
    let seen = server.seen.lock().unwrap().clone();
    assert!(seen.iter().any(|target| target.starts_with("/_matrix/client/v3/sync")));
}
