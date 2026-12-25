//! Optional, separate bot identity for Telegram keyboards and callback actions.
//! The caller never supplies a credential, host, alternate destination, paid
//! broadcast option, business identity, or an arbitrary Telegram method.
use crate::{
    access::Grant,
    api::{Access, Service},
    Error,
};
use anyhow::{ensure, Result};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use reqwest::{redirect, Client};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{env, time::Duration};

pub struct Bot {
    client: Client,
    token: String,
}

impl Bot {
    pub fn configured(root: &std::path::Path) -> Result<Option<Self>> {
        let token = if crate::managed::worker_name().is_some() {
            let Some(token) = crate::config::read_private(&root.join(".octogram-bot-token"))?
            else {
                return Ok(None);
            };
            token.trim_end().to_owned()
        } else {
            match env::var("OCTOGRAM_BOT_TOKEN") {
                Ok(token) if !token.is_empty() => token,
                Ok(_) | Err(env::VarError::NotPresent) => return Ok(None),
                Err(_) => anyhow::bail!("Invalid OCTOGRAM_BOT_TOKEN"),
            }
        };
        ensure!(
            token.len() <= 256
                && token.split_once(':').is_some_and(|(id, key)| id
                    .parse::<u64>()
                    .is_ok_and(|id| id > 0)
                    && id.bytes().all(|b| b.is_ascii_digit())
                    && !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))),
            "Invalid OCTOGRAM_BOT_TOKEN"
        );
        Ok(Some(Self {
            client: Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(30))
                .build()?,
            token,
        }))
    }

    async fn post(&self, chat: i64, request: Publish) -> Result<Value, Error> {
        let url = format!(
            "https://api.telegram.org/bot{}/{}",
            self.token, request.method
        );
        Self::submit(self.client.post(url), chat, request).await
    }

    async fn submit(
        builder: reqwest::RequestBuilder,
        chat: i64,
        request: Publish,
    ) -> Result<Value, Error> {
        let mut response = builder
            .json(&request.params)
            .send()
            .await
            .map_err(|_| Error::Unavailable)?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                400 => Error::Invalid,
                403 => Error::Forbidden,
                429 => Error::Busy,
                _ => Error::Upstream,
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(Error::Upstream);
            }
            bytes.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Upstream)?;
        receipt(chat, &data, request.method == "sendMediaGroup")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publish {
    method: String,
    params: Map<String, Value>,
}

fn receipt(chat: i64, data: &Value, album: bool) -> Result<Value, Error> {
    if data["ok"] != true {
        return Err(Error::Upstream);
    }
    let rows = if album {
        data["result"]
            .as_array()
            .filter(|a| (2..=10).contains(&a.len()))
            .ok_or(Error::Upstream)?
            .as_slice()
    } else {
        std::slice::from_ref(&data["result"])
    };
    let mut ids = Vec::new();
    for msg in rows {
        if msg["chat"]["id"] != chat {
            return Err(Error::Upstream);
        }
        let id = msg["message_id"]
            .as_i64()
            .filter(|v| *v > 0)
            .ok_or(Error::Upstream)?;
        ids.push(id.to_string());
    }
    Ok(json!({"chat_id":chat.to_string(),"bot_message_ids":ids}))
}

// Use a positive list even for optional parameters. Future Bot API extensions
// must be reviewed before they can affect a scoped send.
const COMMON: &str = "message_thread_id direct_messages_topic_id disable_notification \
                      protect_content message_effect_id reply_parameters reply_markup";
const CAPTION: &str = "caption parse_mode caption_entities show_caption_above_media";

impl Publish {
    fn prepare(&mut self, grant: &Grant, chat: i64) -> Result<(), Error> {
        grant.require(chat, &["messages:send", "bots:send"])?;
        let (fields, media) = match self.method.as_str() {
            "sendMessage" => ("text parse_mode entities link_preview_options", false),
            "sendContact" => ("phone_number first_name last_name vcard", false),
            "sendLocation" => (
                "latitude longitude horizontal_accuracy live_period heading proximity_alert_radius",
                false,
            ),
            "sendVenue" => (
                "latitude longitude title address foursquare_id foursquare_type \
                 google_place_id google_place_type",
                false,
            ),
            "sendDice" => ("emoji", false),
            "sendPoll" => (
                "question question_parse_mode question_entities options is_anonymous type \
                 allows_multiple_answers correct_option_ids explanation explanation_parse_mode \
                 explanation_entities open_period close_date is_closed allows_revoting \
                 allow_adding_options shuffle_options hide_results_until_closes members_only \
                 description description_entities description_parse_mode country_codes \
                 media explanation_media",
                false,
            ),
            "sendRichMessage" => ("rich_message", true),
            "sendPhoto" => ("photo has_spoiler", true),
            "sendVideo" => (
                "video duration width height thumbnail cover start_timestamp \
                 supports_streaming has_spoiler",
                true,
            ),
            "sendLivePhoto" => ("live_photo photo has_spoiler", true),
            "sendVideoNote" => ("video_note duration length thumbnail", true),
            "sendAnimation" => (
                "animation duration width height thumbnail has_spoiler",
                true,
            ),
            "sendAudio" => ("audio duration performer title thumbnail", true),
            "sendVoice" => ("voice duration", true),
            "sendDocument" => ("document thumbnail disable_content_type_detection", true),
            "sendSticker" => ("sticker emoji", true),
            "sendMediaGroup" => ("media", true),
            "sendGame" => ("game_short_name", true),
            "sendWidget" => (
                "html width height public_data chat_data allow_queries is_shared",
                true,
            ),
            "sendSharedWidget" => ("widget_id chat_data", true),
            _ => return Err(Error::Invalid),
        };
        if media {
            grant.require(chat, &["media:send"])?;
        }
        for (key, v) in &self.params {
            if !COMMON
                .split_whitespace()
                .chain(fields.split_whitespace())
                .any(|k| k == key)
                && !(media && CAPTION.split_whitespace().any(|k| k == key))
            {
                return Err(Error::Invalid);
            }
            match key.as_str() {
                "reply_parameters" => {
                    let reply = v.as_object().ok_or(Error::Invalid)?;
                    if !v["message_id"].as_i64().is_some_and(|id| id > 0)
                        || reply.keys().any(|k| {
                            !matches!(
                                k.as_str(),
                                "message_id"
                                    | "quote"
                                    | "quote_parse_mode"
                                    | "quote_entities"
                                    | "quote_position"
                                    | "checklist_task_id"
                                    | "poll_option_id"
                            )
                        })
                    {
                        return Err(Error::Invalid);
                    }
                }
                "reply_markup" if !v.is_object() || self.method == "sendMediaGroup" => {
                    return Err(Error::Invalid)
                }
                "media" | "explanation_media" if self.method == "sendPoll" => {
                    grant.require(chat, &["media:send"])?;
                    if !v.is_object() {
                        return Err(Error::Invalid);
                    }
                }
                "media"
                    if !v
                        .as_array()
                        .is_some_and(|items| (2..=10).contains(&items.len())) =>
                {
                    return Err(Error::Invalid)
                }
                "options" if self.method == "sendPoll" => {
                    let options = v.as_array().ok_or(Error::Invalid)?;
                    for option in options {
                        if !option.is_object() {
                            return Err(Error::Invalid);
                        }
                        if option.get("media").is_some() {
                            grant.require(chat, &["media:send"])?;
                        }
                    }
                }
                _ => {}
            }
        }
        self.params.insert("chat_id".into(), json!(chat));
        Ok(())
    }
}

pub async fn send(
    State(app): Service,
    Extension(grant): Access,
    Path(id): Path<i64>,
    Json(mut message): Json<Publish>,
) -> Result<(StatusCode, Json<Value>), Error> {
    message.prepare(&grant, id)?;
    let bot = app.bot.as_ref().ok_or(Error::Unavailable)?;
    let _permit = app.transfers.try_acquire().map_err(|_| Error::Busy)?;
    Ok((StatusCode::CREATED, Json(bot.post(id, message).await?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Chats;

    fn grant() -> Grant {
        Grant {
            account_id: 7,
            id: 1,
            chats: Chats::Selected(vec![-7]),
            scopes: vec!["messages:send".into(), "bots:send".into()],
            expires: u64::MAX,
        }
    }

    fn request(method: &str, params: Value) -> Publish {
        serde_json::from_value(json!({"method":method,"params":params})).unwrap()
    }

    #[test]
    fn button_actions_are_bound_to_the_grant() {
        let mut msg = request(
            "sendMessage",
            json!({"text":"Review","reply_markup":{"inline_keyboard":[[{"text":"Approve","callback_data":"accept:17"}]]}}),
        );
        let mut g = grant();
        assert_eq!(msg.prepare(&g, -8), Err(Error::Forbidden));
        g.scopes.pop();
        assert_eq!(msg.prepare(&g, -7), Err(Error::Forbidden));
        msg.prepare(&grant(), -7).unwrap();
        assert_eq!(msg.params["chat_id"], -7);
        assert_eq!(
            msg.params["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "accept:17"
        );
        let mut photo = request("sendPhoto", json!({"photo":"id"}));
        assert_eq!(photo.prepare(&grant(), -7), Err(Error::Forbidden));
    }

    #[test]
    fn rejects_alternate_targets_and_privileged_methods() {
        for params in [
            json!({"chat_id":-8}),
            json!({"business_connection_id":"id"}),
            json!({"allow_paid_broadcast":true}),
            json!({"ephemeral_message_parameters":{}}),
            json!({"reply_parameters":{"message_id":5,"chat_id":-8}}),
            json!({"reply_parameters":"{\"chat_id\":-8}"}),
        ] {
            assert_eq!(
                request("sendMessage", params).prepare(&grant(), -7),
                Err(Error::Invalid)
            );
        }
        assert_eq!(
            request("setWebhook", json!({})).prepare(&grant(), -7),
            Err(Error::Invalid)
        );
    }

    #[test]
    fn bot_ids_are_separate_and_raw_bot_replies_are_private() {
        let response =
            json!({"ok":true,"result":{"chat":{"id":-7},"message_id":42,"text":"private"}});
        assert_eq!(
            receipt(-7, &response, false).unwrap(),
            json!({"chat_id":"-7","bot_message_ids":["42"]})
        );
        assert_eq!(receipt(-8, &response, false), Err(Error::Upstream));
    }

    #[tokio::test]
    async fn posts_keyboard_to_the_authorized_chat_and_projects_only_the_receipt() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/sendMessage", listener.local_addr()?);
        let router = axum::Router::new().route(
            "/sendMessage",
            axum::routing::post(|Json(body): Json<Value>| async move {
                assert_eq!(body["chat_id"], -7);
                assert_eq!(body["text"], "Review");
                assert_eq!(
                    body["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
                    "accept:17"
                );
                Json(
                    json!({"ok":true,"result":{"chat":{"id":-7},"message_id":17,"text":"private"}}),
                )
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut msg = request(
            "sendMessage",
            json!({"text":"Review","reply_markup":{"inline_keyboard":[[{"text":"Accept","callback_data":"accept:17"}]]}}),
        );
        msg.prepare(&grant(), -7).unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()?;
        let receipt = Bot::submit(client.post(url), -7, msg).await.unwrap();
        server.abort();
        assert_eq!(receipt, json!({"chat_id":"-7","bot_message_ids":["17"]}));
        Ok(())
    }
}
