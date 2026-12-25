//! Mutations are deliberately typed. No caller can supply raw TDLib objects,
//! another chat as a reply target, a file identifier, a path or a paid send.
use crate::{call, Error, Telegram};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{sync::broadcast, time::timeout};

mod content;
pub mod forward;
mod rich;
mod upload;

pub use upload::{album, upload, Upload};

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Format {
    #[default]
    Plain,
    Html,
    MarkdownV2,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    text: Option<String>,
    content: Option<content::Content>,
    #[serde(default)]
    format: Format,
    #[serde(default)]
    link_preview: bool,
    buttons: Option<rich::Rows>,
    reply_to: Option<String>,
    topic_id: Option<String>,
    #[serde(default)]
    silent: bool,
    effect_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    text: String,
    #[serde(default)]
    format: Format,
    #[serde(default)]
    link_preview: bool,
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

pub(crate) fn decimal(s: &str) -> Result<i64, Error> {
    s.parse::<i64>()
        .ok()
        .filter(|n| valid_id(*n) && n.to_string() == s)
        .ok_or(Error::Invalid)
}

fn bounded(text: &str, max: usize) -> Result<&str, Error> {
    if text.contains('\0') || text.chars().count() > max {
        return Err(Error::Invalid);
    }
    Ok(text)
}

fn required(text: &str, max: usize) -> Result<&str, Error> {
    if text.trim().is_empty() {
        return Err(Error::Invalid);
    }
    bounded(text, max)
}

fn formatted(text: &str, max: usize) -> Result<Value, Error> {
    Ok(json!({"@type":"formattedText","text":bounded(text, max)?,"entities":[]}))
}

async fn parse(t: &dyn Telegram, text: &str, format: Format, max: usize) -> Result<Value, Error> {
    let mode = match format {
        Format::Plain => return formatted(text, max),
        Format::Html => json!({"@type":"textParseModeHTML"}),
        Format::MarkdownV2 => json!({"@type":"textParseModeMarkdown","version":2}),
    };
    let parsed = call(
        t,
        json!({
            "@type":"parseTextEntities","text":required(text,max)?,"parse_mode":mode
        }),
    )
    .await?;
    if parsed["@type"] != "formattedText" {
        return Err(Error::Upstream);
    }
    let text = required(parsed["text"].as_str().ok_or(Error::Upstream)?, max)?;
    Ok(json!({"@type":"formattedText","text":text,"entities":parsed["entities"]}))
}

async fn text_content(
    t: &dyn Telegram,
    text: &str,
    format: Format,
    preview: bool,
) -> Result<Value, Error> {
    let text = parse(t, required(text, 4096)?, format, 4096).await?;
    Ok(json!({
        "@type":"inputMessageText","text":text,
        "link_preview_options":{"@type":"linkPreviewOptions","is_disabled":!preview},
        "clear_draft":false
    }))
}

struct Delivery {
    reply: Option<i64>,
    topic: Option<i32>,
    options: Value,
}

impl Delivery {
    fn new(
        reply: Option<&str>,
        topic: Option<&str>,
        silent: bool,
        effect: Option<&str>,
    ) -> Result<Self, Error> {
        let reply = reply.map(decimal).transpose()?;
        let topic = topic
            .map(decimal)
            .transpose()?
            .map(i32::try_from)
            .transpose()
            .map_err(|_| Error::Invalid)?;
        let mut options = json!({"@type":"messageSendOptions","disable_notification":silent});
        if let Some(id) = effect {
            if !id
                .parse::<i64>()
                .is_ok_and(|n| n > 0 && n.to_string() == id)
            {
                return Err(Error::Invalid);
            }
            options["effect_id"] = json!(id);
        }
        Ok(Self {
            reply,
            topic,
            options,
        })
    }
}

pub async fn send(t: &dyn Telegram, id: i64, body: Send) -> Result<Value, Error> {
    let delivery = Delivery::new(
        body.reply_to.as_deref(),
        body.topic_id.as_deref(),
        body.silent,
        body.effect_id.as_deref(),
    )?;
    let plain = body.format == Format::Plain && !body.link_preview;
    let content = match (body.text, body.content, body.buttons) {
        (Some(text), None, None) => text_content(t, &text, body.format, body.link_preview).await?,
        (Some(text), None, Some(rows)) if plain => {
            rich::message(vec![rich::paragraph(&text)?], Some(rows))?
        }
        (None, Some(content), buttons) if plain => content.build(buttons)?,
        _ => return Err(Error::Invalid),
    };
    deliver(t, id, content, delivery).await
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

async fn prepare(t: &dyn Telegram, chat: i64, delivery: Delivery) -> Result<Value, Error> {
    let Delivery {
        reply: reply_to,
        topic,
        options,
    } = delivery;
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
    Ok(json!({"chat_id":chat,"topic_id":topic,"reply_to":reply,"options":options}))
}

async fn deliver(
    t: &dyn Telegram,
    chat: i64,
    content: Value,
    delivery: Delivery,
) -> Result<Value, Error> {
    let mut request = prepare(t, chat, delivery).await?;
    request["@type"] = json!("sendMessage");
    request["input_message_content"] = content;
    // An update can arrive before the request future wakes up.
    let updates = t.subscribe();
    let msg = call(t, request).await?;
    confirm(updates, chat, &msg).await
}

async fn confirm(
    updates: broadcast::Receiver<Value>,
    chat: i64,
    msg: &Value,
) -> Result<Value, Error> {
    let pending_id = message_id(chat, msg)?;
    if msg["sending_state"].is_null() {
        return receipt(chat, msg);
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
    let content = text_content(t, &body.text, body.format, body.link_preview).await?;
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
            let body = serde_json::from_value(
                json!({"text":"reply","reply_to":mid.to_string(),"topic_id":"9"}),
            )
            .unwrap();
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
                std::path::Path::new("/private/upload"),
                Upload {
                    kind: Some(kind.to_owned()),
                    caption: Some("a caption".into()),
                    ..Default::default()
                },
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
        let change = serde_json::from_value(json!({"text":"updated"})).unwrap();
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

    #[tokio::test]
    async fn formatted_messages_use_tdlib_entities_and_send_options() {
        let t = Fake::new(|r, _| {
            if r["@type"] == "parseTextEntities" {
                match r["text"].as_str().unwrap() {
                    "<b>Hi</b>" => assert_eq!(r["parse_mode"]["@type"], "textParseModeHTML"),
                    "*Hi*" => assert_eq!(
                        r["parse_mode"],
                        json!({"@type":"textParseModeMarkdown","version":2})
                    ),
                    _ => panic!("unrecognized input"),
                }
                return json!({"@type":"formattedText","text":"Hi","entities":[
                    {"@type":"textEntity","offset":0,"length":2,"type":{"@type":"textEntityTypeBold"}}
                ]});
            }
            assert_eq!(r["@type"], "sendMessage");
            assert_eq!(r["chat_id"], 7);
            assert_eq!(
                r["options"],
                json!({"@type":"messageSendOptions","disable_notification":true,"effect_id":"910000000000000001"})
            );
            let msg = &r["input_message_content"];
            assert_eq!(msg["text"]["text"], "Hi");
            assert_eq!(
                msg["text"]["entities"][0]["type"]["@type"],
                "textEntityTypeBold"
            );
            assert_eq!(msg["link_preview_options"]["is_disabled"], false);
            json!({"@type":"message","id":42,"chat_id":7})
        });
        for (format, text) in [("html", "<b>Hi</b>"), ("markdown_v2", "*Hi*")] {
            let send_body = serde_json::from_value(json!({"text":text,"format":format,
                "silent":true,"effect_id":"910000000000000001","link_preview":true}))
            .unwrap();
            send(&t, 7, send_body).await.unwrap();
        }
    }

    #[tokio::test]
    async fn regular_user_actions_use_rich_blocks_instead_of_reply_markup() {
        let t = Fake::new(|r, _| {
            assert_eq!(r["@type"], "sendMessage");
            assert!(r.get("reply_markup").is_none());
            assert_eq!(r["chat_id"], -20);
            let msg = &r["input_message_content"];
            assert_eq!(msg["@type"], "inputMessageRichMessage");
            let source = &msg["message"]["source"];
            assert_eq!(source["@type"], "richMessageSourceBlocks");
            assert_eq!(source["blocks"][0]["text"]["text"], "Hello");
            assert_eq!(source["blocks"][1]["@type"], "inputPageBlockButtonRow");
            let row = &source["blocks"][1]["buttons"];
            assert_eq!(
                row[0]["type"],
                json!({"@type":"inlineKeyboardButtonTypeUrl","url":"https://example.org/"})
            );
            assert_eq!(row[0]["style"]["@type"], "buttonStylePrimary");
            assert_eq!(
                row[1]["type"],
                json!({"@type":"inlineKeyboardButtonTypeCopyText","text":"code"})
            );
            assert_eq!(
                row[2]["type"],
                json!({"@type":"inlineKeyboardButtonTypeUser","user_id":1234})
            );
            json!({"@type":"message","id":35,"chat_id":-20})
        });
        for mut body in [
            json!({"text":"Hello"}),
            json!({"content":{"type":"rich","blocks":[{"type":"heading","size":1,"text":"Hello"}]}}),
        ] {
            body["buttons"] = json!([[
                {"text":"Go","url":"https://example.org","style":"primary"},
                {"text":"Copy","copy_text":"code"},
                {"text":"Profile","user_id":"1234"}
            ]]);
            send(&t, -20, serde_json::from_value(body).unwrap())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn typed_content_reaches_only_the_selected_chat() {
        let t = Fake::new(|r, _| {
            assert_eq!(r["@type"], "sendMessage");
            assert_eq!(r["chat_id"], -20);
            assert_eq!(r["topic_id"]["forum_topic_id"], 7);
            let c = &r["input_message_content"];
            match c["@type"].as_str().unwrap() {
                "inputMessagePoll" => {
                    assert_eq!(c["question"]["text"], "Q");
                    assert_eq!(c["options"][1]["text"]["text"], "B");
                    assert_eq!(c["type"]["@type"], "inputPollTypeQuiz");
                    assert_eq!(c["type"]["correct_option_ids"], json!([1]));
                    assert_eq!(c["is_anonymous"], true);
                }
                "inputMessageLocation" => assert_eq!(c["location"]["latitude"], 20.0),
                "inputMessageLiveLocation" => assert_eq!(c["location"]["live_period"], 60),
                "inputMessageVenue" => assert_eq!(c["venue"]["title"], "Hall"),
                "inputMessageContact" => assert_eq!(c["contact"]["first_name"], "Name"),
                "inputMessageDice" => assert_eq!(c["emoji"], "🎲"),
                "inputMessageChecklist" => assert_eq!(c["checklist"]["tasks"][0]["id"], 1),
                "inputMessageGame" => assert_eq!(c["game_short_name"], "game_1"),
                _ => panic!("unexpected content"),
            }
            json!({"@type":"message","id":35,"chat_id":-20})
        });
        for content in [
            json!({"type":"poll","question":"Q","options":["A","B"],"correct_option_ids":[1]}),
            json!({"type":"location","latitude":20,"longitude":30}),
            json!({"type":"location","latitude":20,"longitude":30,"live_period":60}),
            json!({"type":"venue","title":"Hall","address":"Street","latitude":20,"longitude":30}),
            json!({"type":"contact","phone_number":"+1234","first_name":"Name"}),
            json!({"type":"dice","emoji":"🎲"}),
            json!({"type":"checklist","title":"Tasks","tasks":["Go"]}),
            json!({"type":"game","bot_user_id":"123","short_name":"game_1"}),
        ] {
            let body = serde_json::from_value(json!({"content":content,"topic_id":"7"})).unwrap();
            send(&t, -20, body).await.unwrap();
        }
    }

    #[tokio::test]
    async fn invalid_content_and_bot_only_actions_do_not_send() {
        let t = Fake::new(|_, _| panic!("invalid request reached Telegram"));
        for body in [
            json!({"content":{"type":"forwarded","from_chat_id":4,"message_id":9}}),
            json!({"content":{"type":"contact","phone_number":"123","first_name":"N","user_id":9}}),
            json!({"text":"Go","buttons":[[{"text":"Go","callback_data":"not-allowed"}]]}),
            json!({"text":"Go","options":{"paid_message_star_count":1}}),
        ] {
            assert!(serde_json::from_value::<Send>(body).is_err());
        }
        for body in [
            json!({}),
            json!({"text":"X","content":{"type":"dice","emoji":"🎲"}}),
            json!({"text":"X","buttons":[[{"text":"Go","url":"file:///not-a-url"}]]}),
            json!({"text":"X","buttons":[[{"text":"Go","url":"https://example.org","copy_text":"X"}]]}),
            json!({"content":{"type":"location","latitude":91,"longitude":0}}),
            json!({"content":{"type":"poll","question":"Q","options":["A","B"],"correct_option_ids":[2]}}),
            json!({"content":{"type":"rich","blocks":[]}}),
            json!({"content":{"type":"checklist","title":"T","tasks":["X\nY"]}}),
        ] {
            assert_eq!(
                send(&t, -20, serde_json::from_value(body).unwrap()).await,
                Err(Error::Invalid)
            );
        }
    }

    #[tokio::test]
    async fn additional_uploads_keep_the_private_path_and_validate_each_kind() {
        let t = Fake::new(|r, _| {
            assert_eq!(r["chat_id"], -20);
            assert_eq!(r["topic_id"]["forum_topic_id"], 7);
            let c = &r["input_message_content"];
            let file = match c["@type"].as_str().unwrap() {
                "inputMessageVideoNote" => &c["video_note"]["video_note"],
                "inputMessageVoiceNote" => &c["voice_note"]["voice_note"],
                "inputMessageSticker" => &c["sticker"]["sticker"],
                "inputMessageAnimation" => &c["animation"]["animation"],
                "inputMessageRichMessage" => {
                    let blocks = &c["message"]["source"]["blocks"];
                    assert_eq!(blocks[0]["@type"], "inputPageBlockPhoto");
                    assert_eq!(blocks[1]["buttons"][0]["type"]["text"], "A");
                    &blocks[0]["photo"]["photo"]
                }
                _ => panic!("unexpected upload"),
            };
            assert_eq!(
                file,
                &json!({"@type":"inputFileLocal","path":"/private/upload"})
            );
            json!({"@type":"message","id":35,"chat_id":-20})
        });
        for (kind, options, ok) in [
            ("video_note", json!({"duration":10,"length":640}), true),
            ("voice", json!({"duration":12}), true),
            ("sticker", json!({"emoji":"👋"}), true),
            ("animation", json!({"spoiler":true}), true),
            (
                "photo",
                json!({"buttons":[[{"text":"Copy","copy_text":"A"}]]}),
                true,
            ),
            ("video_note", json!({"length":641}), false),
            ("photo", json!({"path":"/etc/passwd"}), false),
            ("voice", json!({"spoiler":true}), false),
        ] {
            let input = Upload {
                kind: Some(kind.into()),
                options: Some(options.to_string()),
                topic_id: Some("7".into()),
                ..Default::default()
            };
            let sent = upload(&t, -20, std::path::Path::new("/private/upload"), input).await;
            assert_eq!(sent.is_ok(), ok);
        }
    }

    #[tokio::test]
    async fn album_confirms_every_message_even_when_events_arrive_in_reverse() {
        let t = Fake::new(|request, events| {
            assert_eq!(request["@type"], "sendMessageAlbum");
            assert_eq!(request["chat_id"], -20);
            assert_eq!(request["topic_id"]["forum_topic_id"], 3);
            assert_eq!(request["options"]["disable_notification"], true);
            let contents = &request["input_message_contents"];
            assert_eq!(contents[0]["@type"], "inputMessagePhoto");
            assert_eq!(contents[1]["@type"], "inputMessageVideo");
            assert_eq!(contents[1]["caption"]["text"], "The recording");
            for (old, id) in [(12, 22), (11, 21)] {
                events
                    .send(
                        json!({"@type":"updateMessageSendSucceeded","old_message_id":old,
                    "message":{"@type":"message","chat_id":-20,"id":id}}),
                    )
                    .unwrap();
            }
            json!({"@type":"messages","messages":[
                {"@type":"message","id":11,"chat_id":-20,"sending_state":{"@type":"messageSendingStatePending"}},
                {"@type":"message","id":12,"chat_id":-20,"sending_state":{"@type":"messageSendingStatePending"}}
            ]})
        });
        let options = json!({"silent":true,"items":[
            {"kind":"photo"}, {"kind":"video","caption":"The recording"}
        ]});
        let input = Upload {
            options: Some(options.to_string()),
            topic_id: Some("3".into()),
            ..Default::default()
        };
        let files = ["/private/image".into(), "/private/video".into()];
        let receipt = timeout(Duration::from_secs(1), album(&t, -20, &files, input))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt, json!({"chat_id":"-20","ids":["21","22"]}));
    }

    #[tokio::test]
    async fn album_fails_on_incompatible_grouping_or_incomplete_response() {
        let files = ["/private/a".into(), "/private/b".into()];
        let t = Fake::new(|_, _| panic!("album was not valid"));
        for items in [
            json!([{"kind":"photo"}]),
            json!([{"kind":"photo"},{"kind":"audio"}]),
            json!([{"kind":"photo"},{"kind":"video","options":{"caption_above":true}}]),
            json!([{"kind":"photo"},{"kind":"photo","options":{"silent":true}}]),
        ] {
            let input = Upload {
                options: Some(json!({"items":items}).to_string()),
                ..Default::default()
            };
            assert_eq!(album(&t, -20, &files, input).await, Err(Error::Invalid));
        }
        let t = Fake::new(
            |_, _| json!({"@type":"messages","messages":[{"@type":"message","id":45,"chat_id":-20}]}),
        );
        let input = Upload {
            options: Some(json!({"items":[{"kind":"audio"},{"kind":"audio"}]}).to_string()),
            ..Default::default()
        };
        assert_eq!(album(&t, -20, &files, input).await, Err(Error::Upstream));
    }
}
