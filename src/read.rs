//! The public read model is a projection, never a serialized TDLib object.
//! In particular, chat previews, quoted messages, local paths, remote file IDs,
//! contact details and arbitrary entity payloads stay inside OctoGram.
use crate::{
    access::{service_chat, valid_chat},
    call, Error, Telegram,
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

mod rendition;
mod structured;
use rendition::Attachment;
pub(crate) use rendition::{attachment_id, largest_photo, rendition, Rendition};

pub async fn chat(t: &dyn Telegram, id: i64) -> Result<Value, Error> {
    // Selected-chat discovery may include a grant issued by an older version.
    if !valid_chat(id) {
        return Err(Error::Forbidden);
    }
    let raw = call(t, json!({"@type":"getChat","chat_id":id})).await?;
    if raw["id"].as_i64() != Some(id) {
        return Err(Error::Upstream);
    }
    let kind = match raw["type"]["@type"].as_str() {
        Some("chatTypePrivate") => "private",
        Some("chatTypeBasicGroup") => "group",
        Some("chatTypeSupergroup") if raw["type"]["is_channel"] == true => "channel",
        Some("chatTypeSupergroup") => "supergroup",
        Some("chatTypeSecret") => return Err(Error::Forbidden),
        _ => return Err(Error::Upstream),
    };
    Ok(json!({"id":id.to_string(),"title":raw["title"].as_str(),"type":kind}))
}

/// Also used for media downloads. The caller must authorize the chat first.
pub async fn raw_message(t: &dyn Telegram, id: i64, mid: i64) -> Result<Value, Error> {
    if !valid_chat(id) {
        return Err(Error::Forbidden);
    }
    if !(1..(1_i64 << 53)).contains(&mid) {
        return Err(Error::Invalid);
    }
    let raw = call(
        t,
        json!({"@type":"getMessage","chat_id":id,"message_id":mid}),
    )
    .await?;
    if raw["chat_id"].as_i64() != Some(id) || raw["id"].as_i64() != Some(mid) {
        return Err(Error::Upstream);
    }
    Ok(raw)
}

pub async fn message(t: &dyn Telegram, id: i64, mid: i64) -> Result<Value, Error> {
    normalize(t, &raw_message(t, id, mid).await?).await
}

pub async fn history(
    t: &dyn Telegram,
    id: i64,
    before: Option<i64>,
    limit: usize,
    query: Option<String>,
    kind: Option<String>,
) -> Result<Value, Error> {
    if !valid_chat(id) {
        return Err(Error::Forbidden);
    }
    if !(1..=100).contains(&limit) || before.is_some_and(|n| !(1..(1_i64 << 53)).contains(&n)) {
        return Err(Error::Invalid);
    }
    let filter = match kind.as_deref() {
        None => Value::Null,
        Some("audio") => json!({"@type":"searchMessagesFilterAudio"}),
        Some("document") => json!({"@type":"searchMessagesFilterDocument"}),
        Some("photo") => json!({"@type":"searchMessagesFilterPhoto"}),
        Some("video") => json!({"@type":"searchMessagesFilterVideo"}),
        Some("voice") => json!({"@type":"searchMessagesFilterVoiceNote"}),
        _ => return Err(Error::Invalid),
    };
    let query = query.as_deref().unwrap_or("").trim();
    if query.len() > 1024 || query.contains('\0') {
        return Err(Error::Invalid);
    }
    let search = !query.is_empty() || !filter.is_null();
    // Some histories include the anchor. Reserve one slot and remove it if
    // present. Never decrement TDLib IDs, which are sparse and type-encoded.
    let count = (limit + usize::from(before.is_some())).min(100);
    let mut req = json!({
        "chat_id":id,"from_message_id":before.unwrap_or(0),"offset":0,"limit":count
    });
    if search {
        req["@type"] = json!("searchChatMessages");
        req["query"] = json!(query);
        req["filter"] = filter;
    } else {
        req["@type"] = json!("getChatHistory");
        req["only_local"] = json!(false);
    }
    let page = call(t, req).await?;
    let messages = page["messages"].as_array().ok_or(Error::Upstream)?;
    let mut rows = Vec::with_capacity(limit);
    let mut last = None;
    let mut overflow = false;
    for raw in messages {
        // Validate the entire page before resolving any sender identities.
        if raw["chat_id"].as_i64() != Some(id) {
            return Err(Error::Upstream);
        }
        let mid = positive_id(&raw["id"])?;
        if before.is_some_and(|anchor| mid >= anchor) {
            continue;
        }
        if last.is_some_and(|prev| mid >= prev) {
            return Err(Error::Upstream);
        }
        if rows.len() == limit {
            overflow = true;
        } else {
            rows.push(raw);
            last = Some(mid);
        }
    }

    // TDLib may return short pages even when more messages exist. A search
    // cursor can advance over internally filtered messages, even on empty pages.
    let next = if search && !overflow {
        let cursor = page["next_from_message_id"]
            .as_i64()
            .ok_or(Error::Upstream)?;
        if cursor == 0 {
            None
        } else {
            // Keep the HTTP cursor exclusive even if Telegram's offset
            // advances past a message that wasn't emitted in this page.
            last.or((cursor > 0 && before.is_none_or(|a| cursor < a)).then_some(cursor))
        }
    } else {
        last
    };
    let senders: HashSet<_> = rows.iter().filter_map(|m| sender_key(m)).collect();
    let profiles: HashMap<_, _> = stream::iter(senders)
        .map(|key| async move { (key, profile(t, key).await) })
        .buffer_unordered(8)
        .collect()
        .await;
    let data = rows
        .into_iter()
        .map(|raw| project(raw, sender_key(raw).and_then(|key| profiles.get(&key))))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"data":data, "next_before":next.map(|n| n.to_string())}))
}

fn positive_id(value: &Value) -> Result<i64, Error> {
    value.as_i64().filter(|n| *n > 0).ok_or(Error::Upstream)
}

pub(crate) fn expired(content: &Value) -> bool {
    content["@type"]
        .as_str()
        .is_some_and(|tag| tag.starts_with("messageExpired"))
}

/// Login and verification messages must also stay private when Telegram
/// identifies their origin in a different dialog, including Saved Messages.
pub(crate) fn service_message(raw: &Value) -> bool {
    let origin = &raw["forward_info"]["origin"];
    let source = &raw["forward_info"]["source"];
    [
        &raw["chat_id"],
        &raw["sender_id"]["user_id"],
        &raw["sender_id"]["chat_id"],
        &origin["sender_user_id"],
        &origin["sender_chat_id"],
        &origin["chat_id"],
        &source["chat_id"],
        &source["sender_id"]["user_id"],
        &source["sender_id"]["chat_id"],
    ]
    .into_iter()
    .any(|v| v.as_i64().is_some_and(service_chat))
}

pub(crate) fn short_lived(raw: &Value) -> bool {
    raw["auto_delete_in"].as_f64().is_some_and(|n| n > 0.0)
        || raw["ephemeral_message_id"].as_i64().is_some_and(|n| n != 0)
        || expired(&raw["content"])
        || service_message(raw)
}

/// Never export content whose preservation Telegram restricts. Missing
/// permission information also fails closed.
pub fn restricted(raw: &Value) -> bool {
    raw["can_be_saved"] != true
        || short_lived(raw)
        || !raw["self_destruct_type"].is_null()
        || raw["self_destruct_in"].as_f64().unwrap_or(0.0) > 0.0
        || raw["content"]["is_secret"] == true
        || !raw["restriction_info"].is_null()
        || !raw["ephemeral_content"].is_null()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sender {
    User(i64),
    Chat(i64),
}

fn sender_key(raw: &Value) -> Option<Sender> {
    if restricted(raw) {
        return None;
    }
    let sender = &raw["sender_id"];
    match sender["@type"].as_str()? {
        "messageSenderUser" => Some(Sender::User(sender["user_id"].as_i64()?)),
        // A post signed as another chat must not cause a secondary fetch
        // outside the scope of the authorized chat.
        "messageSenderChat" if sender["chat_id"] == raw["chat_id"] => {
            Some(Sender::Chat(sender["chat_id"].as_i64()?))
        }
        _ => None,
    }
}

async fn lookup(t: &dyn Telegram, request: Value, expected: i64) -> Value {
    match call(t, request).await {
        Ok(v) if v["id"].as_i64() == Some(expected) => v,
        _ => Value::Null,
    }
}

async fn profile(t: &dyn Telegram, sender: Sender) -> Value {
    let (id, kind, name, record) = match sender {
        Sender::User(id) => {
            let user = lookup(t, json!({"@type":"getUser","user_id":id}), id).await;
            let name = ["first_name", "last_name"]
                .iter()
                .filter_map(|k| user[*k].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            (id, "user", name, user)
        }
        Sender::Chat(id) => {
            let raw = lookup(t, json!({"@type":"getChat","chat_id":id}), id).await;
            let name = raw["title"].as_str().unwrap_or_default().to_owned();
            let group = if let Some(gid) = raw["type"]["supergroup_id"].as_i64() {
                lookup(t, json!({"@type":"getSupergroup","supergroup_id":gid}), gid).await
            } else {
                Value::Null
            };
            (id, "chat", name, group)
        }
    };
    let username = record["usernames"]["active_usernames"][0]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    json!({
        "id":id.to_string(), "type":kind, "name":nonempty(name.trim()),
        "username":username, "profile_url":username.map(|s| format!("https://t.me/{s}?profile"))
    })
}

fn nonempty(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

pub async fn normalize(t: &dyn Telegram, raw: &Value) -> Result<Value, Error> {
    // TDLib may deliver only the first blocks of a rich message. Expand it
    // for single-message reads and full webhooks, never for protected data.
    let mut complete;
    let raw = if !restricted(raw)
        && raw["content"]["@type"] == "messageRichMessage"
        && raw["content"]["message"]["is_full"] == false
    {
        let chat = raw["chat_id"].as_i64().ok_or(Error::Upstream)?;
        let mid = positive_id(&raw["id"])?;
        let rich = call(
            t,
            json!({"@type":"getFullRichMessage","chat_id":chat,"message_id":mid}),
        )
        .await?;
        if rich["@type"] != "richMessage" || rich["is_full"] != true || !rich["blocks"].is_array() {
            return Err(Error::Upstream);
        }
        complete = raw.clone();
        complete["content"]["message"] = rich;
        &complete
    } else {
        raw
    };
    let sender = match sender_key(raw) {
        Some(key) => Some(profile(t, key).await),
        None => None,
    };
    project(raw, sender.as_ref())
}

fn project(raw: &Value, sender: Option<&Value>) -> Result<Value, Error> {
    let id = positive_id(&raw["id"])?;
    let chat_id = raw["chat_id"].as_i64().ok_or(Error::Upstream)?;
    let protected = restricted(raw);
    let content = if protected {
        &Value::Null
    } else {
        &raw["content"]
    };
    let media = Attachment::parse(content);
    let kind = if protected {
        "restricted"
    } else if content["@type"] == "messageText" {
        "text"
    } else {
        media.as_ref().map_or("other", |item| item.kind)
    };
    let reply = &raw["reply_to"];
    let topic_id = if !protected && raw["topic_id"]["@type"] == "messageTopicForum" {
        raw["topic_id"]["forum_topic_id"]
            .as_i64()
            .map(|n| n.to_string())
    } else {
        None
    };
    let reply_to = if !protected
        && reply["@type"] == "messageReplyToMessage"
        && reply["chat_id"].as_i64() == Some(chat_id)
    {
        reply["message_id"]
            .as_i64()
            .filter(|n| *n > 0)
            .map(|n| n.to_string())
    } else {
        None
    };
    let mut message = json!({
        "id":id.to_string(), "chat_id":chat_id.to_string(), "type":kind,
        "date":raw["date"].as_i64(), "edit_date":raw["edit_date"].as_i64(),
        "outgoing":raw["is_outgoing"].as_bool(), "reply_to":reply_to,
        "sender":sender.filter(|_| !protected), "topic_id":topic_id,
        "author_signature":raw["author_signature"].as_str().filter(|s| !s.is_empty() && !protected),
        "text":content["text"]["text"].as_str(), "caption":content["caption"]["text"].as_str(),
        "media":media.map(|item| item.metadata(chat_id, id))
    });
    if !protected {
        structured::project(content, &raw["reply_markup"], &mut message);
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaKind::{Download, Stream, Thumbnail};
    use std::{collections::VecDeque, sync::Mutex};

    struct Fixture {
        replies: Mutex<VecDeque<Value>>,
        requests: Mutex<Vec<Value>>,
    }

    impl Fixture {
        fn new(replies: Vec<Value>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Telegram for Fixture {
        async fn request(&self, request: Value) -> anyhow::Result<Value> {
            self.requests.lock().unwrap().push(request);
            Ok(self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected TDLib call"))
        }

        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Value> {
            unreachable!()
        }

        fn is_ready(&self) -> bool {
            true
        }
    }

    fn sample(mid: i64) -> Value {
        json!({
            "@type":"message","id":mid,"chat_id":-7,"can_be_saved":true,
            "content":{"@type":"messageText","text":{"text":"Hello"}}
        })
    }

    #[tokio::test]
    async fn service_dialogs_are_rejected_before_any_telegram_call() {
        let t = Fixture::new(vec![]);
        for id in [777000, 424000] {
            assert!(matches!(chat(&t, id).await, Err(Error::Forbidden)));
            assert!(matches!(message(&t, id, 1).await, Err(Error::Forbidden)));
            assert!(matches!(
                history(&t, id, None, 10, None, None).await,
                Err(Error::Forbidden)
            ));
        }
        assert!(t.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn service_origins_and_expiring_messages_cannot_export_content_or_fetch_profiles() {
        let t = Fixture::new(vec![]);
        let mut regular = sample(42);
        regular["sender_id"] = json!({"@type":"messageSenderUser","user_id":8});
        regular["auto_delete_in"] = json!(0);
        assert!(!restricted(&regular));
        for fields in [
            json!({"chat_id":777000}),
            json!({"sender_id":{"@type":"messageSenderUser","user_id":424000}}),
            json!({"forward_info":{"origin":{"@type":"messageOriginUser","sender_user_id":777000}}}),
            json!({"forward_info":{"source":{"chat_id":424000}}}),
            json!({"forward_info":{"source":{"sender_id":{"user_id":777000}}}}),
            json!({"auto_delete_in":0.5}),
            json!({"ephemeral_message_id":10}),
            json!({"content":{"@type":"messageExpiredPhoto"}}),
            json!({"auto_delete_in":5,"content":{"@type":"messageRichMessage","message":{"is_full":false}}}),
        ] {
            let mut raw = regular.clone();
            raw.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let result = normalize(&t, &raw).await.unwrap();
            assert_eq!(result["type"], "restricted");
            assert!(result["text"].is_null() && result["sender"].is_null());
            assert!(result["caption"].is_null() && result["media"].is_null());
        }
        assert!(t.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pagination_handles_a_short_page_and_both_anchor_behaviors() {
        let t = Fixture::new(vec![
            json!({"messages":[sample(100)]}),
            json!({"messages":[sample(100),sample(80)]}),
            json!({"messages":[sample(70),sample(60)]}),
            json!({"messages":[sample(60)]}),
            json!({"messages":[]}),
        ]);
        let first = history(&t, -7, None, 50, None, None).await.unwrap();
        assert_eq!(first["next_before"], "100");
        for (before, expected) in [(100, 80), (80, 70), (70, 60)] {
            let page = history(&t, -7, Some(before), 1, None, None).await.unwrap();
            assert_eq!(page["next_before"], expected.to_string());
            assert_eq!(page["data"][0]["id"], page["next_before"]);
            assert_eq!(page["data"].as_array().unwrap().len(), 1);
        }
        let end = history(&t, -7, Some(60), 1, None, None).await.unwrap();
        assert_eq!(end, json!({"data":[],"next_before":null}));
        let calls = t.requests.lock().unwrap();
        assert_eq!(calls[1]["from_message_id"], 100);
        assert_eq!(calls[1]["limit"], 2);
    }

    #[tokio::test]
    async fn honors_search_continuation_and_validates_filters() {
        let t = Fixture::new(vec![
            json!({"messages":[sample(100)],"next_from_message_id":80}),
            json!({"messages":[sample(80)],"next_from_message_id":80}),
            json!({"messages":[],"next_from_message_id":75}),
            json!({"messages":[],"next_from_message_id":0}),
        ]);
        for (anchor, cursor) in [
            (None, json!("100")),
            (Some(100), json!("80")),
            (Some(80), json!("75")),
            (Some(75), Value::Null),
        ] {
            let page = history(
                &t,
                -7,
                anchor,
                100,
                Some("music".into()),
                Some("audio".into()),
            )
            .await
            .unwrap();
            assert_eq!(page["next_before"], cursor);
        }
        assert!(matches!(
            history(&t, -7, None, 5, None, Some("unknown".into())).await,
            Err(Error::Invalid)
        ));
        let calls = t.requests.lock().unwrap();
        assert_eq!(calls[1]["@type"], "searchChatMessages");
        assert_eq!(calls[1]["filter"]["@type"], "searchMessagesFilterAudio");
        assert_eq!(calls[1]["query"], "music");
        assert_eq!(calls[1]["from_message_id"], 100);
        assert_eq!(calls[1]["limit"], 100);
    }

    #[tokio::test]
    async fn batch_resolves_each_sender_once_and_hides_unrelated_data() {
        let mut msg = sample(10);
        msg["sender_id"] = json!({"@type":"messageSenderUser","user_id":8});
        msg["reply_to"] =
            json!({"@type":"messageReplyToMessage","chat_id":-99,"message_id":12,"quote":"hidden"});
        msg["forward_info"] = json!({"origin":"hidden"});
        let mut older = msg.clone();
        older["id"] = json!(9);
        older["reply_to"] = json!({"@type":"messageReplyToMessage","chat_id":-7,"message_id":6});
        let t = Fixture::new(vec![
            json!({"messages":[msg,older]}),
            json!({"id":8,"first_name":"Alex","last_name":"Lee","phone_number":"hidden",
                "usernames":{"active_usernames":["alexlee"],"disabled_usernames":["hidden"]}}),
        ]);
        let page = history(&t, -7, None, 10, None, None).await.unwrap();
        assert_eq!(page["data"][0]["sender"]["name"], "Alex Lee");
        assert_eq!(
            page["data"][1]["sender"]["profile_url"],
            "https://t.me/alexlee?profile"
        );
        assert!(page["data"][0]["reply_to"].is_null());
        assert_eq!(page["data"][1]["reply_to"], "6");
        assert!(!page.to_string().contains("hidden"));
        assert_eq!(t.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn mismatched_chat_or_message_is_never_returned() {
        let t = Fixture::new(vec![json!({"messages":[sample(5)]}), sample(5), sample(5)]);
        assert!(matches!(
            history(&t, -8, None, 3, None, None).await,
            Err(Error::Upstream)
        ));
        assert!(matches!(message(&t, -8, 5).await, Err(Error::Upstream)));
        assert!(matches!(raw_message(&t, -7, 3).await, Err(Error::Upstream)));
    }

    #[tokio::test]
    async fn chat_metadata_never_includes_last_message_or_draft() {
        let t = Fixture::new(vec![json!({
            "id":-7,"type":{"@type":"chatTypeSupergroup","is_channel":true},"title":"Music",
            "last_message":sample(25),"draft_message":{"text":"hidden"}
        })]);
        assert_eq!(
            chat(&t, -7).await.unwrap(),
            json!({"id":"-7","title":"Music","type":"channel"})
        );
    }

    #[test]
    fn audio_links_have_no_telegram_file_ids_or_local_paths() {
        let mut raw = sample(42);
        raw["content"] = json!({
            "@type":"messageAudio","caption":{"text":"A recording"},
            "audio":{
                "title":"Live","file_name":"recording.mp3","mime_type":"audio/mpeg",
                "audio":{"id":98765,"size":999,"local":{"path":"/hidden"},
                    "remote":{"id":"hidden","unique_id":"hidden-key"}},
                "album_cover_thumbnail":{"format":{"@type":"thumbnailFormatJpeg"},
                    "file":{"id":87654,"size":100,"remote":{"unique_id":"hidden-cover"}}}
            }
        });
        let file = rendition(&raw, Download).unwrap();
        assert_eq!(file.file_id, 98765);
        assert_eq!(file.unique_id.as_deref(), Some("hidden-key"));
        assert_eq!(file.mime.as_deref(), Some("audio/mpeg"));
        let cover = rendition(&raw, Thumbnail).unwrap();
        assert_eq!(cover.size, Some(100));
        assert_eq!(cover.unique_id.as_deref(), Some("hidden-cover"));
        let public = project(&raw, None).unwrap();
        let media = &public["media"];
        assert_eq!(media["title"], "Live");
        assert_eq!(media["download_url"], "/v1/chats/-7/messages/42/media");
        assert_eq!(media["stream_url"], "/v1/chats/-7/messages/42/stream");
        assert_eq!(media["thumbnail_url"], "/v1/chats/-7/messages/42/thumbnail");
        assert_eq!(public["caption"], "A recording");
        assert!(!public.to_string().contains("hidden"));
        assert!(!public.to_string().contains("98765"));
        assert!(!public.to_string().contains("87654"));
        for flag in ["can_be_saved", "self_destruct_type", "restriction_info"] {
            let mut protected = raw.clone();
            protected[flag] = if flag == "can_be_saved" {
                json!(false)
            } else {
                json!({})
            };
            for kind in [Download, Stream, Thumbnail] {
                assert!(rendition(&protected, kind).is_none());
            }
            let redacted = project(&protected, None).unwrap();
            assert_eq!(redacted["type"], "restricted");
            assert!(redacted["caption"].is_null() && redacted["media"].is_null());
        }
    }

    #[test]
    fn photo_uses_distinct_maximum_and_minimum_sizes_independent_of_order() {
        let mut raw = sample(42);
        raw["content"] = json!({"@type":"messagePhoto","photo":{"sizes":[
            {"width":300,"height":300,"photo":{"id":9}},
            {"width":30,"height":30,"photo":{"id":5}},
            {"width":160,"height":90,"photo":{"id":7}}
        ]}});
        assert_eq!(rendition(&raw, Download).unwrap().file_id, 9);
        assert_eq!(rendition(&raw, Stream).unwrap().file_id, 9);
        assert_eq!(rendition(&raw, Thumbnail).unwrap().file_id, 5);
        assert_eq!(project(&raw, None).unwrap()["media"]["width"], 300);
        raw["content"]["photo"]["sizes"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        assert!(rendition(&raw, Thumbnail).is_none());
        assert!(project(&raw, None).unwrap()["media"]["thumbnail_url"].is_null());
    }

    #[test]
    fn voice_keeps_original_media_without_estimating_size_or_inventing_a_preview() {
        let mut raw = sample(42);
        raw["content"] = json!({"@type":"messageVoiceNote","voice_note":{
            "mime_type":"audio/ogg", "duration":32,
            "voice":{"id":8,"size":0,"expected_size":1000,"remote":{"unique_id":""}}
        }});
        let voice = rendition(&raw, Stream).unwrap();
        assert_eq!(voice.size, None);
        assert_eq!(voice.unique_id, None);
        assert_eq!(voice.mime.as_deref(), Some("audio/ogg"));
        let media = &project(&raw, None).unwrap()["media"];
        assert_eq!(media["duration"], 32);
        assert!(media["stream_url"].is_string());
        assert_eq!(media.get("thumbnail_url"), Some(&Value::Null));
    }

    #[test]
    fn document_preview_is_independent_of_download_and_never_enables_inline_documents() {
        let mut raw = sample(42);
        raw["content"] = json!({"@type":"messageDocument","document":{
            "document":{"id":5},"mime_type":"image/jpeg",
            "thumbnail":{"format":{"@type":"thumbnailFormatPng"},"file":{"id":6}}
        }});
        let media = &project(&raw, None).unwrap()["media"];
        assert!(media["download_url"].is_string());
        assert_eq!(media.get("stream_url"), Some(&Value::Null));
        assert!(media["thumbnail_url"].is_string());
        assert!(rendition(&raw, Stream).is_none());
        assert_eq!(rendition(&raw, Download).unwrap().file_id, 5);
        let preview = rendition(&raw, Thumbnail).unwrap();
        assert_eq!(preview.file_id, 6);
        assert_eq!(preview.mime.as_deref(), Some("image/png"));
        raw["content"]["document"]["thumbnail"]["file"]["id"] = json!(5);
        assert!(rendition(&raw, Thumbnail).is_none());
    }

    #[test]
    fn video_and_animations_use_image_previews_or_cover_photos() {
        let mut raw = sample(42);
        for (kind, container, field) in [
            ("messageVideoNote", "video_note", "video"),
            ("messageAnimation", "animation", "animation"),
            ("messageVideo", "video", "video"),
        ] {
            raw["content"] = json!({"@type":kind, container:{
                field:{"id":5},
                "thumbnail":{"format":{"@type":"thumbnailFormatJpeg"},"file":{"id":6}}
            }});
            assert_eq!(rendition(&raw, Stream).unwrap().file_id, 5);
            assert_eq!(rendition(&raw, Thumbnail).unwrap().file_id, 6);
            raw["content"][container]["thumbnail"]["format"]["@type"] =
                json!("thumbnailFormatMpeg4");
            assert!(rendition(&raw, Thumbnail).is_none());
        }
        raw["content"]["cover"] = json!({"sizes":[{"width":80,"height":60,"photo":{"id":7}}]});
        assert_eq!(rendition(&raw, Thumbnail).unwrap().file_id, 7);
    }

    #[test]
    fn external_album_covers_are_selected_by_size_only_when_needed() {
        let mut raw = sample(42);
        let cover = |id, width| {
            json!({"format":{"@type":"thumbnailFormatJpeg"},
            "file":{"id":id}, "width":width, "height":width})
        };
        raw["content"] = json!({"@type":"messageAudio","audio":{
            "audio":{"id":8}, "external_album_covers":[cover(1,500),cover(2,100)]
        }});
        assert_eq!(rendition(&raw, Thumbnail).unwrap().file_id, 2);
        raw["content"]["audio"]["album_cover_thumbnail"] = cover(3, 300);
        assert_eq!(rendition(&raw, Thumbnail).unwrap().file_id, 3);
    }
}
