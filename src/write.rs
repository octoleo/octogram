//! Mutations are deliberately typed. No caller can supply raw TDLib objects,
//! another chat as a reply target, a file identifier, a path or a paid send.
use crate::{call, Error, Telegram};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::{sync::broadcast, time::timeout};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    text: String,
    reply_to: Option<String>,
    topic_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Settings {
    Title(String),
    Description(String),
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Member {
    Ban {},
    Unban {},
}

impl Member {
    pub fn is_ban(&self) -> bool {
        matches!(self, Self::Ban {})
    }
}

fn valid_id(id: i64) -> bool {
    (1..(1_i64 << 53)).contains(&id)
}

fn decimal(s: &str) -> Result<i64, Error> {
    s.parse::<i64>()
        .ok()
        .filter(|n| valid_id(*n) && n.to_string() == s)
        .ok_or(Error::Invalid)
}

fn formatted(text: &str, max: usize) -> Result<Value, Error> {
    if text.contains('\0') || text.chars().count() > max {
        return Err(Error::Invalid);
    }
    Ok(json!({"@type":"formattedText","text":text,"entities":[]}))
}

fn text_content(text: &str) -> Result<Value, Error> {
    if text.trim().is_empty() {
        return Err(Error::Invalid);
    }
    Ok(json!({
        "@type":"inputMessageText",
        "text":formatted(text, 4096)?,
        "link_preview_options":{"@type":"linkPreviewOptions","is_disabled":true},
        "clear_draft":false
    }))
}

pub async fn send(t: &dyn Telegram, id: i64, body: Send) -> Result<Value, Error> {
    let reply = body.reply_to.as_deref().map(decimal).transpose()?;
    let topic = body
        .topic_id
        .as_deref()
        .map(decimal)
        .transpose()?
        .map(i32::try_from)
        .transpose()
        .map_err(|_| Error::Invalid)?;
    deliver(t, id, text_content(&body.text)?, reply, topic).await
}

/// The handler owns the private staged file until delivery completes.
pub async fn upload(
    t: &dyn Telegram,
    id: i64,
    path: &Path,
    kind: &str,
    caption: &str,
    reply_to: Option<i64>,
) -> Result<Value, Error> {
    let file = json!({"@type":"inputFileLocal","path":path.to_str().ok_or(Error::Invalid)?});
    let mut content = match kind {
        "document" => json!({"@type":"inputMessageDocument","document":{
            "@type":"inputDocument","document":file,"disable_content_type_detection":true
        }}),
        "audio" => json!({"@type":"inputMessageAudio","audio":{"@type":"inputAudio","audio":file}}),
        "photo" => json!({"@type":"inputMessagePhoto","photo":{"@type":"inputPhoto","photo":file}}),
        "video" => json!({"@type":"inputMessageVideo","video":{"@type":"inputVideo","video":file}}),
        _ => return Err(Error::Invalid),
    };
    content["caption"] = formatted(caption, 1024)?;
    deliver(t, id, content, reply_to, None).await
}

fn message_id(chat: i64, msg: &Value) -> Result<i64, Error> {
    if msg["@type"] != "message" || msg["chat_id"].as_i64() != Some(chat) {
        return Err(Error::Upstream);
    }
    msg["id"]
        .as_i64()
        .filter(|n| valid_id(*n))
        .ok_or(Error::Upstream)
}

fn receipt(chat: i64, msg: &Value) -> Result<Value, Error> {
    if !msg["sending_state"].is_null() {
        return Err(Error::Upstream);
    }
    Ok(json!({"chat_id":chat.to_string(), "id":message_id(chat, msg)?.to_string()}))
}

/// Resolve the target first. TDLib can otherwise silently ignore a reply
/// or treat a request to revoke a message as a local-only deletion.
async fn target(t: &dyn Telegram, chat: i64, mid: i64, permission: &str) -> Result<Value, Error> {
    let message = crate::read::raw_message(t, chat, mid).await?;
    let properties = call(
        t,
        json!({
            "@type":"getMessageProperties", "chat_id":chat, "message_id":mid
        }),
    )
    .await?;
    if properties[permission] != true {
        return Err(Error::Forbidden);
    }
    Ok(message)
}

async fn deliver(
    t: &dyn Telegram,
    chat: i64,
    content: Value,
    reply_to: Option<i64>,
    topic: Option<i32>,
) -> Result<Value, Error> {
    let topic = if let Some(mid) = reply_to {
        let message = target(t, chat, mid, "can_be_replied").await?;
        if !message["ephemeral_content"].is_null() {
            return Err(Error::Invalid);
        }
        let parent = &message["topic_id"];
        if let Some(tid) = topic {
            if parent["@type"] != "messageTopicForum" || parent["forum_topic_id"] != tid {
                return Err(Error::Invalid);
            }
        }
        // Use TDLib's own topic descriptor for a reply, including media.
        Some(parent.clone())
    } else {
        topic.map(|tid| json!({"@type":"messageTopicForum","forum_topic_id":tid}))
    };
    let reply = reply_to.map(|mid| json!({"@type":"inputMessageReplyToMessage","message_id":mid}));
    // An update can arrive before the request future wakes up.
    let updates = t.subscribe();
    let msg = call(
        t,
        json!({
            "@type":"sendMessage", "chat_id":chat, "topic_id":topic, "reply_to":reply,
            "input_message_content":content
        }),
    )
    .await?;
    let pending_id = message_id(chat, &msg)?;
    if msg["sending_state"].is_null() {
        return receipt(chat, &msg);
    }
    if msg["sending_state"]["@type"] != "messageSendingStatePending" {
        return Err(Error::Upstream);
    }
    // Never retry: loss of the final event leaves delivery indeterminate.
    timeout(
        Duration::from_secs(120),
        wait_for_send(updates, chat, pending_id),
    )
    .await
    .map_err(|_| Error::Unavailable)?
}

async fn wait_for_send(
    mut updates: broadcast::Receiver<Value>,
    chat: i64,
    pending_id: i64,
) -> Result<Value, Error> {
    loop {
        let update = updates.recv().await.map_err(|_| Error::Unavailable)?;
        let msg = &update["message"];
        match update["@type"].as_str() {
            Some("updateMessageSendSucceeded" | "updateMessageSendFailed")
                if msg["chat_id"].as_i64() == Some(chat)
                    && update["old_message_id"].as_i64() == Some(pending_id) =>
            {
                if update["@type"] == "updateMessageSendFailed" {
                    return Err(Error::Upstream);
                }
                return receipt(chat, msg);
            }
            Some("updateDeleteMessages")
                if update["chat_id"].as_i64() == Some(chat)
                    && update["is_permanent"] == true
                    && update["message_ids"].as_array().is_some_and(|ids| {
                        ids.iter().any(|mid| mid.as_i64() == Some(pending_id))
                    }) =>
            {
                return Err(Error::Upstream);
            }
            _ => {}
        }
    }
}

pub async fn edit(t: &dyn Telegram, id: i64, mid: i64, body: Edit) -> Result<Value, Error> {
    let content = text_content(&body.text)?;
    target(t, id, mid, "can_be_edited").await?;
    let msg = call(
        t,
        json!({
            "@type":"editMessageText", "chat_id":id, "message_id":mid,
            "input_message_content":content
        }),
    )
    .await?;
    if msg["id"].as_i64() != Some(mid) {
        return Err(Error::Upstream);
    }
    receipt(id, &msg)
}

async fn expect_ok(t: &dyn Telegram, request: Value) -> Result<(), Error> {
    if call(t, request).await?["@type"] != "ok" {
        return Err(Error::Upstream);
    }
    Ok(())
}

pub async fn delete(t: &dyn Telegram, id: i64, mid: i64) -> Result<(), Error> {
    target(t, id, mid, "can_be_deleted_for_all_users").await?;
    expect_ok(
        t,
        json!({
            "@type":"deleteMessages","chat_id":id,"message_ids":[mid],"revoke":true
        }),
    )
    .await
}

pub async fn settings(t: &dyn Telegram, id: i64, body: Settings) -> Result<(), Error> {
    // One field per request avoids partially applying two independent changes.
    let request = match body {
        Settings::Title(s)
            if !s.trim().is_empty() && s.chars().count() <= 128 && !s.contains('\0') =>
        {
            json!({"@type":"setChatTitle","chat_id":id,"title":s})
        }
        Settings::Description(s) if s.chars().count() <= 255 && !s.contains('\0') => {
            json!({"@type":"setChatDescription","chat_id":id,"description":s})
        }
        _ => return Err(Error::Invalid),
    };
    expect_ok(t, request).await
}

pub async fn member(t: &dyn Telegram, id: i64, user: i64, body: Member) -> Result<(), Error> {
    if !valid_id(user) {
        return Err(Error::Invalid);
    }
    let member = json!({"@type":"messageSenderUser","user_id":user});
    let request = match body {
        Member::Ban {} => json!({
            "@type":"banChatMember","chat_id":id,"member_id":member,
            "banned_until_date":0,"revoke_messages":false
        }),
        Member::Unban {} => {
            // Applying "left" to a current member would kick them.
            let current = call(
                t,
                json!({
                    "@type":"getChatMember","chat_id":id,"member_id":member
                }),
            )
            .await?;
            if current["status"]["@type"] != "chatMemberStatusBanned" {
                return Err(Error::Invalid);
            }
            json!({
                "@type":"setChatMemberStatus","chat_id":id,"member_id":member,
                "status":{"@type":"chatMemberStatusLeft"}
            })
        }
    };
    expect_ok(t, request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        events: broadcast::Sender<Value>,
        handler: fn(Value, &broadcast::Sender<Value>) -> Value,
    }

    impl Fake {
        fn new(handler: fn(Value, &broadcast::Sender<Value>) -> Value) -> Self {
            Self {
                events: broadcast::channel(16).0,
                handler,
            }
        }
    }

    #[async_trait::async_trait]
    impl Telegram for Fake {
        async fn request(&self, v: Value) -> anyhow::Result<Value> {
            Ok((self.handler)(v, &self.events))
        }

        fn subscribe(&self) -> broadcast::Receiver<Value> {
            self.events.subscribe()
        }

        fn is_ready(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn cannot_supply_arbitrary_requests_or_change_target() {
        assert!(serde_json::from_value::<Send>(json!({"text":"x","chat_id":1})).is_err());
        assert!(serde_json::from_value::<Edit>(json!({"text":"x","@type":"deleteChat"})).is_err());
        assert!(
            serde_json::from_value::<Settings>(json!({"title":"x","description":"y"})).is_err()
        );
        assert!(serde_json::from_value::<Member>(json!({"action":"ban","user_id":123})).is_err());
        let t = Fake::new(|_, _| panic!("invalid input reached Telegram"));
        for raw in [
            json!({"text":"  "}),
            json!({"text":"z".repeat(4097)}),
            json!({"text":"hello","reply_to":"0"}),
            json!({"text":"hi","topic_id":"2147483648"}),
        ] {
            let body = serde_json::from_value(raw).unwrap();
            assert!(matches!(send(&t, -20, body).await, Err(Error::Invalid)));
        }
        assert!(matches!(
            settings(&t, -20, Settings::Title(" ".into())).await,
            Err(Error::Invalid)
        ));
    }

    #[tokio::test]
    async fn sending_waits_for_matching_final_id_even_if_update_precedes_response() {
        let t = Fake::new(|request, events| {
            assert_eq!(request["chat_id"], -20);
            if request["@type"] == "getMessage" {
                return json!({"id":9,"chat_id":-20,"topic_id":{"@type":"messageTopicForum","forum_topic_id":8}});
            }
            if request["@type"] == "getMessageProperties" {
                assert_eq!(request["message_id"], 9);
                return json!({"can_be_replied":true});
            }
            assert_eq!(request["topic_id"]["forum_topic_id"], 8);
            assert_eq!(request["reply_to"]["message_id"], 9);
            assert_eq!(request["input_message_content"]["text"]["text"], "hi");
            // Neither acknowledging the packet nor an unrelated delivery proves success.
            events
                .send(json!({"@type":"updateMessageSendAcknowledged","chat_id":-20,"message_id":6}))
                .unwrap();
            for (chat, old, id) in [(-21, 6, 10), (-20, 5, 11), (-20, 6, 12)] {
                events
                    .send(json!({
                        "@type":"updateMessageSendSucceeded","old_message_id":old,
                        "message":{"@type":"message","chat_id":chat,"id":id,"text":"private"}
                    }))
                    .unwrap();
            }
            json!({"@type":"message","id":6,"chat_id":-20,
                "sending_state":{"@type":"messageSendingStatePending"}})
        });
        let body =
            serde_json::from_value(json!({"text":"hi","topic_id":"8","reply_to":"9"})).unwrap();
        let result = timeout(Duration::from_secs(1), send(&t, -20, body))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, json!({"chat_id":"-20","id":"12"}));
    }

    #[tokio::test]
    async fn invalid_replies_and_local_only_deletions_never_reach_mutations() {
        let t = Fake::new(|request, _| {
            let mid = request["message_id"].as_i64().unwrap();
            match request["@type"].as_str().unwrap() {
                "getMessage" if mid == 1 => json!({"@type":"error","code":404}),
                "getMessage" => {
                    json!({"id":mid,"chat_id":-20,"topic_id":{"@type":"messageTopicForum","forum_topic_id":8}})
                }
                "getMessageProperties" => {
                    json!({"can_be_replied":mid!=2,"can_be_deleted_for_all_users":false})
                }
                _ => panic!("unexpected mutation"),
            }
        });
        for mid in [1, 2, 3] {
            let body = Send {
                text: "reply".into(),
                reply_to: Some(mid.to_string()),
                topic_id: Some("9".into()),
            };
            assert!(send(&t, -20, body).await.is_err());
        }
        assert_eq!(delete(&t, -20, 3).await, Err(Error::Forbidden));
    }

    #[tokio::test]
    async fn failed_and_lost_updates_are_never_successful() {
        for event in [
            json!({"@type":"updateMessageSendFailed","old_message_id":6,
                   "message":{"chat_id":-20,"id":7}}),
            json!({"@type":"updateDeleteMessages","chat_id":-20,"message_ids":[6],"is_permanent":true}),
        ] {
            let (tx, rx) = broadcast::channel(1);
            tx.send(event).unwrap();
            drop(tx);
            assert!(matches!(
                wait_for_send(rx, -20, 6).await,
                Err(Error::Upstream)
            ));
        }
        let (tx, rx) = broadcast::channel(1);
        drop(tx);
        assert!(matches!(
            wait_for_send(rx, -20, 6).await,
            Err(Error::Unavailable)
        ));
    }

    #[tokio::test]
    async fn local_files_use_typed_media_objects() {
        let t = Fake::new(|request, _| {
            let content = &request["input_message_content"];
            let kind = content["@type"]
                .as_str()
                .unwrap()
                .strip_prefix("inputMessage")
                .unwrap();
            let field = kind.to_ascii_lowercase();
            assert_eq!(content[&field]["@type"], format!("input{kind}"));
            assert_eq!(
                content[&field][&field],
                json!({"@type":"inputFileLocal","path":"/private/upload"})
            );
            assert_eq!(content["caption"]["text"], "a caption");
            json!({"@type":"message","id":123,"chat_id":-20})
        });
        for kind in ["document", "audio", "video", "photo"] {
            let result = upload(
                &t,
                -20,
                Path::new("/private/upload"),
                kind,
                "a caption",
                None,
            )
            .await
            .unwrap();
            assert_eq!(result, json!({"chat_id":"-20","id":"123"}));
        }
    }

    #[tokio::test]
    async fn edit_delete_and_admin_calls_use_the_exact_chat_and_user() {
        let t = Fake::new(|r, _| {
            assert_eq!(r["chat_id"], -20);
            match r["@type"].as_str().unwrap() {
                "getMessage" => return json!({"id":88,"chat_id":-20}),
                "getMessageProperties" => {
                    return json!({"can_be_deleted_for_all_users":true,"can_be_edited":true})
                }
                "editMessageText" => {
                    assert_eq!(r["message_id"], 88);
                    assert_eq!(r["input_message_content"]["text"]["text"], "updated");
                    return json!({"@type":"message","id":88,"chat_id":-20,"private":"hidden"});
                }
                "deleteMessages" => {
                    assert_eq!(r["message_ids"], json!([88]));
                    assert_eq!(r["revoke"], true);
                }
                "setChatTitle" => assert_eq!(r["title"], "New title"),
                "setChatDescription" => assert_eq!(r["description"], ""),
                "banChatMember" => {
                    assert_eq!(r["member_id"]["user_id"], 123);
                    assert_eq!(r["revoke_messages"], false);
                }
                "getChatMember" => {
                    assert_eq!(r["member_id"]["user_id"], 123);
                    return json!({"@type":"chatMember","status":{"@type":"chatMemberStatusBanned"}});
                }
                "setChatMemberStatus" => {
                    assert_eq!(r["member_id"]["user_id"], 123);
                    assert_eq!(r["status"]["@type"], "chatMemberStatusLeft");
                }
                _ => panic!("unexpected mutation"),
            }
            json!({"@type":"ok"})
        });
        let change = Edit {
            text: "updated".into(),
        };
        assert_eq!(
            edit(&t, -20, 88, change).await.unwrap(),
            json!({"id":"88","chat_id":"-20"})
        );
        delete(&t, -20, 88).await.unwrap();
        for payload in [json!({"title":"New title"}), json!({"description":""})] {
            settings(&t, -20, serde_json::from_value(payload).unwrap())
                .await
                .unwrap();
        }
        for action in ["ban", "unban"] {
            let body: Member = serde_json::from_value(json!({"action":action})).unwrap();
            assert_eq!(body.is_ban(), action == "ban");
            member(&t, -20, 123, body).await.unwrap();
        }
    }

    #[tokio::test]
    async fn unban_cannot_remove_an_existing_member() {
        let t = Fake::new(|r, _| {
            assert_eq!(r["@type"], "getChatMember");
            json!({"@type":"chatMember","status":{"@type":"chatMemberStatusMember"}})
        });
        let action = serde_json::from_value(json!({"action":"unban"})).unwrap();
        assert!(matches!(
            member(&t, -20, 123, action).await,
            Err(Error::Invalid)
        ));
    }
}
