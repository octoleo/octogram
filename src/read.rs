//! The public read model is a projection, never a serialized TDLib object.
//! In particular, chat previews, quoted messages, local paths, remote file IDs,
//! contact details and arbitrary entity payloads stay inside OctoGram.
use crate::{call, Error, Telegram};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub async fn chat(t: &dyn Telegram, id: i64) -> Result<Value, Error> {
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

/// Never export content whose preservation Telegram restricts. Missing
/// permission information also fails closed.
pub fn restricted(raw: &Value) -> bool {
    raw["can_be_saved"] != true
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
    let media = media_parts(content);
    let kind = if protected {
        "restricted"
    } else if content["@type"] == "messageText" {
        "text"
    } else {
        media.map_or("other", |(kind, _, _)| kind)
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
    Ok(json!({
        "id":id.to_string(), "chat_id":chat_id.to_string(), "type":kind,
        "date":raw["date"].as_i64(), "edit_date":raw["edit_date"].as_i64(),
        "outgoing":raw["is_outgoing"].as_bool(), "reply_to":reply_to,
        "sender":sender, "topic_id":topic_id,
        "author_signature":raw["author_signature"].as_str().filter(|s| !s.is_empty() && !protected),
        "text":content["text"]["text"].as_str(), "caption":content["caption"]["text"].as_str(),
        "media":media.map(|(_, item, file)| json!({
            "size":file["size"].as_i64(), "file_name":item["file_name"].as_str(),
            "mime_type":item["mime_type"].as_str(), "duration":item["duration"].as_i64(),
            "height":item["height"].as_i64(), "width":item["width"].as_i64(),
            "title":item["title"].as_str(), "performer":item["performer"].as_str()
        }))
    }))
}

// Metadata and the actual download always refer to the same rendition.
fn media_parts(content: &Value) -> Option<(&'static str, &Value, &Value)> {
    let (kind, container, field) = match content["@type"].as_str()? {
        "messageAudio" => ("audio", "audio", "audio"),
        "messageDocument" => ("document", "document", "document"),
        "messageVideo" => ("video", "video", "video"),
        "messageVoiceNote" => ("voice", "voice_note", "voice"),
        "messageVideoNote" => ("video_note", "video_note", "video"),
        "messageAnimation" => ("animation", "animation", "animation"),
        "messagePhoto" => {
            let best = largest_photo(&content["photo"])?;
            return Some(("photo", best, &best["photo"]));
        }
        _ => return None,
    };
    let item = &content[container];
    Some((kind, item, &item[field]))
}

pub(crate) fn largest_photo(photo: &Value) -> Option<&Value> {
    photo["sizes"].as_array()?.iter().max_by_key(|v| {
        v["width"]
            .as_u64()
            .unwrap_or(0)
            .saturating_mul(v["height"].as_u64().unwrap_or(0))
    })
}

pub fn media_file(raw: &Value) -> Option<i64> {
    if restricted(raw) {
        return None;
    }
    attachment_id(&raw["content"])
}

pub(crate) fn attachment_id(content: &Value) -> Option<i64> {
    media_parts(content)?.2["id"].as_i64().filter(|id| *id > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn downloadable_media_has_no_path_or_file_id_in_the_api() {
        let mut raw = sample(42);
        raw["content"] = json!({
            "@type":"messageAudio","caption":{"text":"A recording"},
            "audio":{"title":"Live","file_name":"recording.mp3","audio":{
                "id":98765,"size":999,"local":{"path":"/hidden"},"remote":{"id":"hidden"}
            }}
        });
        assert_eq!(media_file(&raw), Some(98765));
        let public = project(&raw, None).unwrap();
        assert_eq!(public["media"]["title"], "Live");
        assert_eq!(public["caption"], "A recording");
        assert!(!public.to_string().contains("hidden"));
        assert!(!public.to_string().contains("98765"));
        for flag in ["can_be_saved", "self_destruct_type", "restriction_info"] {
            let mut protected = raw.clone();
            protected[flag] = if flag == "can_be_saved" {
                json!(false)
            } else {
                json!({})
            };
            assert_eq!(media_file(&protected), None);
            let redacted = project(&protected, None).unwrap();
            assert_eq!(redacted["type"], "restricted");
            assert!(redacted["caption"].is_null() && redacted["media"].is_null());
        }
    }

    #[test]
    fn photo_uses_highest_resolution_independent_of_order() {
        let mut raw = sample(42);
        raw["content"] = json!({"@type":"messagePhoto","photo":{"sizes":[
            {"width":300,"height":300,"photo":{"id":9}},
            {"width":30,"height":30,"photo":{"id":5}}
        ]}});
        assert_eq!(media_file(&raw), Some(9));
        assert_eq!(project(&raw, None).unwrap()["media"]["width"], 300);
    }
}
