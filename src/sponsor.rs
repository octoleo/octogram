//! Telegram distinguishes fetching an advertisement from visibly presenting
//! one. GETs must never count impressions or mark ordinary messages as read.
use crate::{call, read, Error, Telegram};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    action: Interaction,
    #[serde(default)]
    is_media_click: bool,
    #[serde(default)]
    from_fullscreen: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Interaction {
    View,
    Click,
}

async fn current(t: &dyn Telegram, id: i64) -> Result<Value, Error> {
    let page = call(t, json!({"@type":"getChatSponsoredMessages","chat_id":id})).await?;
    if page["@type"] != "sponsoredMessages" || !page["messages"].is_array() {
        return Err(Error::Upstream);
    }
    Ok(page)
}

fn photo_id(ad: &Value) -> Option<i64> {
    read::largest_photo(&ad["sponsor"]["photo"])?["photo"]["id"]
        .as_i64()
        .filter(|id| *id > 0)
}

fn project(ad: &Value) -> Result<Value, Error> {
    let mid = ad["message_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Upstream)?;
    let content = &ad["content"];
    let kind = match content["@type"].as_str() {
        Some("messageText") => "text",
        Some("messagePhoto") => "photo",
        Some("messageVideo") => "video",
        Some("messageAnimation") => "animation",
        _ => return Err(Error::Upstream),
    };
    let sponsor = &ad["sponsor"];
    let url = sponsor["url"]
        .as_str()
        .filter(|url| {
            url.starts_with("https://") || url.starts_with("http://") || url.starts_with("tg://")
        })
        .ok_or(Error::Upstream)?;
    let label = if ad["is_recommended"] == true {
        "recommended"
    } else {
        "sponsored"
    };
    Ok(json!({
        "id":mid.to_string(), "label":label, "type":kind,
        "title":ad["title"].as_str(), "button_text":ad["button_text"].as_str(),
        "additional_info":ad["additional_info"].as_str(), "accent_color_id":ad["accent_color_id"].as_i64(),
        "text":content["text"]["text"].as_str(), "caption":content["caption"]["text"].as_str(),
        "has_media":kind != "text",
        "sponsor":{"url":url, "info":sponsor["info"].as_str(), "has_photo":!sponsor["photo"].is_null()}
    }))
}

pub async fn list(t: &dyn Telegram, id: i64) -> Result<Value, Error> {
    let page = current(t, id).await?;
    let data = page["messages"]
        .as_array()
        .ok_or(Error::Upstream)?
        .iter()
        .map(project)
        .collect::<Result<Vec<_>, _>>()?;
    let spacing = page["messages_between"].as_u64().ok_or(Error::Upstream)?;
    Ok(json!({"data":data, "messages_between":spacing}))
}

/// Reject expired impressions and attempts to pass ordinary message IDs to
/// viewMessages. TDLib caches the current sponsored set separately per chat.
async fn find(t: &dyn Telegram, id: i64, mid: i64) -> Result<Value, Error> {
    if mid <= 0 {
        return Err(Error::Invalid);
    }
    let mut page = current(t, id).await?;
    page["messages"]
        .as_array_mut()
        .ok_or(Error::Upstream)?
        .iter_mut()
        .find(|ad| ad["@type"] == "sponsoredMessage" && ad["message_id"].as_i64() == Some(mid))
        .map(Value::take)
        .ok_or(Error::NotFound)
}

pub async fn media(t: &dyn Telegram, id: i64, mid: i64, photo: bool) -> Result<i64, Error> {
    let ad = find(t, id, mid).await?;
    if photo {
        photo_id(&ad)
    } else {
        read::attachment_id(&ad["content"])
    }
    .ok_or(Error::NotFound)
}

pub async fn report(t: &dyn Telegram, id: i64, mid: i64, action: Action) -> Result<(), Error> {
    let ad = find(t, id, mid).await?;
    let req = match action.action {
        Interaction::View => {
            if action.is_media_click || action.from_fullscreen {
                return Err(Error::Invalid);
            }
            json!({"@type":"viewMessages","chat_id":id,"message_ids":[mid],
                "source":{"@type":"messageSourceChatHistory"},"force_read":false})
        }
        Interaction::Click => {
            if (action.is_media_click && read::attachment_id(&ad["content"]).is_none())
                || (action.from_fullscreen && ad["content"]["@type"] != "messageVideo")
            {
                return Err(Error::Invalid);
            }
            json!({"@type":"clickChatSponsoredMessage","chat_id":id,"message_id":mid,
                "is_media_click":action.is_media_click,"from_fullscreen":action.from_fullscreen})
        }
    };
    call(t, req).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Channel(Mutex<Vec<Value>>);

    #[async_trait::async_trait]
    impl Telegram for Channel {
        async fn request(&self, req: Value) -> anyhow::Result<Value> {
            self.0.lock().unwrap().push(req.clone());
            if req["@type"] == "getChatSponsoredMessages" {
                assert_eq!(req["chat_id"], -7);
                Ok(json!({
                    "@type":"sponsoredMessages","messages_between":5,"messages":[{
                        "@type":"sponsoredMessage","message_id":99,"title":"Advertiser",
                        "sponsor":{"url":"https://example.com","info":"Ad","photo":{"sizes":[
                            {"width":100,"height":100,"photo":{"id":901,"local":{"path":"private"}}}
                        ]}},
                        "content":{"@type":"messageVideo","caption":{"text":"Hello"},
                            "video":{"video":{"id":800,"remote":{"id":"private"}}}}
                    }]
                }))
            } else {
                Ok(json!({"@type":"ok"}))
            }
        }
        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Value> {
            unreachable!()
        }
        fn is_ready(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn retrieval_and_unrelated_ids_never_record_views() {
        let t = Channel::default();
        let page = list(&t, -7).await.unwrap();
        assert_eq!(page["messages_between"], 5);
        assert_eq!(page["data"][0]["label"], "sponsored");
        assert_eq!(page["data"][0]["caption"], "Hello");
        assert!(!page.to_string().contains("private"));
        assert_eq!(media(&t, -7, 99, false).await.unwrap(), 800);
        assert_eq!(media(&t, -7, 99, true).await.unwrap(), 901);
        let view = serde_json::from_value(json!({"action":"view"})).unwrap();
        assert!(matches!(
            report(&t, -7, 88, view).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            media(&t, -7, 88, false).await,
            Err(Error::NotFound)
        ));
        assert!(t
            .0
            .lock()
            .unwrap()
            .iter()
            .all(|v| v["@type"] == "getChatSponsoredMessages"));
    }

    #[tokio::test]
    async fn records_only_the_selected_interaction() {
        let t = Channel::default();
        for input in [
            json!({"action":"view"}),
            json!({"action":"click","is_media_click":true}),
        ] {
            report(&t, -7, 99, serde_json::from_value(input).unwrap())
                .await
                .unwrap();
        }
        let calls = t.0.lock().unwrap();
        assert_eq!(calls[1]["@type"], "viewMessages");
        assert_eq!(calls[1]["message_ids"], json!([99]));
        assert_eq!(calls[1]["force_read"], false);
        assert_eq!(calls[3]["@type"], "clickChatSponsoredMessage");
        assert_eq!(calls[3]["is_media_click"], true);
        assert!(serde_json::from_value::<Action>(json!({"action":"view","message_id":5})).is_err());
    }
}
