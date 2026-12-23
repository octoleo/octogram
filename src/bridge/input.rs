//! Validate the TDLib JSON shape before it reaches the native client.
//! Native TDLib supplies defaults for omitted optional arguments and
//! enforces method-specific rights, required values and cross-field rules.
use super::{chat_field, cloud, sensitive};
use crate::{catalog, Error};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{Map, Value};

const MAX_DEPTH: usize = 24;
const MAX_VECTOR: usize = 1000;

pub(super) fn prepare(method: &str, fields: &str, body: &mut Value) -> Result<(), Error> {
    let obj = body.as_object_mut().ok_or(Error::Invalid)?;
    if obj.get("@type").is_some_and(|kind| kind != method) {
        return Err(Error::Invalid);
    }
    obj.insert("@type".to_string(), Value::String(method.to_owned()));
    check_fields(fields, obj, 0)?;
    if method == "clearAllDraftMessages"
        && obj.get("exclude_secret_chats").and_then(Value::as_bool) != Some(true)
    {
        return Err(Error::Forbidden);
    }
    if fields.split_whitespace().any(|arg| arg == "chat_id:int53")
        && !matches!(
            method,
            "checkChatUsername"
                | "getInlineQueryResults"
                | "getStickers"
                | "getAllStickerEmojis"
                | "setPersonalChat"
        )
        && !obj
            .get("chat_id")
            .and_then(Value::as_i64)
            .is_some_and(cloud)
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn check_fields(fields: &str, obj: &mut Map<String, Value>, depth: usize) -> Result<(), Error> {
    for (name, value) in obj {
        if name == "@type" {
            continue;
        }
        let ty = fields
            .split_whitespace()
            .filter_map(|field| field.split_once(':'))
            .find_map(|(key, ty)| (key == name).then_some(ty))
            .ok_or(Error::Invalid)?;
        if sensitive(name) {
            return Err(Error::Forbidden);
        }
        // TDLib uses null for absent object arguments, e.g. topic_id.
        if value.is_null() && !primitive(ty) && !ty.starts_with("vector<") {
            continue;
        }
        check(ty, name, value, depth + 1)?;
        let blocked = match name.as_str() {
            "allow_paid_broadcast"
            | "refund_payments"
            | "share_phone_number"
            | "allow_write_access" => *value != false,
            "star_count" | "paid_message_star_count" | "stake_gram_amount" => *value != 0,
            "reply_markup" | "suggested_post_info" | "subscription_pricing" => true,
            "limit" => !value.as_i64().is_some_and(|n| (0..=1000).contains(&n)),
            _ => false,
        };
        if blocked {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

fn primitive(ty: &str) -> bool {
    matches!(
        ty,
        "int32" | "int53" | "int64" | "double" | "string" | "bytes" | "Bool"
    )
}

fn check(ty: &str, field: &str, value: &mut Value, depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid);
    }
    if let Some(inner) = ty
        .strip_prefix("vector<")
        .and_then(|ty| ty.strip_suffix('>'))
    {
        let items = value.as_array_mut().ok_or(Error::Invalid)?;
        if items.len() > MAX_VECTOR {
            return Err(Error::Invalid);
        }
        for item in items {
            check(inner, field, item, depth + 1)?;
        }
        return Ok(());
    }
    match ty {
        "int32" | "int53" | "int64" => integer(ty, field, value),
        "Bool" if value.is_boolean() => Ok(()),
        "double" if value.is_number() => Ok(()),
        "string" if value.as_str().is_some_and(|s| !s.contains('\0')) => Ok(()),
        "bytes" if value.as_str().is_some_and(|s| STANDARD.decode(s).is_ok()) => Ok(()),
        _ if primitive(ty) => Err(Error::Invalid),
        _ => {
            let obj = value.as_object_mut().ok_or(Error::Invalid)?;
            // A concrete type (e.g. formattedText) is unambiguous. An
            // abstract type (e.g. MessageSender) needs its constructor.
            let name = match obj.get("@type") {
                Some(v) => v.as_str().ok_or(Error::Invalid)?,
                None => ty,
            };
            let (result, fields) = catalog::signature(name).ok_or(Error::Invalid)?;
            if catalog::policy(name).is_some() || result == "Update" || (name != ty && result != ty)
            {
                return Err(Error::Invalid);
            }
            if matches!(
                result,
                "InputFile" | "LocalFile" | "RemoteFile" | "File" | "ReplyMarkup"
            ) || matches!(
                name,
                "inputMessagePaidMedia"
                    | "inputMessageInvoice"
                    | "inputMessageStakeDice"
                    | "inputMessageWidget"
                    | "inputMessageSharedWidget"
                    | "reactionTypePaid"
                    | "callbackQueryPayloadDataWithPassword"
                    | "chatMemberStatusCreator"
                    | "richMessageSourceHtml"
                    | "richMessageSourceMarkdown"
            ) {
                return Err(Error::Forbidden);
            }
            if result == "InlineKeyboardButtonType"
                && !matches!(
                    name,
                    "inlineKeyboardButtonTypeUrl"
                        | "inlineKeyboardButtonTypeCopyText"
                        | "inlineKeyboardButtonTypeUser"
                )
            {
                return Err(Error::Forbidden);
            }
            if !obj.contains_key("@type") {
                obj.insert("@type".into(), Value::String(ty.to_owned()));
            }
            check_fields(fields, obj, depth)
        }
    }
}

fn integer(ty: &str, field: &str, value: &mut Value) -> Result<(), Error> {
    let n = if let Some(s) = value.as_str() {
        s.parse::<i64>().ok().filter(|n| n.to_string() == s)
    } else {
        value.as_i64()
    }
    .ok_or(Error::Invalid)?;
    if (ty == "int32" && i32::try_from(n).is_err())
        || (ty == "int53" && n.unsigned_abs() >= 1 << 53)
    {
        return Err(Error::Invalid);
    }
    if (chat_field(field) && n != 0 && !cloud(n))
        || ((matches!(field, "user_id" | "user_ids")
            || field.ends_with("_user_id")
            || field.ends_with("_user_ids"))
            && crate::access::service_chat(n))
    {
        return Err(Error::Forbidden);
    }
    *value = if ty == "int64" {
        Value::String(n.to_string())
    } else {
        Value::from(n)
    };
    Ok(())
}
