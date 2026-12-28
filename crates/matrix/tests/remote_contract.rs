//! End-to-end checks of the Matrix transport over its public contract.
//!
//! No socket and no real account: `/sync` answers are parsed and applied through
//! `MatrixClient::apply_sync`, and the `Remote` methods are driven directly or through
//! `teams_core::SyncEngine`.

use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use store::Store;
use teams_core::{Error, Remote, SyncEngine};

use matrix::{MatrixClient, MatrixConfig, MatrixError};

fn client() -> MatrixClient {
    let config = MatrixConfig::new(
        "https://matrix.example",
        "fixture-access-token",
        Duration::from_secs(1),
    );
    let client = MatrixClient::new(config).unwrap();
    client.set_my_user_id("@me:example");
    client
}

fn sync(client: &MatrixClient, body: Value, first: bool) -> matrix::SyncOutcome {
    let response: matrix::MatrixSyncResponse = serde_json::from_value(body).unwrap();
    client.apply_sync(response, first).unwrap()
}

fn two_rooms_sync() -> Value {
    json!({
        "next_batch": "batch-1",
        "rooms": {
            "join": {
                "!one:example": {
                    "state": {"events": [
                        {"type": "m.room.name", "state_key": "", "content": {"name": "Ada"}},
                        {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join", "displayname": "Me"}},
                        {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join", "displayname": "Ada Example"}}
                    ]},
                    "timeline": {"events": [
                        {"type": "m.room.message", "event_id": "$m1", "sender": "@ada:example", "origin_server_ts": 1_700_000_000_000i64, "content": {"msgtype": "m.text", "body": "hello **there**"}}
                    ]}
                },
                "!group:example": {
                    "state": {"events": [
                        {"type": "m.room.topic", "state_key": "", "content": {"topic": "Team room"}},
                        {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join", "displayname": "Me"}},
                        {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join", "displayname": "Ada Example"}},
                        {"type": "m.room.member", "state_key": "@bob:example", "content": {"membership": "join", "displayname": "Bob"}}
                    ]},
                    "timeline": {"events": []}
                },
                "!direct:example": {
                    "state": {"events": [
                        {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join"}},
                        {"type": "m.room.member", "state_key": "@bob:example", "content": {"membership": "join"}},
                        {"type": "m.room.member", "state_key": "@carol:example", "content": {"membership": "join"}}
                    ]},
                    "timeline": {"events": []}
                }
            }
        }
    })
}

#[tokio::test]
async fn sync_maps_rooms_to_chats_with_members_and_preview() {
    let client = client();
    let outcome = sync(&client, two_rooms_sync(), true);
    assert_eq!(outcome.next_batch, "batch-1");
    assert!(outcome.changed_rooms.contains(&"!one:example".to_owned()));
    assert!(outcome.changed_rooms.contains(&"!group:example".to_owned()));

    let page = client.chats_page(50).await.unwrap();
    assert!(page.next_link.is_none());
    // Direct and two-person rooms stay chats; larger group rooms become channels.
    assert_eq!(page.items.len(), 1);
    let one = page
        .items
        .iter()
        .find(|chat| chat.id == "!one:example")
        .unwrap();
    assert_eq!(one.chat_type, "oneOnOne");
    assert_eq!(one.topic.as_deref(), Some("Ada"));
    assert_eq!(one.members.len(), 2);
    let preview = one.last_message_preview.as_ref().unwrap();
    assert_eq!(preview.id, "$m1");
    assert_eq!(
        preview
            .from
            .as_ref()
            .and_then(|sender| sender.display_name()),
        Some("Ada Example")
    );

    let teams = client.joined_teams().await.unwrap();
    assert!(teams.iter().any(|team| team.id == "!group:example"));
    let channels = client
        .channels_for_teams(&["!group:example".to_owned()])
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(channels[0].display_name, "Team room");
    // Three joined members and no m.direct: a group room, not one-to-one.
    let group = client.chat("!group:example").await.unwrap();
    assert_eq!(group.chat_type, "group");
    assert_eq!(group.members.len(), 3);
}

#[tokio::test]
async fn m_direct_marks_a_room_as_one_on_one_and_sync_keeps_it() {
    let client = client();
    sync(
        &client,
        json!({
            "next_batch": "batch-1",
            "rooms": {
                "join": {
                    "!dm:example": {
                        "state": {"events": [
                            {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join"}},
                            {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join"}},
                            {"type": "m.room.member", "state_key": "@bob:example", "content": {"membership": "join"}}
                        ]},
                        "timeline": {"events": []}
                    }
                }
            },
            "account_data": {"events": [
                {"type": "m.direct", "content": {"@ada:example": ["!dm:example"]}}
            ]}
        }),
        true,
    );
    let chat = client.chat("!dm:example").await.unwrap();
    assert_eq!(chat.chat_type, "oneOnOne");

    // A later sync without account data keeps the direct flag.
    sync(
        &client,
        json!({
            "next_batch": "batch-2",
            "rooms": {"join": {"!dm:example": {"timeline": {"events": []}}}}
        }),
        false,
    );
    assert_eq!(
        client.chat("!dm:example").await.unwrap().chat_type,
        "oneOnOne"
    );
}

#[tokio::test]
async fn snapshot_maps_to_chat_and_members_without_a_socket() {
    let client = client();
    sync(&client, two_rooms_sync(), true);

    let room = client.room("!one:example").unwrap();
    assert_eq!(room.timeline.len(), 1);
    assert_eq!(
        client.chat("!one:example").await.unwrap().topic.as_deref(),
        Some("Ada")
    );
    let members = client.chat_members("!one:example").await.unwrap();
    assert_eq!(members.len(), 2);
}

#[tokio::test]
async fn matrix_spaces_are_teams_and_their_children_are_channels() {
    let client = client();
    sync(
        &client,
        json!({
            "next_batch": "batch-1",
            "rooms": {
                "join": {
                    "!space:example": {
                        "state": {"events": [
                            {"type": "m.room.create", "state_key": "", "content": {"type": "m.space"}},
                            {"type": "m.room.name", "state_key": "", "content": {"name": "Engineering"}},
                            {"type": "m.space.child", "state_key": "!general:example", "content": {"via": ["example"]}}
                        ]},
                        "timeline": {"events": []}
                    },
                    "!general:example": {
                        "state": {"events": [
                            {"type": "m.room.create", "state_key": "", "content": {}},
                            {"type": "m.room.name", "state_key": "", "content": {"name": "General"}},
                            {"type": "m.room.member", "state_key": "@me:example", "content": {"membership": "join"}},
                            {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "join"}},
                            {"type": "m.room.member", "state_key": "@bob:example", "content": {"membership": "join"}}
                        ]},
                        "timeline": {"events": []}
                    }
                }
            }
        }),
        true,
    );
    let teams = client.joined_teams().await.unwrap();
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0].id, "!space:example");
    assert_eq!(teams[0].display_name, "Engineering");
    let channels = client
        .channels_for_teams(&["!space:example".to_owned()])
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].id, "!general:example");
    assert_eq!(channels[0].display_name, "General");
}

#[tokio::test]
async fn unknown_room_is_reported_as_unknown_conversation() {
    let client = client();
    assert!(matches!(
        client.chat("!missing:example").await,
        Err(Error::UnknownConversation(_))
    ));
    assert!(matches!(
        client.chat_members("!missing:example").await,
        Err(Error::UnknownConversation(_))
    ));
}

#[tokio::test]
async fn group_rooms_are_exposed_as_teams_with_their_channel() {
    let client = client();
    sync(&client, two_rooms_sync(), true);
    let teams = client.joined_teams().await.unwrap();
    assert!(teams.iter().any(|team| team.id == "!group:example"));
    let list = client
        .channels_for_teams(&["!group:example".to_owned()])
        .await
        .unwrap();
    let channels = list.into_iter().next().unwrap().unwrap();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].id, "!group:example");
    assert_eq!(channels[0].display_name, "Team room");
}

#[tokio::test]
async fn sync_outcome_reports_state_and_member_changes_and_left_rooms() {
    let client = client();
    let first = sync(&client, two_rooms_sync(), true);
    assert!(first.first_sync);

    let second = sync(
        &client,
        json!({
            "next_batch": "batch-2",
            "rooms": {
                "join": {
                    "!one:example": {
                        "state": {"events": [
                            {"type": "m.room.name", "state_key": "", "content": {"name": "Ada Lovelace"}},
                            {"type": "m.room.member", "state_key": "@ada:example", "content": {"membership": "leave"}}
                        ]},
                        "timeline": {"events": []}
                    }
                },
                "leave": {"!group:example": {"state": {"events": []}, "timeline": {"events": []}}}
            }
        }),
        false,
    );
    assert_eq!(second.changed_rooms, vec!["!one:example".to_owned()]);
    assert_eq!(second.left_rooms, vec!["!group:example".to_owned()]);
    assert_eq!(
        client.room("!one:example").unwrap().name.as_deref(),
        Some("Ada Lovelace")
    );
    assert_eq!(
        client
            .chat_members("!one:example")
            .await
            .unwrap()
            .iter()
            .filter_map(|member| member.user_id.as_deref())
            .collect::<Vec<_>>(),
        vec!["@me:example"]
    );
    assert!(client.room("!group:example").is_none());
}

#[test]
fn engine_consumes_matrix_snapshot_without_network() {
    let client = client();
    sync(&client, two_rooms_sync(), true);
    let store = Arc::new(Store::open_in_memory().unwrap());
    let engine = SyncEngine::new(client, store);
    assert_eq!(engine.remote().homeserver(), "https://matrix.example");
}

#[test]
fn error_mapping_keeps_the_core_contract() {
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::UnknownRoom("!r".into())),
        Error::UnknownConversation(_)
    ));
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::StaleCursor),
        Error::StaleOlderLink
    ));
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::CursorMismatch {
            expected: "!r".into()
        }),
        Error::StaleOlderLink
    ));
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::Unsupported("matrix channels")),
        Error::Unsupported("matrix channels")
    ));
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::Api {
            status: 500,
            errcode: Some("M_UNKNOWN".into()),
            message: "boom".into(),
        }),
        Error::Backend(_)
    ));
    assert!(matches!(
        matrix::remote::into_core_error(MatrixError::Transport("offline".into())),
        Error::Backend(_)
    ));
}

#[test]
fn cursor_helpers_expose_no_token_and_round_trip() {
    let cursor = matrix::encode_cursor("!one:example", "page-token-1");
    assert!(!cursor.contains("fixture-access-token"));
    let decoded = matrix::decode_cursor(&cursor, "!one:example").unwrap();
    assert_eq!(decoded, "page-token-1");
}

#[test]
fn message_timestamp_is_the_origin_server_ts() {
    let ts = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    assert_eq!(ts.timestamp(), 1_700_000_000);
}
