//! Apply the read policy to each source before forwarding, including copies.
//! Telegram remains authoritative for destination and forwarding permissions.
use super::{cloud, output};
use crate::{call, Error, Telegram};
use serde_json::{json, Value};

fn source(raw: &Value, id: &Value) -> Result<(i64, i64), Error> {
    let chat = raw["from_chat_id"]
        .as_i64()
        .filter(|&n| cloud(n))
        .ok_or(Error::Invalid)?;
    let mid = id.as_i64().filter(|&n| n > 0).ok_or(Error::Invalid)?;
    Ok((chat, mid))
}

// InputMessageContent can occur inside an album or another constructor.
// The input schema has already bounded recursion and normalized numeric IDs.
fn collect(raw: &Value, sources: &mut Vec<(i64, i64)>) -> Result<(), Error> {
    match raw {
        Value::Object(_) if raw["@type"] == "inputMessageForwarded" => {
            if sources.len() >= 10 {
                return Err(Error::Invalid);
            }
            sources.push(source(raw, &raw["message_id"])?);
        }
        Value::Object(fields) => {
            for value in fields.values() {
                collect(value, sources)?;
            }
        }
        Value::Array(items) => {
            for value in items {
                collect(value, sources)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn check(td: &dyn Telegram, body: &Value) -> Result<bool, Error> {
    let mut sources = Vec::new();
    if body["@type"] == "forwardMessages" {
        let ids = body["message_ids"].as_array().ok_or(Error::Invalid)?;
        if !(1..=100).contains(&ids.len()) {
            return Err(Error::Invalid);
        }
        for id in ids {
            let next = source(body, id)?;
            if sources.last().is_some_and(|prev| *prev >= next) {
                return Err(Error::Invalid);
            }
            sources.push(next);
        }
    } else {
        collect(body, &mut sources)?;
        sources.sort_unstable();
        sources.dedup();
    }
    // One batch for forwardMessages. For nested inputs, at most one
    // lookup per distinct chat and at most ten references in total.
    for batch in sources.chunk_by(|a, b| a.0 == b.0) {
        let chat = batch[0].0;
        let ids: Vec<_> = batch.iter().map(|&(_, id)| id).collect();
        let page = call(
            td,
            json!({"@type":"getMessages","chat_id":chat,"message_ids":ids}),
        )
        .await?;
        let messages = page["messages"].as_array().ok_or(Error::Upstream)?;
        if page["@type"] != "messages" || messages.len() != ids.len() {
            return Err(Error::Upstream);
        }
        for (raw, id) in messages.iter().zip(ids) {
            // TDLib returns null at the position of any unavailable message.
            if raw["@type"] != "message"
                || raw["chat_id"] != chat
                || raw["id"] != id
                || !raw["sending_state"].is_null()
                || !raw["scheduling_state"].is_null()
                || output::restricted(raw)
            {
                return Err(Error::Forbidden);
            }
        }
    }
    Ok(!sources.is_empty())
}
