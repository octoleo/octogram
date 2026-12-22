//! Sharing a Telegram object is a separate capability. Both the source
//! and destination must be authorized before any Telegram lookup.
use super::{decimal, deliver, target, Delivery};
use crate::{
    api::{Access, Service},
    call, read, Error, Telegram,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    from_chat_id: String,
    message_id: Option<String>,
    story_id: Option<String>,
    #[serde(default)]
    copy: bool,
    topic_id: Option<String>,
    #[serde(default)]
    silent: bool,
}

impl Forward {
    async fn content(&self, td: &dyn Telegram, source: i64) -> Result<Value, Error> {
        match (&self.message_id, &self.story_id) {
            (Some(mid), None) => {
                let mid = decimal(mid)?;
                let permission = if self.copy {
                    "can_be_copied"
                } else {
                    "can_be_forwarded"
                };
                let msg = target(td, source, mid, permission).await?;
                if read::restricted(&msg) || !msg["sending_state"].is_null() {
                    return Err(Error::Forbidden);
                }
                let copy = self
                    .copy
                    .then(|| json!({"@type":"messageCopyOptions","send_copy":true}));
                Ok(
                    json!({"@type":"inputMessageForwarded","from_chat_id":source,
                    "message_id":mid,"copy_options":copy}),
                )
            }
            (None, Some(story)) if !self.copy => {
                let id = i32::try_from(decimal(story)?).map_err(|_| Error::Invalid)?;
                let raw = call(
                    td,
                    json!({"@type":"getStory","story_poster_chat_id":source,
                    "story_id":id,"only_local":false}),
                )
                .await?;
                if raw["@type"] != "story"
                    || raw["id"] != id
                    || raw["poster_chat_id"] != source
                    || raw["can_be_forwarded"] != true
                    || raw["is_visible_only_for_self"] == true
                {
                    return Err(Error::Forbidden);
                }
                Ok(json!({"@type":"inputMessageStory","story_poster_chat_id":source,"story_id":id}))
            }
            _ => Err(Error::Invalid),
        }
    }
}

pub async fn send(
    State(app): Service,
    Extension(grant): Access,
    Path(destination): Path<i64>,
    Json(body): Json<Forward>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let source = body
        .from_chat_id
        .parse::<i64>()
        .map_err(|_| Error::Invalid)?;
    if source.to_string() != body.from_chat_id {
        return Err(Error::Invalid);
    }
    let from = ["messages:forward", "messages:read", "media:read"];
    let to = ["messages:send", "media:send"];
    grant.require(destination, &to)?;
    grant.require(source, &from)?;
    let delivery = Delivery::new(None, body.topic_id.as_deref(), body.silent, None)?;
    let td = app.td.as_ref();
    let content = body.content(td, source).await?;
    // Source checks can require a network lookup. Recheck revocation before
    // handing the actual write to Telegram.
    let current = app.store.active(grant.id).await?;
    current.require(destination, &to)?;
    current.require(source, &from)?;
    if grant.expires <= jsonwebtoken::get_current_timestamp() {
        return Err(Error::Unauthorized);
    }
    Ok((
        StatusCode::CREATED,
        Json(deliver(td, destination, content, delivery).await?),
    ))
}
