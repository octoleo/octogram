//! Operator-managed subscriptions. No HTTP grant can register a destination,
//! select a different chat, obtain a secret or subscribe to raw TDLib updates.
use crate::{
    access, bridge, config, events,
    read::{self, expired, short_lived},
    Telegram,
};
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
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
    Update,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hook {
    name: String,
    chat: Option<i64>,
    #[serde(default)]
    account_updates: bool,
    url: String,
    #[serde(default)]
    payload: Payload,
    events: Option<Vec<String>>,
    #[serde(default)]
    include_outgoing: bool,
    bearer: Option<String>,
    secret: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Subscriptions {
    account_id: i64,
    hooks: Vec<Hook>,
}

fn event_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

impl Hook {
    // A policy or destination change must never redirect old messages.
    // Rotating a secret on the same endpoint retains its queued deliveries.
    fn key(&self) -> String {
        let identity = json!([
            self.name,
            self.chat,
            self.account_updates,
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
        json!({"name":self.name,"chat":self.chat.map(|id|id.to_string()),"events":self.events,
            "account_updates":self.account_updates,
            "payload":self.payload,"include_outgoing":self.include_outgoing,
            "bearer_auth":self.bearer.is_some(),"signed":self.secret.is_some(),"key":self.key()})
    }

    fn resync(&self, account: i64, reason: &str) -> Value {
        match self.chat {
            Some(id) => {
                json!({"type":"resync","chat_id":id.to_string(),"message_ids":[], "reason":reason})
            }
            None => json!({"type":"resync","account_id":account.to_string(), "reason":reason}),
        }
    }
}

fn parse(input: &[u8]) -> Result<Vec<Hook>> {
    ensure!(
        input.len() <= MAX_CONFIG,
        "Webhook configuration exceeds 1 MiB"
    );
    let hooks = serde_json::from_slice(input).map_err(|e| {
        anyhow::anyhow!(
            "Invalid webhook JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })?;
    validate(hooks)
}

fn validate(mut hooks: Vec<Hook>) -> Result<Vec<Hook>> {
    ensure!(hooks.len() <= 64, "At most 64 webhook subscriptions");
    let mut names = HashSet::new();
    for hook in &mut hooks {
        ensure!(
            (1..=64).contains(&hook.name.len())
                && hook
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && names.insert(&hook.name),
            "Expected unique webhook names using letters, numbers, '.', '_' or '-'"
        );
        match (hook.chat, hook.account_updates) {
            (Some(chat), false) => {
                ensure!(
                    access::valid_chat(chat),
                    "Invalid webhook chat for {}",
                    hook.name
                );
                ensure!(
                    hook.payload != Payload::Update,
                    "Update payload requires account_updates"
                );
                let events = hook.events.get_or_insert_with(|| vec!["new".into()]);
                ensure!(
                    (1..=3).contains(&events.len())
                        && events
                            .iter()
                            .all(|s| matches!(s.as_str(), "new" | "edited" | "deleted"))
                        && events.iter().collect::<HashSet<_>>().len() == events.len(),
                    "Invalid or duplicate webhook event for {}",
                    hook.name
                );
            }
            (None, true) => {
                ensure!(
                    hook.events.is_none()
                        && !hook.include_outgoing
                        && hook.payload != Payload::Message,
                    "Chat event filters and message payloads cannot be used with account_updates"
                );
            }
            _ => anyhow::bail!("Select exactly one chat or account_updates=true"),
        }
        ensure!(hook.url.len() <= 4096, "Webhook URL too long");
        outbox::validate_url(&hook.url, hook.secret.is_some())?;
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

/// Operators can offer a fixed set of signed chat event receivers at pairing.
/// Never accept destinations, credentials or payload settings from a device.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ApplicationHooks(Vec<Hook>);

impl ApplicationHooks {
    pub fn from_file(path: &Path, chats: &[i64]) -> Result<Self> {
        let input = config::read_private(path)?.context("Missing webhook configuration")?;
        let hooks = parse(input.as_bytes())?;
        ensure!(
            !hooks.is_empty()
                && hooks.iter().all(|h| {
                    h.secret.is_some()
                        && h.url.starts_with("https://")
                        && h.payload == Payload::Event
                        && h.chat
                            .is_some_and(|c| chats.is_empty() || chats.contains(&c))
                }),
            "Application webhooks require signed HTTPS events for allowed chats"
        );
        Ok(Self(hooks))
    }

    pub fn origins(&self) -> Vec<String> {
        let mut origins: Vec<_> = self
            .0
            .iter()
            .filter_map(|h| reqwest::Url::parse(&h.url).ok())
            .map(|url| url.origin().ascii_serialization())
            .collect();
        origins.sort();
        origins.dedup();
        origins
    }

    pub fn install(&self, root: &Path) -> Result<()> {
        let stored = Subscriptions {
            account_id: config::account_id(root)?,
            hooks: self.0.clone(),
        };
        config::save_new(root, FILE, &serde_json::to_vec(&stored)?)
    }
}

fn load(root: &Path) -> Result<Vec<Hook>> {
    let Some(data) = config::read_private(&root.join(FILE))? else {
        return Ok(vec![]);
    };
    let stored: Subscriptions = serde_json::from_str(&data)
        .map_err(|_| anyhow::anyhow!("Invalid saved webhook configuration"))?;
    ensure!(
        stored.account_id == config::account_id(root)?,
        "Webhook configuration belongs to another account"
    );
    validate(stored.hooks)
}

fn configure(root: &Path, input: &[u8]) -> Result<()> {
    let stored = Subscriptions {
        account_id: config::account_id(root)?,
        hooks: parse(input)?,
    };
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut file, &stored)?;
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

#[derive(Clone)]
struct Update {
    id: String,
    raw: Arc<Value>,
}

pub struct Monitor {
    updates: Option<broadcast::Receiver<Value>>,
    // None is reserved for explicit account subscriptions. No chat group
    // receives an unrelated account update, even before projection.
    groups: BTreeMap<Option<i64>, broadcast::Sender<Option<Update>>>,
    workers: tokio::task::JoinSet<Result<()>>,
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
        let outbox = Arc::new(outbox::Outbox::start(root, &hooks, td.clone()).await?);
        let mut groups: BTreeMap<Option<i64>, Vec<Hook>> = BTreeMap::new();
        for hook in hooks {
            groups.entry(hook.chat).or_default().push(hook);
        }
        for (chat, hooks) in groups {
            let (sender, receiver) = broadcast::channel(64);
            monitor.groups.insert(chat, sender);
            monitor
                .workers
                .spawn(watch(td.clone(), chat, hooks, outbox.clone(), receiver));
        }
        Ok(monitor)
    }

    fn route(&self, raw: Value) {
        let account = self.groups.get(&None);
        let chat = match raw["@type"].as_str() {
            Some("updateNewMessage" | "updateMessageSendSucceeded") => {
                raw["message"]["chat_id"].as_i64()
            }
            Some("updateDeleteMessages" | "updateMessageContent" | "updateMessageEdited") => {
                raw["chat_id"].as_i64()
            }
            _ => None,
        }
        .and_then(|id| self.groups.get(&Some(id)));
        if account.is_none() && chat.is_none() {
            return;
        }
        let update = Update {
            id: event_id(),
            raw: Arc::new(raw),
        };
        for sender in [account, chat].into_iter().flatten() {
            let _ = sender.send(Some(update.clone()));
        }
    }

    pub async fn run(mut self) -> Result<()> {
        let Some(mut updates) = self.updates.take() else {
            return std::future::pending().await;
        };
        loop {
            tokio::select! {
                worker = self.workers.join_next() => {
                    if let Some(result) = worker { result??; }
                    anyhow::bail!("Webhook monitor stopped");
                },
                event = updates.recv() => match event {
                    Ok(raw) => self.route(raw),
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

async fn watch(
    td: Arc<dyn Telegram>,
    chat: Option<i64>,
    hooks: Vec<Hook>,
    outbox: Arc<outbox::Outbox>,
    mut updates: broadcast::Receiver<Option<Update>>,
) -> Result<()> {
    let mut interrupted = false;
    let _lease = if let Some(chat) = chat {
        loop {
            if read::chat(td.as_ref(), chat).await.is_ok() {
                if let Ok(lease) = events::open_chat(td.clone(), chat).await {
                    break Some(lease);
                }
            }
            interrupted = true;
            eprintln!("Cannot monitor webhook chat {chat}. Retrying in 60 seconds.");
            tokio::time::sleep(Duration::from_secs(60)).await;
            updates = updates.resubscribe();
        }
    } else {
        None
    };

    loop {
        if interrupted {
            outbox.gap(&hooks, "stream_interrupted").await?;
            interrupted = false;
        }
        match updates.recv().await {
            Ok(Some(update)) => {
                let raw = update.raw.as_ref();
                let items = match chat {
                    Some(id) => deliveries(td.as_ref(), id, &hooks, raw).await,
                    None => account_deliveries(outbox.account, &hooks, raw),
                };
                outbox.persist(chat, items, &update.id, raw).await?;
            }
            Ok(None) | Err(broadcast::error::RecvError::Lagged(_)) => interrupted = true,
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

fn account_deliveries<'a>(account: i64, hooks: &'a [Hook], raw: &Value) -> Vec<(&'a Hook, Value)> {
    let Some(projected) = bridge::project_update(raw) else {
        return vec![];
    };
    let Some(name) = projected["@type"].as_str() else {
        return vec![];
    };
    let event =
        json!({"type":"account_update","account_id":account.to_string(),"update_type":name});
    let mut full = event.clone();
    if name == "updateNewMessage" && read::restricted(&raw["message"]) {
        full["update_unavailable"] = json!(true);
    } else {
        full["update"] = projected;
        if full.to_string().len() > outbox::MAX_PAYLOAD - 64 {
            full = event.clone();
            full["update_unavailable"] = json!(true);
        }
    }
    hooks
        .iter()
        .filter(|h| h.account_updates && h.chat.is_none())
        .map(|h| {
            (
                h,
                if h.payload == Payload::Update {
                    full.clone()
                } else {
                    event.clone()
                },
            )
        })
        .collect()
}

// Use the exact same redaction, sender projection and relative media paths as GET.
// Resolve the message at most once regardless of the number of subscribers.
async fn deliveries<'a>(
    td: &dyn Telegram,
    chat: i64,
    hooks: &'a [Hook],
    update: &Value,
) -> Vec<(&'a Hook, Value)> {
    if !access::valid_chat(chat) {
        return vec![];
    }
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
            h.chat == Some(chat)
                && !h.account_updates
                && (!outgoing || h.include_outgoing)
                && h.events.iter().flatten().any(|s| s == kind)
        })
        .collect();
    let mut full = event.clone();
    if kind != "deleted" && selected.iter().any(|h| h.payload == Payload::Message) {
        let message = async {
            let edited;
            let raw = if kind == "new" {
                &update["message"]
            } else {
                if expired(&update["new_content"]) {
                    return Err(crate::Error::Forbidden);
                }
                let id = update["message_id"].as_i64().ok_or(crate::Error::Invalid)?;
                edited = read::raw_message(td, chat, id).await?;
                &edited
            };
            if short_lived(raw) {
                return Err(crate::Error::Forbidden);
            }
            read::normalize(td, raw).await
        };
        match tokio::time::timeout(Duration::from_secs(5), message).await {
            Ok(Ok(value)) => {
                full["message"] = value;
                if full.to_string().len() > outbox::MAX_PAYLOAD - 64 {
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
