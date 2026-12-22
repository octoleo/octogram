//! The queue stores payload bytes, never credentials or destination URLs.
//! A delivery remains on disk until the receiving service acknowledges it.
//! A crash between HTTP success and SQLite commit can repeat the same ID.
mod transport;

use super::Hook;
use anyhow::{anyhow, ensure, Result};
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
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

const MAX_ATTEMPTS: u32 = 8;
pub(super) const MAX_PAYLOAD: usize = 256 * 1024;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_JOBS: usize = 10_000;
const PER_HOOK: usize = 1_000;

struct Job {
    delivery: String,
    body: Vec<u8>,
    attempts: u32,
    wait: u64,
}

fn open(root: &Path) -> Result<Connection> {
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
         CREATE TABLE IF NOT EXISTS jobs (
             id INTEGER PRIMARY KEY,
             delivery TEXT UNIQUE NOT NULL,
             hook TEXT NOT NULL,
             body BLOB NOT NULL,
             created INTEGER NOT NULL DEFAULT (unixepoch()),
             attempts INTEGER NOT NULL DEFAULT 0,
             due INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS by_hook ON jobs(hook);
         CREATE INDEX IF NOT EXISTS by_age ON jobs(created);
         CREATE TABLE IF NOT EXISTS totals (
             id INTEGER PRIMARY KEY CHECK (id=1),
             pending INTEGER NOT NULL DEFAULT 0,
             bytes INTEGER NOT NULL DEFAULT 0,
             delivered INTEGER NOT NULL DEFAULT 0,
             failed INTEGER NOT NULL DEFAULT 0,
             dropped INTEGER NOT NULL DEFAULT 0
         );
         INSERT OR IGNORE INTO totals(id) VALUES(1);
         CREATE TRIGGER IF NOT EXISTS queued AFTER INSERT ON jobs BEGIN
             UPDATE totals SET pending=pending+1, bytes=bytes+length(new.body);
         END;
         CREATE TRIGGER IF NOT EXISTS removed AFTER DELETE ON jobs BEGIN
             UPDATE totals SET pending=pending-1, bytes=bytes-length(old.body);
         END;",
    )?;
    Ok(db)
}

pub(super) fn status(root: &Path) -> Result<Value> {
    let mut db = open(root)?;
    let tx = db.transaction()?;
    let mut result = tx.query_row(
        "SELECT pending, bytes, delivered, failed, dropped, (SELECT min(created) FROM jobs)
         FROM totals",
        [],
        |row| {
            Ok(json!({
                "pending":row.get::<_,i64>(0)?,
                "pending_bytes":row.get::<_,i64>(1)?,
                "delivered":row.get::<_,i64>(2)?,
                "failed":row.get::<_,i64>(3)?,
                "dropped":row.get::<_,i64>(4)?,
                "oldest_unix":row.get::<_,Option<i64>>(5)?,
            }))
        },
    )?;
    let mut counts = json!({});
    let mut stmt = tx.prepare("SELECT hook, count(*) FROM jobs GROUP BY hook")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        counts[row.get::<_, String>(0)?] = json!(row.get::<_, i64>(1)?);
    }
    result["pending_by_hook"] = counts;
    Ok(result)
}

// A config edit must never forward old events to a new recipient, or send
// queued full messages to a receiver downgraded to event metadata.
fn reconcile(db: &mut Connection, keys: &[String]) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute("CREATE TEMP TABLE active(hook TEXT PRIMARY KEY)", [])?;
    for key in keys {
        tx.execute("INSERT INTO active VALUES(?1)", [key])?;
    }
    let n = tx.execute(
        "DELETE FROM jobs WHERE hook NOT IN (SELECT hook FROM active)
         OR created<=unixepoch()-86400",
        [],
    )?;
    tx.execute("UPDATE totals SET dropped=dropped+?1", [n])?;
    tx.execute("DROP TABLE active", [])?;
    tx.commit()?;
    Ok(())
}

fn put(db: &mut Connection, key: &str, body: &[u8]) -> Result<()> {
    let tx = db.transaction()?;
    let n = if body.len() > MAX_PAYLOAD {
        0
    } else {
        let delivery = format!("{:032x}", rand::random::<u128>());
        tx.execute(
            "INSERT INTO jobs(delivery,hook,body)
             SELECT ?1,?2,?3 FROM totals WHERE pending<?4 AND bytes+length(?3)<=?5
             AND (SELECT count(*) FROM jobs WHERE hook=?2)<?6",
            params![delivery, key, body, MAX_JOBS, MAX_BYTES, PER_HOOK],
        )?
    };
    if n == 0 {
        tx.execute("UPDATE totals SET dropped=dropped+1", [])?;
    }
    tx.commit()?;
    ensure!(n == 1, "Webhook queue or payload limit reached");
    Ok(())
}

fn next(db: &mut Connection, key: &str) -> Result<Option<Job>> {
    let tx = db.transaction()?;
    let expired = tx.execute("DELETE FROM jobs WHERE created<=unixepoch()-86400", [])?;
    if expired > 0 {
        tx.execute("UPDATE totals SET dropped=dropped+?1", [expired])?;
    }
    let job = tx
        .query_row(
            "SELECT delivery, body, attempts, max(0, due-unixepoch())
         FROM jobs WHERE hook=?1 ORDER BY id LIMIT 1",
            [key],
            |row| {
                Ok(Job {
                    delivery: row.get(0)?,
                    body: row.get(1)?,
                    attempts: row.get(2)?,
                    wait: row.get(3)?,
                })
            },
        )
        .optional()?;
    tx.commit()?;
    Ok(job)
}

fn finish(db: &mut Connection, job: &Job, outcome: Outcome) -> Result<()> {
    let tx = db.transaction()?;
    match outcome {
        Outcome::Retry(after) if job.attempts + 1 < MAX_ATTEMPTS => {
            let base = 2_u64 << job.attempts;
            let delay = base + rand::thread_rng().gen_range(0..=base / 2);
            tx.execute(
                "UPDATE jobs SET attempts=attempts+1, due=unixepoch()+?1 WHERE delivery=?2",
                params![delay.max(after.min(3600)), job.delivery],
            )?;
        }
        _ => {
            let n = tx.execute("DELETE FROM jobs WHERE delivery=?1", [&job.delivery])?;
            let success = outcome == Outcome::Delivered;
            if n > 0 {
                tx.execute(
                    "UPDATE totals SET delivered=delivered+?1, failed=failed+?2",
                    params![success, !success],
                )?;
                if !success {
                    eprintln!("Webhook delivery {} failed", job.delivery);
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[derive(Clone)]
struct Queue(Arc<Mutex<Connection>>);

impl Queue {
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shared = self.0.clone();
        spawn_blocking(move || {
            let mut db = shared
                .lock()
                .map_err(|_| anyhow!("Webhook database lock poisoned"))?;
            operation(&mut db)
        })
        .await?
    }

    async fn work(&self, hook: &Hook, wake: &Notify, limit: &Semaphore) -> Result<()> {
        let key = hook.key();
        loop {
            let id = key.clone();
            let Some(job) = self.run(move |db| next(db, &id)).await? else {
                wake.notified().await;
                continue;
            };
            if job.wait > 0 {
                sleep(Duration::from_secs(job.wait.min(3600))).await;
                continue;
            }
            let permit = limit.acquire().await?;
            let outcome = transport::send(hook, &job).await;
            drop(permit);
            self.run(move |db| finish(db, &job, outcome)).await?;
        }
    }
}

pub(super) struct Outbox {
    queue: Queue,
    signals: HashMap<String, Arc<Notify>>,
    // Dropping the JoinSet aborts workers, leaving pending rows for restart.
    _workers: JoinSet<()>,
}

impl Outbox {
    pub(super) async fn start(root: &Path, hooks: &[Hook]) -> Result<Self> {
        for hook in hooks {
            validate_url(&hook.url)?;
        }
        let keys: Vec<_> = hooks.iter().map(Hook::key).collect();
        let root = root.to_owned();
        let queue = spawn_blocking(move || -> Result<Queue> {
            let mut db = open(&root)?;
            reconcile(&mut db, &keys)?;
            Ok(Queue(Arc::new(Mutex::new(db))))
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
            workers.spawn(async move {
                loop {
                    if queue.work(&hook, &wake, &limit).await.is_err() {
                        eprintln!("Webhook queue unavailable. Retrying in five seconds.");
                        sleep(Duration::from_secs(5)).await;
                    }
                }
            });
        }
        Ok(Self {
            queue,
            signals,
            _workers: workers,
        })
    }

    pub(super) async fn enqueue(&self, hook: &Hook, payload: Vec<u8>) -> Result<()> {
        let key = hook.key();
        let signal = self
            .signals
            .get(&key)
            .ok_or_else(|| anyhow!("Unknown webhook"))?;
        self.queue.run(move |db| put(db, &key, &payload)).await?;
        signal.notify_one();
        Ok(())
    }
}

#[cfg(test)]
impl Outbox {
    /// Inspect real queue rows before any network worker consumes them.
    pub(super) fn offline(root: &Path, hooks: &[Hook]) -> Result<Self> {
        Ok(Self {
            queue: Queue(Arc::new(Mutex::new(open(root)?))),
            signals: hooks
                .iter()
                .map(|h| (h.key(), Arc::new(Notify::new())))
                .collect(),
            _workers: JoinSet::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn retry_survives_restart_in_order_without_blocking_a_second_consumer() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let mut db = open(root)?;
        put(&mut db, "a", b"one")?;
        put(&mut db, "b", b"one")?;
        put(&mut db, "a", b"two")?;
        let first = next(&mut db, "a")?.unwrap();
        finish(&mut db, &first, Outcome::Retry(u64::MAX))?;
        drop(db);

        let mut db = open(root)?;
        reconcile(&mut db, &["a".into(), "b".into()])?;
        let retry = next(&mut db, "a")?.unwrap();
        assert_eq!(retry.delivery, first.delivery);
        assert_eq!(retry.body, first.body);
        assert_eq!(retry.attempts, 1);
        assert!((1..=3600).contains(&retry.wait));
        let other = next(&mut db, "b")?.unwrap();
        assert_ne!(other.delivery, first.delivery);
        assert_eq!(other.wait, 0);
        finish(&mut db, &other, Outcome::Delivered)?;
        let info = status(root)?;
        assert_eq!(info["pending"], 2);
        assert_eq!(info["pending_bytes"], 6);
        assert_eq!(info["pending_by_hook"], json!({"a":2}));
        assert_eq!(info["delivered"], 1);
        finish(&mut db, &retry, Outcome::Delivered)?;
        assert_eq!(next(&mut db, "a")?.unwrap().body, b"two");
        Ok(())
    }

    #[test]
    fn exhausted_and_permanent_failures_leave_the_queue() -> Result<()> {
        let dir = tempdir()?;
        let mut db = open(dir.path())?;
        put(&mut db, "a", b"one")?;
        for attempt in 0..MAX_ATTEMPTS {
            let job = next(&mut db, "a")?.unwrap();
            assert_eq!(job.attempts, attempt);
            finish(&mut db, &job, Outcome::Retry(0))?;
        }
        assert!(next(&mut db, "a")?.is_none());
        put(&mut db, "a", b"two")?;
        let rejected = next(&mut db, "a")?.unwrap();
        finish(&mut db, &rejected, Outcome::Failed)?;
        let info = status(dir.path())?;
        assert_eq!(info["failed"], 2);
        assert_eq!(info["pending"], 0);
        assert_eq!(info["pending_bytes"], 0);
        assert_eq!(info["oldest_unix"], Value::Null);
        Ok(())
    }

    #[test]
    fn oversized_expired_and_reconfigured_jobs_are_counted_and_never_replayed() -> Result<()> {
        let dir = tempdir()?;
        let mut db = open(dir.path())?;
        assert!(put(&mut db, "a", &vec![0; MAX_PAYLOAD + 1]).is_err());
        put(&mut db, "a", b"expired")?;
        db.execute("UPDATE jobs SET created=unixepoch()-86401", [])?;
        put(&mut db, "old", b"private")?;
        put(&mut db, "a", b"live")?;
        reconcile(&mut db, &["a".into(), "replacement".into()])?;
        assert!(next(&mut db, "old")?.is_none());
        assert!(next(&mut db, "replacement")?.is_none());
        assert_eq!(next(&mut db, "a")?.unwrap().body, b"live");
        let info = status(dir.path())?;
        assert_eq!(info["dropped"], 3);
        assert_eq!(info["pending_bytes"], 4);
        reconcile(&mut db, &[])?;
        assert_eq!(status(dir.path())?["pending"], 0);
        Ok(())
    }

    #[test]
    fn full_destination_queue_preserves_capacity_for_other_hooks() -> Result<()> {
        let dir = tempdir()?;
        let mut db = open(dir.path())?;
        db.execute(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<?1)
             INSERT INTO jobs(delivery,hook,body) SELECT i,'a',x'00' FROM seq",
            [PER_HOOK],
        )?;
        assert!(put(&mut db, "a", b"rejected").is_err());
        put(&mut db, "b", b"ok")?;
        let info = status(dir.path())?;
        assert_eq!(info["dropped"], 1);
        assert_eq!(info["pending"], PER_HOOK + 1);
        Ok(())
    }

    #[test]
    fn requires_private_storage() -> Result<()> {
        let dir = tempdir()?;
        drop(open(dir.path())?);
        let path = dir.path().join("webhooks.sqlite3");
        let mode = path.metadata()?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
        assert!(open(dir.path()).is_err());
        Ok(())
    }
}
