//! Per-chat invalidation stream. Clients fetch content through normal
//! permission-checked routes. No raw updates or message previews leave here.
use crate::{
    api::{Access, Service},
    auth, Error,
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension,
};
use serde_json::{json, Value};
use std::{convert::Infallible, time::Duration};
use tokio::sync::broadcast::error::RecvError;

const REQUIRED: &[&str] = &["events:read", "messages:read"];

pub async fn subscribe(
    State(app): Service,
    Extension(grant): Access,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    grant.require(id, REQUIRED)?;
    let token = auth::bearer(&headers)?.to_owned();
    let mut updates = app.td.subscribe();
    let stream = async_stream::stream! {
        let mut check=tokio::time::interval(Duration::from_secs(5));
        loop {
            let event=tokio::select!{
                _=check.tick()=>None,
                result=updates.recv()=>match result{
                    Ok(raw)=>match project(id,&raw){Some(event)=>Some(event),None=>continue},
                    Err(RecvError::Lagged(_))=>Some(json!({"type":"resync"})),
                    Err(RecvError::Closed)=>break,
                }
            };
            if !app.td.is_ready() || !app.verify(&token).await.is_ok_and(|g|g.require(id,REQUIRED).is_ok()) {break}
            if let Some(value)=event {
                yield Ok::<_,Infallible>(Event::default().data(value.to_string()));
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

fn project(id: i64, update: &Value) -> Option<Value> {
    let tag = update["@type"].as_str()?;
    let (event, raw) = match tag {
        "updateNewMessage" | "updateMessageSendSucceeded" => ("new", &update["message"]),
        "updateMessageContent" | "updateMessageEdited" => ("edited", update),
        "updateDeleteMessages" if update["from_cache"] == false => ("deleted", update),
        _ => return None,
    };
    if raw["chat_id"].as_i64() != Some(id) {
        return None;
    }
    let ids: Vec<_> = match event {
        "deleted" => raw["message_ids"]
            .as_array()?
            .iter()
            .filter_map(Value::as_i64)
            .collect(),
        "new" if raw["sending_state"].is_null() => vec![raw["id"].as_i64()?],
        "edited" => vec![raw["message_id"].as_i64()?],
        _ => return None,
    };
    Some(
        json!({"type":event,"chat_id":id.to_string(),"message_ids":ids.iter().map(ToString::to_string).collect::<Vec<_>>()}),
    )
}
