//! One SQLite transaction per observed update and subscription scope.
//! Destination credentials never enter the queue. Receivers must deduplicate
//! because a process can stop between the HTTP acknowledgement and commit.
mod transport;

use super::{event_id, expired, Hook};
use crate::{config, read, Telegram};
use anyhow::{anyhow, ensure, Result};
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, Semaphore},
    task::{spawn_blocking, JoinSet},
    time::sleep,
};
pub(super) use transport::validate_url;
use transport::Outcome;

pub(super) const MAX_PAYLOAD: usize = 256 * 1024;
const MAX_BYTES: usize = 1024 * 1024 * 1024;
const MAX_JOBS: usize = 1_000_000;
const PER_HOOK: usize = 100_000;

struct Job {
    delivery: String,
    body: Vec<u8>,
    attempts: u64,
    wait: u64,
    message: Option<(i64, i64)>,
}

fn open(root: &Path) -> Result<Connection> {
    let account = config::account_id(root)?;
    let path = root.join("webhooks.sqlite3");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path);
    if let Err(e) = file {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0,
            "webhooks.sqlite3 must be a private regular file (mode 0600)"
        );
    }
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA secure_delete=ON;
         PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS owner(id INTEGER PRIMARY KEY CHECK(id=1), account INTEGER NOT NULL);"
    )?;
    db.execute("INSERT OR IGNORE INTO owner VALUES(1,?1)", [account])?;
    let owner: i64 = db.query_row("SELECT account FROM owner WHERE id=1", [], |row| row.get(0))?;
    ensure!(account == owner, "Webhook queue belongs to another account");
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS jobs (
             id INTEGER PRIMARY KEY,
             delivery TEXT UNIQUE NOT NULL,
             hook TEXT NOT NULL,
             body BLOB NOT NULL,
             created INTEGER NOT NULL DEFAULT (unixepoch()),
             attempts INTEGER NOT NULL DEFAULT 0,
             due INTEGER NOT NULL DEFAULT 0,
             gap INTEGER NOT NULL DEFAULT 0,
             scope INTEGER NOT NULL DEFAULT 0,
             chat INTEGER, mid INTEGER,
             CHECK ((chat IS NULL) = (mid IS NULL))
         );
         CREATE INDEX IF NOT EXISTS by_hook ON jobs(hook);
         CREATE INDEX IF NOT EXISTS by_message ON jobs(scope,chat,mid) WHERE mid IS NOT NULL;
         CREATE TABLE IF NOT EXISTS subscriptions(
             hook TEXT PRIMARY KEY, pending INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS totals (
             id INTEGER PRIMARY KEY CHECK (id=1),
             pending INTEGER NOT NULL DEFAULT 0,
             bytes INTEGER NOT NULL DEFAULT 0,
             delivered INTEGER NOT NULL DEFAULT 0,
             failed INTEGER NOT NULL DEFAULT 0,
             dropped INTEGER NOT NULL DEFAULT 0,
             suppressed INTEGER NOT NULL DEFAULT 0,
             gaps INTEGER NOT NULL DEFAULT 0
         );
         INSERT OR IGNORE INTO totals(id) VALUES(1);
         CREATE TRIGGER IF NOT EXISTS queued AFTER INSERT ON jobs BEGIN
             UPDATE totals SET pending=pending+1, bytes=bytes+length(new.body), gaps=gaps+new.gap;
             INSERT INTO subscriptions(hook,pending) VALUES(new.hook,1)
                 ON CONFLICT(hook) DO UPDATE SET pending=pending+1;
         END;
         CREATE TRIGGER IF NOT EXISTS removed AFTER DELETE ON jobs BEGIN
             UPDATE totals SET pending=pending-1, bytes=bytes-length(old.body);
             UPDATE subscriptions SET pending=pending-1 WHERE hook=old.hook;
         END;",
    )?;
    Ok(db)
}

pub(super) fn status(root: &Path) -> Result<Value> {
    let mut db = open(root)?;
    let tx = db.transaction()?;
    let mut result = tx.query_row(
        "SELECT pending, bytes, delivered, failed, dropped, (SELECT created FROM jobs ORDER BY id LIMIT 1),
          suppressed,gaps FROM totals",
        [],
        |row| {
            Ok(json!({
                "pending":row.get::<_,i64>(0)?,
                "pending_bytes":row.get::<_,i64>(1)?,
                "delivered":row.get::<_,i64>(2)?,
                "failed":row.get::<_,i64>(3)?,
                "dropped":row.get::<_,i64>(4)?,
                "oldest_unix":row.get::<_,Option<i64>>(5)?,
                "suppressed":row.get::<_,i64>(6)?,
                "gaps":row.get::<_,i64>(7)?,
            }))
        },
    )?;
    let mut counts = json!({});
    let mut stmt = tx.prepare("SELECT hook,pending FROM subscriptions WHERE pending>0")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        counts[row.get::<_, String>(0)?] = json!(row.get::<_, i64>(1)?);
    }
    result["pending_by_hook"] = counts;
    Ok(result)
}

fn body(mut payload: Value, id: &str) -> Result<Vec<u8>> {
    payload["event_id"] = json!(id);
    Ok(serde_json::to_vec(&payload)?)
}

// Reserve space for a gap marker even at capacity. Coalesce a run of gaps
// only when a second marker is queued behind the one potentially in flight.
fn gap(tx: &Transaction<'_>, key: &str, payload: &[u8]) -> Result<()> {
    tx.execute(
        "INSERT INTO jobs(delivery,hook,body,gap)
         SELECT ?1,?2,?3,1 WHERE
         (SELECT coalesce(sum(gap),0) FROM
            (SELECT gap FROM jobs WHERE hook=?2 ORDER BY id DESC LIMIT 2))<2",
        params![event_id(), key, payload],
    )?;
    Ok(())
}

// Changing a recipient or narrowing its policy may never redirect old
// deliveries. Retain matching rows indefinitely and signal the offline gap.
fn reconcile(db: &mut Connection, hooks: &[Hook], account: i64) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute("CREATE TEMP TABLE active(hook TEXT PRIMARY KEY)", [])?;
    let id = event_id();
    for hook in hooks {
        let key = hook.key();
        tx.execute("INSERT INTO active VALUES(?1)", [&key])?;
        if tx.execute(
            "INSERT OR IGNORE INTO subscriptions(hook) VALUES(?1)",
            [&key],
        )? == 0
        {
            gap(&tx, &key, &body(hook.resync(account, "restart"), &id)?)?;
        }
    }
    let n = tx.execute(
        "DELETE FROM jobs WHERE hook NOT IN (SELECT hook FROM active)",
        [],
    )?;
    tx.execute(
        "DELETE FROM subscriptions WHERE hook NOT IN (SELECT hook FROM active)",
        [],
    )?;
    tx.execute("UPDATE totals SET suppressed=suppressed+?1", [n])?;
    tx.execute("DROP TABLE active", [])?;
    tx.commit()?;
    Ok(())
}

struct Record {
    key: String,
    payload: Vec<u8>,
    overflow: Vec<u8>,
    message: Option<(i64, i64)>,
}

fn put(tx: &Transaction<'_>, scope: i64, item: &Record) -> Result<()> {
    let (chat, mid) = item.message.unzip();
    let inserted = item.payload.len() <= MAX_PAYLOAD
        && tx.execute(
            "INSERT INTO jobs(delivery,hook,body,scope,chat,mid)
         SELECT ?1,?2,?3,?4,?5,?6 FROM totals WHERE pending<?7 AND bytes+length(?3)<=?8
          AND coalesce((SELECT pending FROM subscriptions WHERE hook=?2),0)<?9",
            params![
                event_id(),
                item.key,
                item.payload,
                scope,
                chat,
                mid,
                MAX_JOBS,
                MAX_BYTES,
                PER_HOOK
            ],
        )? == 1;
    if !inserted {
        tx.execute("UPDATE totals SET dropped=dropped+1", [])?;
        gap(tx, &item.key, &item.overflow)?;
    }
    Ok(())
}

fn next(db: &mut Connection, key: &str) -> Result<Option<Job>> {
    Ok(db
        .query_row(
            "SELECT delivery,body,attempts,max(0,due-unixepoch()),chat,mid
         FROM jobs WHERE hook=?1 ORDER BY id LIMIT 1",
            [key],
            |row| {
                Ok(Job {
                    delivery: row.get(0)?,
                    body: row.get(1)?,
                    attempts: row.get(2)?,
                    wait: row.get(3)?,
                    message: row.get::<_, Option<i64>>(4)?.zip(row.get(5)?),
                })
            },
        )
        .optional()?)
}

fn finish(db: &mut Connection, job: &Job, outcome: Outcome) -> Result<()> {
    let tx = db.transaction()?;
    match outcome {
        Outcome::Retry(_) | Outcome::Failed => {
            let base = 2_u64 << job.attempts.min(10);
            let delay = base + rand::thread_rng().gen_range(0..=base / 2);
            let after = match outcome {
                Outcome::Retry(n) => n.min(3600),
                _ => 900, // Configuration or policy failure. Hold FIFO until fixed.
            };
            let n = tx.execute(
                "UPDATE jobs SET attempts=attempts+1,due=unixepoch()+?1 WHERE delivery=?2",
                params![delay.max(after), job.delivery],
            )?;
            if n > 0 {
                tx.execute("UPDATE totals SET failed=failed+1", [])?;
                if (job.attempts + 1).is_power_of_two() {
                    eprintln!(
                        "Webhook delivery {} remains pending after {} attempts",
                        job.delivery,
                        job.attempts + 1
                    );
                }
            }
        }
        Outcome::Delivered | Outcome::Suppress => {
            let n = tx.execute("DELETE FROM jobs WHERE delivery=?1", [&job.delivery])?;
            if n > 0 {
                let success = outcome == Outcome::Delivered;
                tx.execute(
                    "UPDATE totals SET delivered=delivered+?1,suppressed=suppressed+?2",
                    params![success, !success],
                )?;
            }
        }
        Outcome::Paused => {}
    }
    tx.commit()?;
    Ok(())
}
#[derive(Clone)]
struct Queue {
    db: Arc<Mutex<Connection>>,
    socket: PathBuf,
    device: Option<crate::applications::NotificationGrant>,
}

impl Queue {
    fn new(root: &Path, db: Connection) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            socket: root.join("receiver.sock"),
            device: None,
        }
    }
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shared = self.db.clone();
        spawn_blocking(move || {
            let mut db = shared
                .lock()
                .map_err(|_| anyhow!("Webhook database lock poisoned"))?;
            operation(&mut db)
        })
        .await?
    }

    async fn pending(&self, delivery: &str) -> Result<bool> {
        let id = delivery.to_owned();
        let device = self.device.clone();
        self.run(move |db| {
            if let Some(grant) = device {
                if !grant.active()? {
                    return Ok(false);
                }
            }
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE delivery=?1)",
                [id],
                |row| row.get(0),
            )?)
        })
        .await
    }

    async fn work(
        &self,
        hook: &Hook,
        wake: &Notify,
        limit: &Semaphore,
        td: &dyn Telegram,
    ) -> Result<()> {
        let key = hook.key();
        loop {
            if !td.is_ready() {
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            let id = key.clone();
            let Some(mut job) = self.run(move |db| next(db, &id)).await? else {
                wake.notified().await;
                continue;
            };
            if job.wait > 0 {
                tokio::select! {
                    _=sleep(Duration::from_secs(job.wait.min(3600)))=>{},
                    _=wake.notified()=>{},
                }
                continue;
            }
            if let Some(grant) = &self.device {
                job.body = grant.event(&job.body)?;
            }
            let permit = limit.acquire().await?;
            let outcome = self.dispatch(td, hook, &job).await;
            drop(permit);
            if outcome != Outcome::Paused {
                self.run(move |db| finish(db, &job, outcome)).await?;
            }
        }
    }

    async fn dispatch(&self, td: &dyn Telegram, hook: &Hook, job: &Job) -> Outcome {
        if !td.is_ready() {
            return Outcome::Paused;
        }
        // Revalidate content even on the first attempt. The queue may have
        // survived a restart, loss of membership or missed TDLib deletions.
        if let Some((chat, mid)) = job.message {
            let current =
                tokio::time::timeout(Duration::from_secs(5), read::raw_message(td, chat, mid))
                    .await;
            match current {
                Ok(Ok(raw)) if !read::restricted(&raw) => {}
                Ok(
                    Ok(_)
                    | Err(crate::Error::NotFound | crate::Error::Forbidden | crate::Error::Invalid),
                ) => return Outcome::Suppress,
                _ => return Outcome::Retry(0),
            }
        }
        if !td.is_ready() {
            return Outcome::Paused;
        }
        transport::send(hook, job, self, td).await
    }
}

pub(super) struct Outbox {
    pub(super) account: i64,
    queue: Queue,
    signals: HashMap<String, Arc<Notify>>,
    // Dropping the JoinSet aborts workers, leaving pending rows for restart.
    _workers: JoinSet<()>,
}

impl Outbox {
    pub(super) async fn start(root: &Path, hooks: &[Hook], td: Arc<dyn Telegram>) -> Result<Self> {
        let account = config::account_id(root)?;
        let root = root.to_owned();
        let subscriptions = hooks.to_vec();
        let queue = spawn_blocking(move || -> Result<Queue> {
            let mut db = open(&root)?;
            reconcile(&mut db, &subscriptions, account)?;
            let mut queue = Queue::new(&root, db);
            if crate::managed::worker_name().is_some() {
                queue.device = crate::applications::NotificationGrant::load(&root, account)?;
            }
            Ok(queue)
        })
        .await??;
        let mut workers = JoinSet::new();
        let mut signals = HashMap::new();
        let limit = Arc::new(Semaphore::new(8));
        for hook in hooks {
            let hook = hook.clone();
            let wake = Arc::new(Notify::new());
            signals.insert(hook.key(), wake.clone());
            let queue = queue.clone();
            let limit = limit.clone();
            let td = td.clone();
            workers.spawn(async move {
                loop {
                    if queue.work(&hook, &wake, &limit, td.as_ref()).await.is_err() {
                        eprintln!("Webhook queue unavailable. Retrying in five seconds.");
                        sleep(Duration::from_secs(5)).await;
                    }
                }
            });
        }
        Ok(Self {
            account,
            queue,
            signals,
            _workers: workers,
        })
    }

    pub(super) async fn gap(&self, hooks: &[Hook], reason: &str) -> Result<()> {
        let id = event_id();
        let mut markers = Vec::new();
        for hook in hooks {
            markers.push((hook.key(), body(hook.resync(self.account, reason), &id)?));
        }
        self.queue
            .run(move |db| {
                let tx = db.transaction()?;
                for (key, bytes) in markers {
                    gap(&tx, &key, &bytes)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        for hook in hooks {
            self.signals[&hook.key()].notify_one();
        }
        Ok(())
    }

    pub(super) async fn persist(
        &self,
        chat: Option<i64>,
        items: Vec<(&Hook, Value)>,
        id: &str,
        raw: &Value,
    ) -> Result<()> {
        let purge = invalidated(raw);
        if items.is_empty() && purge.is_empty() {
            return Ok(());
        }
        let scope = chat.unwrap_or(0);
        let mut records = Vec::with_capacity(items.len());
        let mut signals = Vec::with_capacity(items.len());
        for (hook, payload) in items {
            ensure!(
                hook.chat == chat && hook.account_updates == chat.is_none(),
                "Webhook scope mismatch"
            );
            let key = hook.key();
            let signal = self
                .signals
                .get(&key)
                .ok_or_else(|| anyhow!("Unknown webhook"))?;
            let message = reference(&payload, raw)?;
            records.push(Record {
                key,
                payload: body(payload, id)?,
                message,
                overflow: body(hook.resync(self.account, "capacity"), id)?,
            });
            signals.push(signal);
        }
        let removed = self
            .queue
            .run(move |db| {
                let tx = db.transaction()?;
                let mut removed = 0;
                for (origin, mid) in purge {
                    removed += tx.execute(
                        "DELETE FROM jobs WHERE scope=?1 AND chat=?2 AND mid=?3",
                        params![scope, origin, mid],
                    )?;
                }
                if removed > 0 {
                    tx.execute("UPDATE totals SET suppressed=suppressed+?1", [removed])?;
                }
                for record in records {
                    put(&tx, scope, &record)?;
                }
                tx.commit()?;
                Ok(removed)
            })
            .await?;
        if removed > 0 {
            for signal in self.signals.values() {
                signal.notify_one();
            }
        } else {
            for signal in signals {
                signal.notify_one();
            }
        }
        Ok(())
    }
}

fn reference(payload: &Value, raw: &Value) -> Result<Option<(i64, i64)>> {
    let pair = if payload["message"].is_object() && payload["message"]["type"] != "restricted" {
        let value = &payload["message"];
        value["chat_id"]
            .as_str()
            .and_then(|id| id.parse::<i64>().ok())
            .zip(value["id"].as_str().and_then(|id| id.parse::<i64>().ok()))
    } else if payload["update"]["message"].is_object() && raw["@type"] == "updateNewMessage" {
        raw["message"]["chat_id"]
            .as_i64()
            .zip(raw["message"]["id"].as_i64())
    } else {
        return Ok(None);
    };
    let (chat, mid) = pair.ok_or_else(|| anyhow!("Missing webhook message identity"))?;
    ensure!(
        crate::access::valid_chat(chat) && mid > 0,
        "Invalid webhook message identity"
    );
    Ok(Some((chat, mid)))
}

fn invalidated(raw: &Value) -> Vec<(i64, i64)> {
    let Some(chat) = raw["chat_id"].as_i64() else {
        return vec![];
    };
    match raw["@type"].as_str() {
        Some("updateDeleteMessages") if raw["from_cache"] == false => raw["message_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .map(|mid| (chat, mid))
            .collect(),
        Some("updateMessageContent") if expired(&raw["new_content"]) => raw["message_id"]
            .as_i64()
            .map(|id| (chat, id))
            .into_iter()
            .collect(),
        _ => vec![],
    }
}

#[cfg(test)]
impl Outbox {
    pub(super) fn offline(root: &Path, hooks: &[Hook]) -> Result<Self> {
        let account = config::account_id(root)?;
        let mut db = open(root)?;
        reconcile(&mut db, hooks, account)?;
        Ok(Self {
            account,
            queue: Queue::new(root, db),
            signals: hooks
                .iter()
                .map(|h| (h.key(), Arc::new(Notify::new())))
                .collect(),
            _workers: JoinSet::new(),
        })
    }
}

#[cfg(test)]
mod tests;
