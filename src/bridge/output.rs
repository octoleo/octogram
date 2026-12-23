//! Return only declared fields. A nested message is checked on its own,
//! including in chat previews, histories, search results and event logs.
use super::{chat_field, cloud, sensitive};
use crate::{catalog, read, Error};
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Context {
    Client,
    Event,
    NewMessage,
}

/// The only body-bearing account event is updateNewMessage.message. This
/// gives the outbox one unambiguous (chat, message) pair to invalidate.
pub fn project_update(raw: &Value) -> Option<Value> {
    project("Update", raw, Context::Event, 0)
}

pub(super) fn response(expected: &str, raw: &Value) -> Result<Value, Error> {
    let tag = raw["@type"].as_str().ok_or(Error::Upstream)?;
    if !catalog::signature(tag).is_some_and(|(ty, _)| ty == expected) {
        return Err(Error::Upstream);
    }
    project(expected, raw, Context::Client, 0).ok_or(Error::Forbidden)
}

fn private_type(tag: &str) -> bool {
    matches!(
        tag,
        "error"
            | "localFile"
            | "remoteFile"
            | "secretChat"
            | "chatTypeSecret"
            | "messageContact"
            | "messageInvoice"
            | "messagePaidMedia"
            | "messageWidget"
            | "messageWebAppDataReceived"
            | "messageUsersShared"
            | "messageChatShared"
            | "draftMessage"
            | "textQuote"
            | "rtmpUrl"
            | "inlineKeyboardButtonTypeLoginUrl"
            | "inlineKeyboardButtonTypeCallbackWithPassword"
            | "session"
            | "notificationTypeNewPushMessage"
    ) || tag.starts_with("authorizationState")
        || tag.starts_with("messagePassport")
        || tag.starts_with("messagePayment")
        || tag.starts_with("inputFile")
        || tag.starts_with("messageExpired")
}

fn private_field(name: &str, context: Context) -> bool {
    sensitive(name)
        || matches!(
            name,
            "phone_number"
                | "vcard"
                | "local"
                | "remote"
                | "file_id"
                | "file_ids"
                | "ephemeral_content"
                | "secret_chat"
                | "new_content"
                | "draft_message"
                | "authentication_tokens"
                | "password_hint"
                | "login_url"
                | "verification_url"
        )
        || name.ends_with("_file_id")
        || name.ends_with("_file_ids")
        || (context != Context::Client
            && matches!(
                name,
                "invite_link" | "invite_links" | "reply_markup" | "fact_check"
            ))
}

fn blocked_chat(value: &Value) -> bool {
    !value.as_i64().is_some_and(|n| n == 0 || cloud(n))
}

fn suppress(tag: &str, value: &Value) -> bool {
    private_type(tag)
        || value["is_secret"] == true
        || value["type"]["@type"] == "chatTypeSecret"
        || (!value["chat_id"].is_null() && blocked_chat(&value["chat_id"]))
        || (tag == "chat" && !value["id"].as_i64().is_some_and(cloud))
        || (tag == "message" && !value["chat_id"].as_i64().is_some_and(cloud))
        || matches!(
            value["sender_id"]["user_id"].as_i64(),
            Some(777000 | 424000)
        )
        || (tag == "story"
            && (value["can_be_forwarded"] != true || value["is_visible_only_for_self"] == true))
}

fn restricted(raw: &Value) -> bool {
    read::restricted(raw)
        || raw["auto_delete_in"].as_f64().is_some_and(|n| n > 0.0)
        || raw["content"]["@type"].as_str().is_none_or(private_type)
}

fn project(expected: &str, raw: &Value, mut context: Context, depth: usize) -> Option<Value> {
    if depth > 48 {
        return None;
    }
    if raw.is_null() {
        return Some(Value::Null);
    }
    if let Some(inner) = expected
        .strip_prefix("vector<")
        .and_then(|s| s.strip_suffix('>'))
    {
        return Some(Value::Array(
            raw.as_array()?
                .iter()
                .filter_map(|item| project(inner, item, context, depth + 1))
                .collect(),
        ));
    }
    if !raw.is_object() {
        let valid = match expected {
            "int32" | "int53" => raw.is_i64(),
            "int64" => raw.is_i64() || raw.as_str().is_some_and(|s| s.parse::<i64>().is_ok()),
            "double" => raw.is_number(),
            "Bool" => raw.is_boolean(),
            "string" => raw.is_string(),
            // Binary fields can include document previews, callback payloads
            // or other opaque state. Use the attachment API for bytes.
            _ => false,
        };
        return valid.then(|| raw.clone());
    }
    let tag = raw["@type"].as_str().unwrap_or(expected);
    let (result, fields) = catalog::signature(tag)?;
    if catalog::policy(tag).is_some()
        || (tag != expected && result != expected)
        || suppress(tag, raw)
    {
        return None;
    }
    if result == "Update" {
        if catalog::update_policy(tag) != Some("event") {
            return None;
        }
        context = Context::Event;
    }
    if tag == "message" && (context == Context::Event || restricted(raw)) {
        let mut redacted = json!({"@type":"message","id":raw["id"].as_i64()?,
            "chat_id":raw["chat_id"].as_i64()?,"can_be_saved":false});
        if let Some(state) = raw
            .get("sending_state")
            .and_then(|s| project("MessageSendingState", s, context, depth + 1))
        {
            redacted["sending_state"] = state;
        }
        return Some(redacted);
    }
    if tag == "file" {
        return Some(json!({"@type":"file","size":raw["size"].as_i64(),
            "expected_size":raw["expected_size"].as_i64()}));
    }
    let mut result = Map::new();
    result.insert("@type".into(), Value::String(tag.to_owned()));
    for field in fields.split_whitespace() {
        let (key, ty) = field.split_once(':')?;
        let Some(value) = raw.get(key) else { continue };
        // A client can replay a visible callback button. Account webhooks
        // and getCurrentState never receive callback payloads.
        if context == Context::Client
            && tag == "inlineKeyboardButtonTypeCallback"
            && key == "data"
            && value.is_string()
        {
            result.insert(key.to_owned(), value.clone());
            continue;
        }
        if private_field(key, context)
            || (tag == "messageReplyToMessage" && matches!(key, "content" | "quote"))
            || (context == Context::Event
                && matches!(key, "content" | "caption" | "text" | "html" | "data"))
            || (tag == "story" && context != Context::Client && key == "areas")
        {
            continue;
        }
        if chat_field(key) {
            if let Some(ids) = value.as_array() {
                let ids = ids.iter().filter(|id| !blocked_chat(id)).cloned().collect();
                result.insert(key.to_owned(), Value::Array(ids));
                continue;
            }
            if blocked_chat(value) {
                continue;
            }
        }
        let nested = if tag == "updateNewMessage" && key == "message" {
            Context::NewMessage
        } else {
            context
        };
        if let Some(out) = project(ty, value, nested, depth + 1) {
            result.insert(key.to_owned(), out);
        } else if matches!(key, "message" | "chat")
            && matches!(
                tag,
                "updateNewMessage"
                    | "updateMessageSendSucceeded"
                    | "updateMessageSendFailed"
                    | "updateNewChat"
            )
        {
            return None;
        }
    }
    Some(Value::Object(result))
}
