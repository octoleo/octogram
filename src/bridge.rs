//! The account-wide client boundary. The route chooses the TDLib function
//! and OctoGram owns correlation IDs, connection state and the filesystem.
use crate::{
    access::{valid_chat, Grant},
    api::{Access, Service},
    call, catalog, Error, Telegram,
};
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use serde_json::{json, Value};

mod input;
mod output;
pub use output::project_update;

fn cloud(chat: i64) -> bool {
    valid_chat(chat) && !matches!(chat, 777000 | 424000)
}

fn chat_field(name: &str) -> bool {
    name == "chat_id"
        || name == "chat_ids"
        || name.ends_with("_chat_id")
        || name.ends_with("_chat_ids")
}

fn sensitive(name: &str) -> bool {
    matches!(
        name,
        "api_hash"
            | "database_encryption_key"
            | "secret"
            | "password"
            | "path"
            | "directory"
            | "token"
            | "credentials"
            | "key_hash"
            | "secret_phrase"
            | "secret_chat_id"
            | "client_data"
            | "stream_key"
            | "encryption_key"
    ) || name.ends_with("_path")
        || name.ends_with("_directory")
        || name.ends_with("_password")
        || name.ends_with("_token")
        || name.ends_with("_secret")
}

pub async fn invoke(
    State(app): Service,
    Extension(grant): Access,
    Path(method): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    let recheck = async {
        app.store
            .active(grant.id)
            .await?
            .require_all(&["tdlib:client"])?;
        if grant.expires <= jsonwebtoken::get_current_timestamp() {
            return Err(Error::Unauthorized);
        }
        Ok(())
    };
    execute(app.td.as_ref(), &grant, &method, body, recheck)
        .await
        .map(Json)
}

async fn execute(
    td: &dyn Telegram,
    grant: &Grant,
    method: &str,
    mut body: Value,
    recheck: impl std::future::Future<Output = Result<(), Error>>,
) -> Result<Value, Error> {
    grant.require_all(&["tdlib:client"])?;
    match catalog::policy(method) {
        Some("client") => {}
        Some("create") => grant.require_all(&["chats:create"])?,
        Some(_) => return Err(Error::Forbidden),
        None => return Err(Error::NotFound),
    }
    let (result, fields) = catalog::signature(method).ok_or(Error::Forbidden)?;
    input::prepare(method, fields, &mut body)?;
    // Both operations depend on current Telegram state. Refresh the
    // authorization after reading that state and before acting on it.
    match method {
        "setChatMessageSender" => {
            let sender = body
                .get("message_sender_id")
                .filter(|s| s.is_object())
                .ok_or(Error::Invalid)?;
            let available = call(
                td,
                json!({"@type":"getChatAvailableMessageSenders","chat_id":body["chat_id"]}),
            )
            .await?;
            if available["@type"] != "chatMessageSenders"
                || !available["senders"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|row| row["sender"] == *sender))
            {
                return Err(Error::Forbidden);
            }
            recheck.await?;
        }
        "getCallbackQueryAnswer" => {
            let chat = body["chat_id"].as_i64().ok_or(Error::Invalid)?;
            let mid = body["message_id"].as_i64().ok_or(Error::Invalid)?;
            let msg = crate::read::raw_message(td, chat, mid).await?;
            let message = output::response("Message", &msg)?;
            if !msg["scheduling_state"].is_null()
                || !msg["sending_state"].is_null()
                || !button_matches(&message, &body["payload"])
            {
                return Err(Error::Forbidden);
            }
            recheck.await?;
        }
        _ => {}
    }
    let response = call(td, body).await?;
    output::response(result, &response)
}

// A callback must belong to an actual button in the requested message.
// Never search quoted messages, reply previews, or forwarded origins.
fn button_matches(message: &Value, payload: &Value) -> bool {
    fn contains_callback(value: &Value, payload: &Value) -> bool {
        match value {
            Value::Object(_)
                if matches!(
                    value["@type"].as_str(),
                    Some("inlineKeyboardButton" | "inlineButton")
                ) =>
            {
                let button = &value["type"];
                match payload["@type"].as_str() {
                    Some("callbackQueryPayloadData") => {
                        button["@type"] == "inlineKeyboardButtonTypeCallback"
                            && button["data"].is_string()
                            && button["data"] == payload["data"]
                    }
                    Some("callbackQueryPayloadGame") => {
                        button["@type"] == "inlineKeyboardButtonTypeCallbackGame"
                    }
                    _ => false,
                }
            }
            Value::Object(obj) => obj.values().any(|v| contains_callback(v, payload)),
            Value::Array(rows) => rows.iter().any(|v| contains_callback(v, payload)),
            _ => false,
        }
    }
    let content = &message["content"];
    if payload["@type"] == "callbackQueryPayloadGame"
        && (content["@type"] != "messageGame"
            || !payload["game_short_name"].is_string()
            || content["game"]["short_name"] != payload["game_short_name"])
    {
        return false;
    }
    contains_callback(&message["reply_markup"], payload)
        || (content["@type"] == "messageRichMessage"
            && contains_callback(&content["message"]["blocks"], payload))
}

#[cfg(test)]
mod tests;
