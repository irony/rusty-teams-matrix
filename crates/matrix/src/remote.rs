//! `teams_core::Remote` over the Matrix client.
//!
//! Every joined Matrix room is a chat. Rooms named in `m.direct` or that have exactly
//! two joined members are one-to-one chats, the rest are groups. The room timeline the
//! last `/sync` produced is the chat's newest messages; older pages come from
//! `/rooms/{roomId}/messages` behind opaque cursors.

use async_trait::async_trait;
use base64::Engine as _;
use chatsvc::ConversationRef;
use chrono::{DateTime, Utc};
use graph::{
    Attachment, Body, Chat, ChatViewpoint, Identity, Member, Message, MessageExtras, MessageTarget,
    OutgoingMention, Photo, Reaction, Sender, User,
};
use serde_json::{Value, json};
use teams_core::{ChatsPage, Error, Remote, RemotePage, Result};

use crate::client::{MatrixClient, UserDirectoryResult};
use crate::error::MatrixError;
use crate::mapping::{
    PolledMessage, PolledReaction, decode_cursor, encode_cursor, escape_html, html_to_plain,
    message_html, poll_messages, poll_messages_with,
};
use crate::media::download_url_for_mxc;
use crate::model::{MatrixMember, MatrixMessageType, MatrixRoomSnapshot, RoomEvent};

/// Maps a Matrix failure onto the core error contract the engine understands.
pub fn into_core_error(error: MatrixError) -> Error {
    match error {
        MatrixError::UnknownRoom(room_id) => Error::UnknownConversation(room_id),
        MatrixError::StaleCursor | MatrixError::CursorMismatch { .. } => Error::StaleOlderLink,
        MatrixError::Unsupported(feature) => Error::Unsupported(feature),
        MatrixError::Api {
            status: 403 | 404,
            errcode,
            ..
        } if errcode.as_deref() == Some("M_FORBIDDEN") => Error::Graph(graph::Error::NotAMember),
        MatrixError::Api {
            errcode, message, ..
        } => Error::Backend(match errcode {
            Some(errcode) => format!("matrix {errcode}: {message}"),
            None => format!("matrix: {message}"),
        }),
        MatrixError::Config(message)
        | MatrixError::Transport(message)
        | MatrixError::Decode(message) => Error::Backend(format!("matrix: {message}")),
        MatrixError::ReactionNotFound => {
            Error::Backend("matrix: no own matching reaction to remove".to_owned())
        }
    }
}

fn decode_cursor_room(cursor: &str) -> Result<String> {
    let encoded = cursor.strip_prefix("mx1:").ok_or(Error::StaleOlderLink)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| Error::StaleOlderLink)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error::StaleOlderLink)?;
    value
        .get("r")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(Error::StaleOlderLink)
}

fn core<T>(result: std::result::Result<T, MatrixError>) -> Result<T> {
    result.map_err(into_core_error)
}

impl MatrixClient {
    /// The Matrix user id of the signed-in account, loading it with `whoami` if the
    /// last sync did not already provide it.
    pub async fn ensure_my_user_id(&self) -> Result<String> {
        if let Some(user_id) = self.my_user_id() {
            return Ok(user_id);
        }
        let answer = core(self.whoami().await)?;
        if answer.user_id.is_empty() {
            return Err(Error::Backend(
                "matrix: whoami returned no user id".to_owned(),
            ));
        }
        self.set_my_user_id(answer.user_id.clone());
        Ok(answer.user_id)
    }

    /// The Graph `User` for the signed-in Matrix account.
    pub async fn me_user(&self) -> Result<User> {
        let user_id = self.ensure_my_user_id().await?;
        let profile = self.profile(&user_id).await.ok();
        Ok(User {
            id: user_id,
            display_name: profile
                .as_ref()
                .and_then(|profile| profile.displayname.clone()),
            mail: None,
            user_principal_name: None,
            job_title: None,
            department: None,
        })
    }

    fn require_room(&self, room_id: &str) -> Result<MatrixRoomSnapshot> {
        self.room(room_id)
            .ok_or_else(|| Error::UnknownConversation(room_id.to_owned()))
    }

    fn chat_from_snapshot(&self, snapshot: &MatrixRoomSnapshot) -> Chat {
        let members: Vec<Member> = snapshot
            .members
            .iter()
            .filter(|(_, member)| member.joined())
            .map(|(user_id, member)| member_from_state(user_id, member))
            .collect();
        let joined_count = snapshot
            .members
            .values()
            .filter(|member| member.joined())
            .count();
        // A room in `m.direct` is a direct chat even if more than two members are joined
        // (an invited third party, a stale account); two joined members without `m.direct`
        // are one-to-one too. Everything else is a group.
        let direct = snapshot.direct || self.is_direct_room(&snapshot.room_id);
        let chat_type = if direct || joined_count == 2 {
            "oneOnOne"
        } else {
            "group"
        };
        let last_message_preview = snapshot
            .timeline
            .iter()
            .rev()
            .find(|event| event.event_type == "m.room.message")
            .and_then(|event| self.message_from_event(snapshot, event));
        let last_updated = last_message_preview
            .as_ref()
            .and_then(|message| message.created_date_time)
            .or_else(|| snapshot.timeline.last().and_then(timestamp_of));
        let avatar_url = snapshot
            .avatar_mxc
            .as_deref()
            .map(|media| media_display_url(media, &self.homeserver()));
        // Teams names a chat by its topic; Matrix has a room name and a room topic. Use the
        // name, then the canonical alias, then the topic, so a room with only a description
        // still shows a title.
        let title = snapshot
            .name
            .clone()
            .or_else(|| snapshot.canonical_alias.clone())
            .or_else(|| snapshot.topic.clone());
        Chat {
            id: snapshot.room_id.clone(),
            topic: title,
            chat_type: chat_type.to_owned(),
            created_date_time: snapshot.timeline.first().and_then(timestamp_of),
            last_updated_date_time: last_updated,
            members,
            last_message_preview,
            viewpoint: Some(ChatViewpoint {
                last_message_read_date_time: None,
                is_hidden: None,
            }),
            online_meeting_info: None,
            picture_url: avatar_url.clone(),
            picture_known: snapshot.avatar_mxc.is_some(),
        }
    }

    async fn send_channel_event(
        &self,
        room_id: &str,
        html: &str,
        subject: Option<&str>,
        mentions: &[OutgoingMention],
        extras: &MessageExtras,
        root_id: Option<&str>,
    ) -> Result<Message> {
        if !extras.images.is_empty() || !extras.files.is_empty() {
            return Err(Error::Unsupported("matrix channel attachments"));
        }
        let html = mentions_html(html, mentions);
        let plain = html_to_plain(&html);
        let relates_to = root_id.map(|root_id| {
            json!({
                "rel_type": "m.thread",
                "event_id": root_id,
                "m.in_reply_to": { "event_id": root_id },
                "is_falling_back": true,
            })
        });
        let event_id = core(
            self.send_message_event(room_id, &html, &plain, relates_to, subject)
                .await,
        )?;
        let now = Utc::now();
        let my_user_id = self.ensure_my_user_id().await?;
        let snapshot = self
            .room(room_id)
            .unwrap_or_else(|| empty_snapshot(room_id));
        let sender_name = display_name_of(&snapshot, &my_user_id).map(str::to_owned);
        Ok(Message {
            id: event_id,
            message_type: Some("message".to_owned()),
            created_date_time: Some(now),
            last_modified_date_time: None,
            last_edited_date_time: None,
            deleted_date_time: None,
            is_deleted: Some(false),
            reply_to_id: root_id.map(str::to_owned),
            subject: subject.map(str::to_owned),
            importance: extras.importance.map(str::to_owned),
            from: Some(sender_for(&my_user_id, sender_name.as_deref())),
            body: Some(Body {
                content_type: "html".to_owned(),
                content: Some(html),
            }),
            event_detail: None,
            attachments: Vec::new(),
            reactions: Vec::new(),
            mentions: Vec::new(),
            replies: Vec::new(),
        })
    }

    fn message_from_event(
        &self,
        snapshot: &MatrixRoomSnapshot,
        event: &RoomEvent,
    ) -> Option<Message> {
        let polled = poll_messages(std::slice::from_ref(event))
            .into_iter()
            .next()
            .unwrap_or_else(|| PolledMessage {
                event: event.clone(),
                content: event.content.clone(),
                redacted: false,
                reactions: Vec::new(),
            });
        self.message_from_polled(snapshot, &polled)
    }

    fn message_from_polled(
        &self,
        snapshot: &MatrixRoomSnapshot,
        message: &PolledMessage,
    ) -> Option<Message> {
        message_from_polled(
            snapshot,
            message,
            self.my_user_id().as_deref().unwrap_or_default(),
            &self.homeserver(),
        )
    }

    async fn chat_messages_core(
        &self,
        chat_id: &str,
        older_link: Option<&str>,
        top: usize,
    ) -> Result<RemotePage> {
        let limit = top.max(1);
        let from = match older_link {
            Some(cursor) => Some(decode_cursor(cursor, chat_id).map_err(into_core_error)?),
            None => None,
        };
        let page = match self.room_messages(chat_id, from.as_deref(), limit).await {
            Ok(page) => page,
            Err(MatrixError::Api { status, .. })
                if from.is_some() && matches!(status, 400 | 404) =>
            {
                return Err(Error::StaleOlderLink);
            }
            Err(MatrixError::Api {
                status: 403,
                errcode,
                ..
            }) if errcode.as_deref() == Some("M_FORBIDDEN") => {
                return Err(Error::Graph(graph::Error::NotAMember));
            }
            // The room itself answered 404 without a cursor: the account is not in it.
            Err(MatrixError::Api { status: 404, .. }) if from.is_none() => {
                return Err(Error::UnknownConversation(chat_id.to_owned()));
            }
            Err(error) => return Err(into_core_error(error)),
        };

        // A backward page does not always carry the `m.reaction` events of its messages:
        // they may sit on a newer page, or arrive as `bundled_aggregations` on newer
        // servers. Read them per message from the relations endpoint so the UI shows them.
        let snapshot = self.room(chat_id);
        let mut relations: Vec<RoomEvent> = Vec::new();
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for event in &page.chunk {
            if event.event_type != "m.room.message" {
                continue;
            }
            let Some(event_id) = event.event_id.as_deref() else {
                continue;
            };
            if crate::mapping::RelatesTo::from_content(&event.content).is_replace() {
                continue;
            }
            if !seen.insert(event_id.to_owned()) {
                continue;
            }
            if let Ok(events) = self
                .room_relation_events(chat_id, event_id, "m.annotation")
                .await
            {
                relations.extend(events);
            }
        }

        let polled = poll_messages_with(&page.chunk, &relations);
        let items: Vec<Message> = polled
            .iter()
            .filter_map(|message| {
                message_from_polled(
                    snapshot.as_ref().unwrap_or(&empty_snapshot(chat_id)),
                    message,
                    self.my_user_id().as_deref().unwrap_or_default(),
                    &self.homeserver(),
                )
            })
            .collect();
        let oldest_at = oldest_at(&polled);
        let next_link = page
            .end
            .filter(|end| !end.is_empty())
            .map(|end| encode_cursor(chat_id, &end));
        Ok(RemotePage {
            items,
            next_link,
            older_unfollowed: false,
            oldest_at,
        })
    }
}

/// Turns the delta delivered by Matrix `/sync` into the remote page `fetch_newer` expects.
///
/// `fetch_newer` asks for the *newest* page and then walks older links only until it reaches a
/// previously known timestamp. Matrix `/messages?dir=b` is already newest-first, so following its
/// `next_link` for a catch-up would walk backwards through history and discard the room's newest
/// window. A synced snapshot carries that newest window; older history is loaded separately by
/// `load_older` through `/messages`.
async fn chat_messages_from_sync(
    client: &MatrixClient,
    chat_id: &str,
    top: usize,
) -> Result<RemotePage> {
    let snapshot = client
        .room(chat_id)
        .unwrap_or_else(|| empty_snapshot(chat_id));
    let page_events: Vec<RoomEvent> = snapshot
        .timeline
        .iter()
        .filter(|event| event.event_type == "m.room.message")
        .rev()
        .take(top.max(1))
        .cloned()
        .collect();
    let mut relations: Vec<RoomEvent> = Vec::new();
    for event in &page_events {
        if let Some(event_id) = event.event_id.as_deref()
            && let Ok(events) = client
                .room_relation_events(chat_id, event_id, "m.annotation")
                .await
        {
            relations.extend(events);
        }
    }
    let polled = poll_messages_with(&page_events, &relations);
    let items: Vec<Message> = polled
        .iter()
        .filter_map(|message| {
            message_from_polled(
                &snapshot,
                message,
                client.my_user_id().as_deref().unwrap_or_default(),
                &client.homeserver(),
            )
        })
        .collect();
    let oldest_at = oldest_at(&polled);
    Ok(RemotePage {
        items,
        next_link: None,
        older_unfollowed: true,
        oldest_at,
    })
}

fn empty_snapshot(room_id: &str) -> MatrixRoomSnapshot {
    MatrixRoomSnapshot {
        room_id: room_id.to_owned(),
        joined: true,
        ..MatrixRoomSnapshot::default()
    }
}

fn oldest_at(messages: &[PolledMessage]) -> Option<DateTime<Utc>> {
    messages
        .iter()
        .filter_map(|message| message.event.origin_server_ts)
        .filter_map(DateTime::from_timestamp_millis)
        .min()
}

fn timestamp_of(event: &RoomEvent) -> Option<DateTime<Utc>> {
    event
        .origin_server_ts
        .and_then(DateTime::from_timestamp_millis)
}

fn member_from_state(user_id: &str, member: &MatrixMember) -> Member {
    Member {
        id: Some(user_id.to_owned()),
        user_id: Some(user_id.to_owned()),
        tenant_id: None,
        display_name: member.display_name.clone(),
        email: None,
        roles: Vec::new(),
    }
}

fn sender_for(user_id: &str, display_name: Option<&str>) -> Sender {
    Sender {
        user: Some(Identity {
            id: Some(user_id.to_owned()),
            display_name: display_name.map(str::to_owned),
            conversation_identity_type: None,
        }),
        application: None,
        tag: None,
        conversation: None,
    }
}

fn display_name_of<'a>(snapshot: &'a MatrixRoomSnapshot, user_id: &str) -> Option<&'a str> {
    snapshot
        .members
        .get(user_id)
        .and_then(|member| member.display_name.as_deref())
}

fn reaction_for(reaction: &PolledReaction, snapshot: &MatrixRoomSnapshot) -> Reaction {
    let name = display_name_of(snapshot, &reaction.sender)
        .filter(|name| !name.is_empty())
        .unwrap_or(reaction.sender.as_str());
    Reaction {
        reaction_type: reaction.key.clone(),
        created_date_time: None,
        user: Some(sender_for(&reaction.sender, Some(name))),
    }
}

fn message_from_polled(
    snapshot: &MatrixRoomSnapshot,
    message: &PolledMessage,
    _my_user_id: &str,
    homeserver: &str,
) -> Option<Message> {
    let event_id = message.event.event_id.clone()?;
    let sender_id = message.event.sender.clone().unwrap_or_default();
    let sender_name = display_name_of(snapshot, &sender_id)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| sender_id.clone());
    let relates = message.relates_to();
    let reply_to_id = relates.reply_to.clone();
    let created = timestamp_of(&message.event);
    let is_deleted = message.redacted
        || message
            .event
            .unsigned
            .as_ref()
            .and_then(|unsigned| unsigned.redacted_because.as_ref())
            .is_some();

    if is_deleted {
        return Some(Message {
            id: event_id,
            message_type: Some("message".to_owned()),
            created_date_time: created,
            last_modified_date_time: None,
            last_edited_date_time: None,
            deleted_date_time: created,
            is_deleted: Some(true),
            reply_to_id,
            subject: None,
            importance: None,
            from: Some(sender_for(&sender_id, Some(&sender_name))),
            body: Some(Body {
                content_type: "html".to_owned(),
                content: None,
            }),
            event_detail: None,
            attachments: Vec::new(),
            reactions: message
                .reactions
                .iter()
                .map(|reaction| reaction_for(reaction, snapshot))
                .collect(),
            mentions: Vec::new(),
            replies: Vec::new(),
        });
    }

    let mut body_html = message_html(&message.content);
    let mut attachments = Vec::new();
    match message.message_type() {
        MatrixMessageType::Text | MatrixMessageType::Notice => {}
        MatrixMessageType::Emote => {
            body_html = format!("<p><em>{body_html}</em></p>");
        }
        MatrixMessageType::Image => {
            if let Some(media) = message.content.get("url").and_then(Value::as_str) {
                let url = media_display_url(media, homeserver);
                let name = message.body().unwrap_or("image");
                body_html.push_str(&format!(
                    "<p><img src=\"{}\" alt=\"{}\"></p>",
                    escape_html(&url),
                    escape_html(name)
                ));
                attachments.push(Attachment {
                    id: None,
                    content_type: Some("image/png".to_owned()),
                    content_url: Some(url),
                    name: Some(name.to_owned()),
                    content: None,
                    teams_app_id: None,
                });
            }
        }
        MatrixMessageType::File => {
            if let Some(media) = message.content.get("url").and_then(Value::as_str) {
                let url = media_display_url(media, homeserver);
                let name = message.body().unwrap_or("file");
                body_html.push_str(&format!("<p>[attachment: {}]</p>", escape_html(name)));
                attachments.push(Attachment {
                    id: None,
                    content_type: Some("reference".to_owned()),
                    content_url: Some(url),
                    name: Some(name.to_owned()),
                    content: None,
                    teams_app_id: None,
                });
            }
        }
        MatrixMessageType::Other => {}
    }

    let edited = message
        .event
        .unsigned
        .as_ref()
        .and_then(|unsigned| unsigned.relations.as_ref())
        .and_then(|relations| relations.m_replace.as_ref())
        .is_some();
    Some(Message {
        id: event_id,
        message_type: Some("message".to_owned()),
        created_date_time: created,
        last_modified_date_time: None,
        last_edited_date_time: edited.then_some(created).flatten(),
        deleted_date_time: None,
        is_deleted: Some(false),
        reply_to_id,
        subject: None,
        importance: None,
        from: Some(sender_for(&sender_id, Some(&sender_name))),
        body: Some(Body {
            content_type: "html".to_owned(),
            content: Some(body_html),
        }),
        event_detail: None,
        attachments,
        reactions: message
            .reactions
            .iter()
            .map(|reaction| reaction_for(reaction, snapshot))
            .collect(),
        mentions: Vec::new(),
        replies: Vec::new(),
    })
}

fn media_display_url(value: &str, homeserver: &str) -> String {
    if value.starts_with("mxc://") {
        download_url_for_mxc(homeserver, value).unwrap_or_else(|_| value.to_owned())
    } else {
        value.to_owned()
    }
}

fn mentions_html(html: &str, mentions: &[OutgoingMention]) -> String {
    let mut html = html.to_owned();
    for mention in mentions {
        let Some(user_id) = mention_user_id(mention) else {
            continue;
        };
        let tag = format!("<at id=\"{}\">", mention.id);
        let link = format!(
            "<a href=\"https://matrix.to/#/{}\">{}</a>",
            escape_html(&user_id),
            escape_html(&mention.text)
        );
        let closing = "</at>";
        if let Some(start) = html.find(&tag) {
            let after = start + tag.len();
            if let Some(end) = html[after..].find(closing) {
                let body_end = after + end;
                html.replace_range(start..body_end + closing.len(), &link);
            }
        }
    }
    html
}

fn mention_user_id(mention: &OutgoingMention) -> Option<&str> {
    match &mention.target {
        graph::MentionTarget::User { user_id } => Some(user_id.as_str()),
        _ => None,
    }
}

fn is_direct_room_snapshot(client: &MatrixClient, snapshot: &MatrixRoomSnapshot) -> bool {
    if snapshot.direct || client.is_direct_room(&snapshot.room_id) {
        return true;
    }
    snapshot
        .members
        .values()
        .filter(|member| member.joined())
        .count()
        == 2
}

fn room_title(snapshot: &MatrixRoomSnapshot) -> String {
    if let Some(name) = snapshot.name.clone().filter(|name| !name.trim().is_empty()) {
        return name;
    }
    if let Some(alias) = snapshot
        .canonical_alias
        .clone()
        .filter(|alias| !alias.trim().is_empty())
    {
        return alias;
    }
    if let Some(topic) = snapshot.topic.clone().filter(|topic| !topic.trim().is_empty()) {
        return topic;
    }
    let names: Vec<String> = snapshot
        .members
        .values()
        .filter(|member| member.joined())
        .filter_map(|member| member.display_name.clone())
        .filter(|name| !name.trim().is_empty())
        .collect();
    if names.is_empty() {
        snapshot.room_id.clone()
    } else {
        names.join(", ")
    }
}

fn target_ids(target: &MessageTarget) -> Result<(&str, &str)> {
    match target {
        MessageTarget::Chat {
            chat_id,
            message_id,
        }
        | MessageTarget::Channel {
            channel_id: chat_id,
            message_id,
            ..
        } => Ok((chat_id, message_id)),
    }
}

fn reaction_key(reaction_type: &str) -> Result<String> {
    if reaction_type.trim().is_empty() {
        return Err(Error::Backend(
            "matrix: an empty reaction cannot be sent".to_owned(),
        ));
    }
    Ok(reaction_type.to_owned())
}

/// The receipt horizon Teams passes is `<ms>;<ms>;<id>`. A Matrix read marker needs an
/// event id, so only an event-id-looking value can be honoured; anything else is refused
/// rather than silently marking the wrong message.
fn horizon_event_id(horizon: &str) -> Option<String> {
    let text = horizon.trim();
    if text.is_empty() {
        return None;
    }
    text.split(';')
        .next_back()
        .map(str::trim)
        .filter(|last| last.starts_with('$'))
        .map(str::to_owned)
}

#[async_trait]
impl Remote for MatrixClient {
    async fn me(&self) -> Result<User> {
        self.me_user().await
    }

    async fn chats_page(&self, top: usize) -> Result<ChatsPage> {
        let mut items: Vec<Chat> = self
            .rooms()
            .values()
            .filter(|snapshot| snapshot.joined)
            .filter(|snapshot| is_direct_room_snapshot(self, snapshot))
            .map(|snapshot| self.chat_from_snapshot(snapshot))
            .collect();
        items.sort_by(|left, right| {
            right
                .last_updated_date_time
                .cmp(&left.last_updated_date_time)
                .then_with(|| left.id.cmp(&right.id))
        });
        // One page holds every joined room: the snapshot has no continuation the engine
        // could follow, so the full list is returned and `next_link` is `None`.
        let _ = top;
        Ok(ChatsPage {
            items,
            next_link: None,
        })
    }

    async fn chats_at(&self, _next_link: &str) -> Result<ChatsPage> {
        Err(Error::Unsupported("matrix chat list paging"))
    }

    async fn chat(&self, chat_id: &str) -> Result<Chat> {
        let snapshot = self.require_room(chat_id)?;
        Ok(self.chat_from_snapshot(&snapshot))
    }

    async fn chat_members(&self, chat_id: &str) -> Result<Vec<Member>> {
        let snapshot = self.require_room(chat_id)?;
        Ok(snapshot
            .members
            .iter()
            .filter(|(_, member)| member.joined())
            .map(|(user_id, member)| member_from_state(user_id, member))
            .collect())
    }

    async fn joined_teams(&self) -> Result<Vec<graph::Team>> {
        let rooms = self.rooms();
        let mut teams = Vec::new();
        let mut child_rooms = std::collections::BTreeSet::new();
        for snapshot in rooms.values().filter(|snapshot| snapshot.joined) {
            if snapshot.room_type.as_deref() == Some("m.space") {
                for child in &snapshot.space_children {
                    child_rooms.insert(child.clone());
                }
            }
        }
        for snapshot in rooms
            .values()
            .filter(|snapshot| snapshot.joined)
            .filter(|snapshot| snapshot.room_type.as_deref() == Some("m.space"))
        {
            teams.push(graph::Team {
                id: snapshot.room_id.clone(),
                display_name: room_title(snapshot),
            });
        }
        if teams.is_empty() {
            for snapshot in rooms
                .values()
                .filter(|snapshot| snapshot.joined)
                .filter(|snapshot| !child_rooms.contains(&snapshot.room_id))
                .filter(|snapshot| !is_direct_room_snapshot(self, snapshot))
            {
                let joined_count = snapshot
                    .members
                    .values()
                    .filter(|member| member.joined())
                    .count();
                if joined_count <= 2 {
                    continue;
                }
                teams.push(graph::Team {
                    id: snapshot.room_id.clone(),
                    display_name: room_title(snapshot),
                });
            }
        }
        Ok(teams)
    }

    async fn channels_for_teams(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<Result<Vec<graph::Channel>>>> {
        let rooms = self.rooms();
        let mut listings = Vec::with_capacity(team_ids.len());
        for team_id in team_ids {
            let channels = if let Some(space) = rooms.get(team_id)
                && space.room_type.as_deref() == Some("m.space")
            {
                space
                    .space_children
                    .iter()
                    .filter_map(|child_id| rooms.get(child_id))
                    .filter(|snapshot| snapshot.joined)
                    .filter(|snapshot| snapshot.room_type.as_deref() != Some("m.space"))
                    .map(|snapshot| graph::Channel {
                        id: snapshot.room_id.clone(),
                        display_name: room_title(snapshot),
                        membership_type: Some("standard".to_owned()),
                    })
                    .collect()
            } else {
                rooms
                    .get(team_id)
                    .filter(|snapshot| snapshot.joined)
                    .map(|snapshot| {
                        vec![graph::Channel {
                            id: snapshot.room_id.clone(),
                            display_name: room_title(snapshot),
                            membership_type: Some("standard".to_owned()),
                        }]
                    })
                    .unwrap_or_default()
            };
            listings.push(Ok(channels));
        }
        Ok(listings)
    }

    async fn chat_messages(
        &self,
        chat_id: &str,
        older_link: Option<&str>,
        top: usize,
    ) -> Result<RemotePage> {
        match older_link {
            Some(cursor) => self.chat_messages_core(chat_id, Some(cursor), top).await,
            None => chat_messages_from_sync(self, chat_id, top).await,
        }
    }

    async fn chat_message(&self, chat_id: &str, message_id: &str) -> Result<Message> {
        let event = match self.room_event(chat_id, message_id).await {
            Ok(event) => event,
            Err(MatrixError::Api { status: 404, .. }) => {
                return Err(Error::UnknownConversation(chat_id.to_owned()));
            }
            Err(error) => return Err(into_core_error(error)),
        };
        let snapshot = self
            .room(chat_id)
            .unwrap_or_else(|| empty_snapshot(chat_id));
        let polled = poll_messages(std::slice::from_ref(&event))
            .into_iter()
            .next()
            .unwrap_or_else(|| PolledMessage {
                event: event.clone(),
                content: event.content.clone(),
                redacted: false,
                reactions: Vec::new(),
            });
        message_from_polled(
            &snapshot,
            &polled,
            self.my_user_id().as_deref().unwrap_or_default(),
            &self.homeserver(),
        )
        .ok_or_else(|| Error::UnknownConversation(chat_id.to_owned()))
    }

    async fn channel_messages(
        &self,
        _team_id: &str,
        channel_id: &str,
        top: usize,
    ) -> Result<RemotePage> {
        self.chat_messages_core(channel_id, None, top).await
    }

    async fn channel_messages_at(&self, next_link: &str) -> Result<RemotePage> {
        let room_id = decode_cursor_room(next_link)?;
        self.chat_messages_core(&room_id, Some(next_link), 50).await
    }

    async fn channel_message(
        &self,
        _team_id: &str,
        channel_id: &str,
        message_id: &str,
    ) -> Result<Message> {
        self.chat_message(channel_id, message_id).await
    }

    async fn channel_reply(
        &self,
        _team_id: &str,
        channel_id: &str,
        _message_id: &str,
        reply_id: &str,
    ) -> Result<Message> {
        self.chat_message(channel_id, reply_id).await
    }

    async fn channel_delta(
        &self,
        _team_id: &str,
        channel_id: &str,
        _modified_after: Option<DateTime<Utc>>,
    ) -> Result<teams_core::DeltaPage> {
        let page = self.chat_messages_core(channel_id, None, 50).await?;
        Ok(teams_core::DeltaPage {
            items: page.items,
            next_link: None,
            delta_link: None,
        })
    }

    async fn channel_delta_at(&self, link: &str) -> Result<teams_core::DeltaPage> {
        let page = self.channel_messages_at(link).await?;
        Ok(teams_core::DeltaPage {
            items: page.items,
            next_link: page.next_link,
            delta_link: None,
        })
    }

    async fn channel_replies(
        &self,
        _team_id: &str,
        channel_id: &str,
        root_ids: &[String],
    ) -> Result<Vec<Result<Vec<Message>>>> {
        let mut answers = Vec::with_capacity(root_ids.len());
        for root_id in root_ids {
            let result = async {
                let events = self
                    .room_relation_events(channel_id, root_id, "m.thread")
                    .await
                    .map_err(into_core_error)?;
                let snapshot = self
                    .room(channel_id)
                    .unwrap_or_else(|| empty_snapshot(channel_id));
                let polled = poll_messages(&events);
                Ok(polled
                    .iter()
                    .filter_map(|message| {
                        message_from_polled(
                            &snapshot,
                            message,
                            self.my_user_id().as_deref().unwrap_or_default(),
                            &self.homeserver(),
                        )
                    })
                    .collect())
            }
            .await;
            answers.push(result);
        }
        Ok(answers)
    }

    async fn send_channel_message(
        &self,
        _team_id: &str,
        channel_id: &str,
        html: &str,
        subject: Option<&str>,
        mentions: &[OutgoingMention],
        extras: &MessageExtras,
    ) -> Result<Message> {
        self.send_channel_event(channel_id, html, subject, mentions, extras, None)
            .await
    }

    async fn reply_to_channel_message(
        &self,
        _team_id: &str,
        channel_id: &str,
        message_id: &str,
        html: &str,
        mentions: &[OutgoingMention],
        extras: &MessageExtras,
    ) -> Result<Message> {
        self.send_channel_event(channel_id, html, None, mentions, extras, Some(message_id))
            .await
    }

    async fn post_chatsvc_message(
        &self,
        conversation: &ConversationRef,
        html: &str,
        _display_name: &str,
        _properties: &Value,
    ) -> Result<String> {
        let room_id = match conversation {
            ConversationRef::Chat { chat_id }
            | ConversationRef::ChannelRoot {
                channel_id: chat_id,
            }
            | ConversationRef::ChannelReply {
                channel_id: chat_id,
                ..
            } => chat_id.as_str(),
        };
        let plain = html_to_plain(html);
        core(self.send_message(room_id, html, &plain).await)
    }

    async fn upload_ams_image(
        &self,
        _conversation_id: &str,
        _bytes: &[u8],
        _filename: &str,
    ) -> Result<chatsvc::ams::AmsImage> {
        Err(Error::Unsupported("matrix media upload"))
    }

    async fn set_message_cards(
        &self,
        _conversation: &ConversationRef,
        _message_id: &str,
        _cards: &str,
    ) -> Result<()> {
        Err(Error::Unsupported("matrix message cards"))
    }

    async fn remove_chat_member(&self, _chat_id: &str, _user_id: &str) -> Result<()> {
        Err(Error::Unsupported("removing a matrix room member"))
    }

    async fn add_chat_members(
        &self,
        _chat_id: &str,
        _user_ids: &[String],
        _share: chatsvc::HistoryShare,
    ) -> Result<()> {
        Err(Error::Unsupported("adding matrix room members"))
    }

    async fn chat_states(&self) -> Result<Vec<chatsvc::ConversationState>> {
        Ok(Vec::new())
    }

    async fn set_chat_topic(&self, chat_id: &str, topic: &str) -> Result<()> {
        core(self.set_room_name(chat_id, topic).await)
    }

    async fn set_chat_muted(&self, _chat_id: &str, _muted: bool) -> Result<()> {
        Err(Error::Unsupported("matrix room notifications"))
    }

    async fn set_read_horizon(&self, conversation_id: &str, horizon: &str) -> Result<()> {
        let event_id = match horizon_event_id(horizon) {
            Some(event_id) => event_id,
            // Teams horizons are `<ms>;<ms>;<id>`, while Matrix only needs an event id.
            // When the stored horizon has no event id, mark the newest known room event
            // instead of failing the whole read action.
            None => self
                .room(conversation_id)
                .and_then(|snapshot| {
                    snapshot
                        .timeline
                        .last()
                        .and_then(|event| event.event_id.clone())
                })
                .or_else(|| {
                    self.room(conversation_id)
                        .and_then(|snapshot| snapshot.last_event_id)
                })
                .ok_or(Error::StaleOlderLink)?,
        };
        match self.set_read_marker(conversation_id, &event_id).await {
            Ok(()) => Ok(()),
            Err(MatrixError::Api {
                status: 403 | 404,
                errcode,
                ..
            }) if errcode.as_deref() == Some("M_FORBIDDEN") => {
                Err(Error::Graph(graph::Error::NotAMember))
            }
            Err(error) => Err(into_core_error(error)),
        }
    }

    async fn set_channel_notifications(
        &self,
        _channel_id: &str,
        _notifications: store::ChannelNotifications,
    ) -> Result<()> {
        Err(Error::Unsupported("matrix channels"))
    }

    async fn send_typing(&self, conversation: &ConversationRef, active: bool) -> Result<()> {
        let room_id = match conversation {
            ConversationRef::Chat { chat_id }
            | ConversationRef::ChannelRoot {
                channel_id: chat_id,
            }
            | ConversationRef::ChannelReply {
                channel_id: chat_id,
                ..
            } => chat_id.as_str(),
        };
        let my_user_id = self.ensure_my_user_id().await?;
        core(self.send_typing(room_id, &my_user_id, active).await)
    }

    async fn set_reaction(&self, target: &MessageTarget, reaction_type: &str) -> Result<()> {
        let (chat_id, message_id) = target_ids(target)?;
        let key = reaction_key(reaction_type)?;
        core(self.send_reaction(chat_id, message_id, &key).await).map(|_| ())
    }

    async fn unset_reaction(&self, target: &MessageTarget, reaction_type: &str) -> Result<()> {
        let (chat_id, message_id) = target_ids(target)?;
        let key = reaction_key(reaction_type)?;
        let my_user_id = self.ensure_my_user_id().await?;
        match self
            .find_own_reaction(chat_id, message_id, &key, &my_user_id)
            .await
        {
            Ok(Some(event_id)) => core(self.redact(chat_id, &event_id, None).await).map(|_| ()),
            Ok(None) => Err(into_core_error(MatrixError::ReactionNotFound)),
            Err(error) => Err(into_core_error(error)),
        }
    }

    async fn edit_message(
        &self,
        target: &MessageTarget,
        html: &str,
        mentions: &[OutgoingMention],
        _extras: &MessageExtras,
        _subject: Option<&str>,
    ) -> Result<()> {
        let (chat_id, message_id) = match target {
            MessageTarget::Chat {
                chat_id,
                message_id,
            }
            | MessageTarget::Channel {
                channel_id: chat_id,
                message_id,
                ..
            } => (chat_id.as_str(), message_id.as_str()),
        };
        let html = mentions_html(html, mentions);
        let plain = html_to_plain(&html);
        core(self.edit_message(chat_id, message_id, &html, &plain).await).map(|_| ())
    }

    async fn soft_delete_message(&self, _user_id: &str, target: &MessageTarget) -> Result<()> {
        let (chat_id, message_id) = match target {
            MessageTarget::Chat {
                chat_id,
                message_id,
            }
            | MessageTarget::Channel {
                channel_id: chat_id,
                message_id,
                ..
            } => (chat_id.as_str(), message_id.as_str()),
        };
        core(self.redact(chat_id, message_id, None).await).map(|_| ())
    }

    async fn undo_soft_delete_message(
        &self,
        _user_id: &str,
        _target: &MessageTarget,
    ) -> Result<()> {
        Err(Error::Unsupported("undoing a matrix redaction"))
    }

    async fn create_one_on_one(&self, my_user_id: &str, user_id: &str) -> Result<Chat> {
        let room_id = core(self.create_direct_room(user_id).await)?;
        let mut snapshot = MatrixRoomSnapshot {
            room_id,
            joined: true,
            direct: true,
            ..MatrixRoomSnapshot::default()
        };
        snapshot.members.insert(
            my_user_id.to_owned(),
            MatrixMember {
                membership: "join".to_owned(),
                display_name: None,
                avatar_url: None,
            },
        );
        snapshot.members.insert(
            user_id.to_owned(),
            MatrixMember {
                membership: "invite".to_owned(),
                display_name: self
                    .profile(user_id)
                    .await
                    .ok()
                    .and_then(|profile| profile.displayname),
                avatar_url: None,
            },
        );
        Ok(self.chat_from_snapshot(&snapshot))
    }

    async fn create_group(
        &self,
        my_user_id: &str,
        user_ids: &[String],
        topic: Option<&str>,
    ) -> Result<Chat> {
        let room_id = core(self.create_group_room(user_ids, topic).await)?;
        let mut snapshot = MatrixRoomSnapshot {
            room_id,
            joined: true,
            name: topic.map(str::to_owned),
            ..MatrixRoomSnapshot::default()
        };
        snapshot.members.insert(
            my_user_id.to_owned(),
            MatrixMember {
                membership: "join".to_owned(),
                display_name: None,
                avatar_url: None,
            },
        );
        for user_id in user_ids {
            snapshot.members.insert(
                user_id.clone(),
                MatrixMember {
                    membership: "invite".to_owned(),
                    display_name: self
                        .profile(user_id)
                        .await
                        .ok()
                        .and_then(|profile| profile.displayname),
                    avatar_url: None,
                },
            );
        }
        Ok(self.chat_from_snapshot(&snapshot))
    }

    async fn search_people(&self, query: &str) -> Result<Vec<User>> {
        let results: Vec<UserDirectoryResult> = core(self.search_users(query).await)?;
        Ok(results
            .into_iter()
            .map(|result| User {
                id: result.user_id,
                display_name: result.display_name,
                mail: None,
                user_principal_name: None,
                job_title: None,
                department: None,
            })
            .collect())
    }

    async fn chat_messages_by_id(
        &self,
        chat_id: &str,
        message_ids: &[String],
    ) -> Result<Vec<Result<Message>>> {
        let mut answers = Vec::with_capacity(message_ids.len());
        for message_id in message_ids {
            answers.push(self.chat_message(chat_id, message_id).await);
        }
        Ok(answers)
    }

    async fn hosted_content(&self, url: &str) -> Result<Photo> {
        let media = match self.download_media(url).await {
            Ok(media) => media,
            Err(MatrixError::Unsupported(_)) if !url.starts_with("mxc://") => {
                // A hosted-content URL that already points at the homeserver's media
                // endpoint is accepted; anything else is refused, not fetched anonymously.
                return Err(Error::Unsupported("external media"));
            }
            Err(error) => return Err(into_core_error(error)),
        };
        Ok(Photo {
            bytes: media.bytes,
            content_type: media.content_type,
        })
    }

    async fn user_photos(&self, user_ids: &[String]) -> Result<Vec<Result<Option<Photo>>>> {
        let mut answers = Vec::with_capacity(user_ids.len());
        for user_id in user_ids {
            match self.profile(user_id).await {
                Ok(profile) => match profile.avatar_url {
                    Some(avatar) => match self.download_media(&avatar).await {
                        Ok(media) => answers.push(Ok(Some(Photo {
                            bytes: media.bytes,
                            content_type: media.content_type,
                        }))),
                        Err(error) => answers.push(Err(into_core_error(error))),
                    },
                    None => answers.push(Ok(None)),
                },
                Err(error) => answers.push(Err(into_core_error(error))),
            }
        }
        Ok(answers)
    }

    async fn my_tenant_id(&self) -> Result<String> {
        let url = self.config().homeserver_url().map_err(into_core_error)?;
        url.host_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::Backend("matrix: the homeserver has no host".to_owned()))
    }
}
