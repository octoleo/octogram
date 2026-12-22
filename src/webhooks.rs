//! Operator-managed subscriptions. No HTTP grant can register a destination,
//! select a different chat, obtain a secret or subscribe to raw TDLib updates.
use crate::{access, config, events, read, Telegram};
use anyhow::{ensure, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io::{Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::broadcast;

mod outbox;

const FILE: &str = "webhooks.json";
const MAX_CONFIG: usize = 1024 * 1024;

#[derive(Subcommand)]
pub enum Command {
    /// Replace subscriptions with a JSON array on stdin. Restart serve to apply.
    Configure,
    /// Show configured subscriptions, excluding URLs and credentials.
    List,
    /// Show durable delivery counters without message bodies.
    Status,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Payload {
    #[default]
    Event,
    Message,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hook {
    name: String,
    chat: i64,
    url: String,
    #[serde(default)]
    payload: Payload,
    #[serde(default = "new_only")]
    events: Vec<String>,
    #[serde(default)]
    include_outgoing: bool,
    bearer: Option<String>,
    secret: Option<String>,
}

fn new_only() -> Vec<String> {
    vec!["new".into()]
}

impl Hook {
    // A policy or destination change must never redirect old messages.
    // Rotating a secret on the same endpoint retains its queued deliveries.
    fn key(&self) -> String {
        let identity = json!([
            self.name,
            self.chat,
            self.url,
            self.payload,
            self.events,
            self.include_outgoing,
            self.bearer.is_some(),
            self.secret.is_some()
        ]);
        format!("{:x}", Sha256::digest(identity.to_string()))
    }

    fn summary(&self) -> Value {
        json!({"name":self.name,"chat":self.chat.to_string(),"events":self.events,
            "payload":self.payload,"include_outgoing":self.include_outgoing,
            "bearer_auth":self.bearer.is_some(),"signed":self.secret.is_some(),"key":self.key()})
    }
}

fn parse(input: &[u8]) -> Result<Vec<Hook>> {
    ensure!(
        input.len() <= MAX_CONFIG,
        "Webhook configuration exceeds 1 MiB"
    );
    let hooks: Vec<Hook> = serde_json::from_slice(input).map_err(|e| {
        anyhow::anyhow!(
            "Invalid webhook JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })?;
    ensure!(hooks.len() <= 64, "At most 64 webhook subscriptions");
    let mut names = HashSet::new();
    for hook in &hooks {
        ensure!(
            (1..=64).contains(&hook.name.len())
                && hook
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && names.insert(&hook.name),
            "Expected unique webhook names using letters, numbers, '.', '_' or '-'"
        );
        ensure!(
            access::valid_chat(hook.chat),
            "Invalid cloud chat for {}",
            hook.name
        );
        ensure!(
            (1..=3).contains(&hook.events.len())
                && hook
                    .events
                    .iter()
                    .all(|s| matches!(s.as_str(), "new" | "edited" | "deleted"))
                && hook.events.iter().collect::<HashSet<_>>().len() == hook.events.len(),
            "Invalid or duplicate webhook event for {}",
            hook.name
        );
        ensure!(hook.url.len() <= 4096, "Webhook URL too long");
        outbox::validate_url(&hook.url)?;
        if let Some(token) = &hook.bearer {
            ensure!(
                (1..=4096).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
                "Invalid webhook bearer credential"
            );
        }
        if let Some(secret) = &hook.secret {
            ensure!(
                (32..=4096).contains(&secret.len()) && !secret.trim().is_empty(),
                "Signing secrets must be 32 to 4096 bytes"
            );
        }
    }
    Ok(hooks)
}

fn load(root: &Path) -> Result<Vec<Hook>> {
    config::read_private(&root.join(FILE))?
        .map(|s| parse(s.as_bytes()))
        .unwrap_or_else(|| Ok(vec![]))
}

fn configure(root: &Path, input: &[u8]) -> Result<()> {
    parse(input)?;
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(input)?;
    file.as_file().sync_all()?;
    file.persist(root.join(FILE))?;
    std::fs::File::open(root)?.sync_all()?;
    Ok(())
}

pub fn manage(root: &Path, command: Command) -> Result<()> {
    let result = match command {
        Command::Configure => {
            let mut data = Vec::new();
            std::io::stdin()
                .take(MAX_CONFIG as u64 + 1)
                .read_to_end(&mut data)?;
            configure(root, &data)?;
            eprintln!("Saved webhook configuration. Restart octogram serve to apply changes.");
            return Ok(());
        }
        Command::List => Value::Array(load(root)?.iter().map(Hook::summary).collect()),
        Command::Status => outbox::status(root)?,
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub struct Monitor {
    updates: Option<broadcast::Receiver<Value>>,
    groups: BTreeMap<i64, broadcast::Sender<Option<Value>>>,
    workers: tokio::task::JoinSet<()>,
}

impl Monitor {
    pub async fn start(root: &Path, td: Arc<dyn Telegram>) -> Result<Self> {
        let hooks = load(root)?;
        let mut monitor = Self {
            updates: (!hooks.is_empty()).then(|| td.subscribe()),
            groups: BTreeMap::new(),
            workers: tokio::task::JoinSet::new(),
        };
        if hooks.is_empty() && !root.join("webhooks.sqlite3").exists() {
            return Ok(monitor);
        }
        let outbox = Arc::new(outbox::Outbox::start(root, &hooks).await?);
        let mut groups: BTreeMap<i64, Vec<Hook>> = BTreeMap::new();
        for hook in hooks {
            groups.entry(hook.chat).or_default().push(hook);
        }
        for (chat, hooks) in groups {
            // One ordered projection per chat, independent of slow lookups in
            // other chats. A full buffer reports lag instead of growing.
            let (sender, receiver) = broadcast::channel(64);
            monitor.groups.insert(chat, sender);
            monitor.workers.spawn(watch_chat(
                td.clone(),
                chat,
                hooks,
                outbox.clone(),
                receiver,
            ));
        }
        Ok(monitor)
    }

    pub async fn run(mut self) -> Result<()> {
        let Some(mut updates) = self.updates.take() else {
            return std::future::pending().await;
        };
        loop {
            tokio::select! {
                _ = self.workers.join_next() => anyhow::bail!("Webhook monitor stopped"),
                event = updates.recv() => match event {
                    Ok(update) => {
                        let chat = match update["@type"].as_str() {
                            Some("updateNewMessage" | "updateMessageSendSucceeded") => &update["message"]["chat_id"],
                            Some("updateDeleteMessages" | "updateMessageContent" | "updateMessageEdited") => &update["chat_id"],
                            _ => continue,
                        };
                        if let Some(group) = chat.as_i64().and_then(|id| self.groups.get(&id)) {
                            let _ = group.send(Some(update));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for group in self.groups.values() {
                            let _ = group.send(None);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => anyhow::bail!("Telegram update stream closed"),
                }
            }
        }
    }
}

async fn watch_chat(
    td: Arc<dyn Telegram>,
    chat: i64,
    hooks: Vec<Hook>,
    outbox: Arc<outbox::Outbox>,
    mut updates: broadcast::Receiver<Option<Value>>,
) {
    // A revoked membership or unavailable chat must not prevent the HTTP
    // server and unrelated subscriptions from starting.
    let mut interrupted = false;
    let _lease = loop {
        if read::chat(td.as_ref(), chat).await.is_ok() {
            if let Ok(lease) = events::open_chat(td.clone(), chat).await {
                break lease;
            }
        }
        interrupted = true;
        eprintln!("Cannot monitor webhook chat {chat}. Retrying in 60 seconds.");
        tokio::time::sleep(Duration::from_secs(60)).await;
        updates = updates.resubscribe();
    };
    loop {
        if interrupted {
            let payload = json!({"type":"resync","chat_id":chat.to_string(),"message_ids":[]});
            for hook in &hooks {
                enqueue(&outbox, hook, &payload).await;
            }
            interrupted = false;
        }
        match updates.recv().await {
            Ok(Some(update)) => {
                for (hook, body) in deliveries(td.as_ref(), chat, &hooks, &update).await {
                    enqueue(&outbox, hook, &body).await;
                }
            }
            Ok(None) | Err(broadcast::error::RecvError::Lagged(_)) => {
                interrupted = true;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn enqueue(queue: &outbox::Outbox, hook: &Hook, payload: &Value) {
    if queue
        .enqueue(hook, payload.to_string().into_bytes())
        .await
        .is_err()
    {
        eprintln!(
            "Could not queue webhook {}. Check webhook status and storage.",
            hook.name
        );
    }
}

// Use the exact same redaction, sender projection and relative media paths as GET.
// Resolve the message at most once regardless of the number of subscribers.
async fn deliveries<'a>(
    td: &dyn Telegram,
    chat: i64,
    hooks: &'a [Hook],
    update: &Value,
) -> Vec<(&'a Hook, Value)> {
    let Some(event) = events::project(chat, update) else {
        return vec![];
    };
    let kind = event["type"].as_str().unwrap_or_default();
    let outgoing = kind == "new"
        && (update["message"]["is_outgoing"] == true
            || update["@type"] == "updateMessageSendSucceeded");
    let selected: Vec<_> = hooks
        .iter()
        .filter(|h| {
            h.chat == chat
                && (!outgoing || h.include_outgoing)
                && h.events.iter().any(|s| s == kind)
        })
        .collect();
    let mut full = event.clone();
    if kind != "deleted" && selected.iter().any(|h| h.payload == Payload::Message) {
        let message = async {
            if kind == "new" {
                read::normalize(td, &update["message"]).await
            } else {
                let id = update["message_id"].as_i64().ok_or(crate::Error::Invalid)?;
                read::message(td, chat, id).await
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), message).await {
            Ok(Ok(value)) => {
                full["message"] = value;
                if full.to_string().len() > outbox::MAX_PAYLOAD {
                    full = event.clone();
                    full["message_unavailable"] = json!(true);
                }
            }
            _ => full["message_unavailable"] = json!(true),
        }
    }
    selected
        .into_iter()
        .map(|h| {
            (
                h,
                if h.payload == Payload::Message {
                    full.clone()
                } else {
                    event.clone()
                },
            )
        })
        .collect()
}

#[cfg(test)]
fn test_hook() -> Hook {
    parse(br#"[{"name":"news","chat":-7,"url":"https://example.com/events"}]"#)
        .unwrap()
        .remove(0)
}

#[cfg(test)]
mod tests;
