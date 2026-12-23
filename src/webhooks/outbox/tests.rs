use super::super::test_hook;
use super::*;
use tempfile::{tempdir, TempDir};

fn account() -> Result<TempDir> {
    let dir = tempdir()?;
    config::pin_account(dir.path(), 42)?;
    Ok(dir)
}

pub(super) fn insert(db: &mut Connection, key: &str, payload: &[u8]) -> Result<()> {
    let tx = db.transaction()?;
    put(
        &tx,
        -7,
        &Record {
            key: key.to_owned(),
            payload: payload.to_vec(),
            message: None,
            overflow: br#"{"type":"resync","reason":"capacity"}"#.to_vec(),
        },
    )?;
    tx.commit()?;
    Ok(())
}

#[test]
fn restart_resumes_fifo_and_signals_gap_after_a_long_outage() -> Result<()> {
    let dir = account()?;
    let root = dir.path();
    let mut db = open(root)?;
    let a = test_hook();
    let mut b = a.clone();
    b.name = "other".into();
    let hooks = [a.clone(), b.clone()];
    reconcile(&mut db, &hooks, 42)?;
    insert(&mut db, &a.key(), b"one")?;
    insert(&mut db, &b.key(), b"one")?;
    insert(&mut db, &a.key(), b"two")?;
    let first = next(&mut db, &a.key())?.unwrap();
    finish(&mut db, &first, Outcome::Retry(u64::MAX))?;
    db.execute("UPDATE jobs SET created=unixepoch()-604800", [])?;
    drop(db);

    let mut db = open(root)?;
    reconcile(&mut db, &hooks, 42)?;
    let retry = next(&mut db, &a.key())?.unwrap();
    assert_eq!(retry.delivery, first.delivery);
    assert_eq!(retry.body, first.body);
    assert_eq!(retry.attempts, 1);
    assert!((1..=3600).contains(&retry.wait));
    let other = next(&mut db, &b.key())?.unwrap();
    assert_ne!(other.delivery, first.delivery);
    assert_eq!(other.wait, 0);
    finish(&mut db, &other, Outcome::Delivered)?;
    let info = status(root)?;
    assert_eq!(info["pending"], 4);
    assert_eq!(info["pending_by_hook"][a.key()], 3);
    assert_eq!(info["delivered"], 1);
    assert_eq!(info["gaps"], 2);
    finish(&mut db, &retry, Outcome::Delivered)?;
    let second = next(&mut db, &a.key())?.unwrap();
    assert_eq!(second.body, b"two");
    finish(&mut db, &second, Outcome::Delivered)?;
    let marker: Value = serde_json::from_slice(&next(&mut db, &a.key())?.unwrap().body)?;
    assert_eq!(marker["type"], "resync");
    assert_eq!(marker["reason"], "restart");
    Ok(())
}

#[test]
fn retry_does_not_expire_and_backoff_stays_bounded_until_ack() -> Result<()> {
    let dir = account()?;
    let mut db = open(dir.path())?;
    insert(&mut db, "a", b"one")?;
    for attempt in 0..90 {
        let job = next(&mut db, "a")?.unwrap();
        assert_eq!(job.attempts, attempt);
        assert!(job.wait <= 3600);
        finish(
            &mut db,
            &job,
            if attempt % 2 == 0 {
                Outcome::Retry(0)
            } else {
                Outcome::Failed
            },
        )?;
    }
    let job = next(&mut db, "a")?.unwrap();
    assert_eq!(job.attempts, 90);
    finish(&mut db, &job, Outcome::Delivered)?;
    let info = status(dir.path())?;
    assert_eq!(info["failed"], 90);
    assert_eq!(info["pending"], 0);
    assert_eq!(info["pending_bytes"], 0);
    assert_eq!(info["oldest_unix"], Value::Null);
    Ok(())
}

#[test]
fn saturation_signals_a_bounded_gap_without_losing_existing_jobs() -> Result<()> {
    let dir = account()?;
    let mut db = open(dir.path())?;
    insert(&mut db, "a", b"kept")?;
    db.execute(
        "UPDATE subscriptions SET pending=?1 WHERE hook='a'",
        [PER_HOOK],
    )?;
    for _ in 0..10 {
        insert(&mut db, "a", b"over capacity")?;
    }
    insert(&mut db, "b", b"ok")?;
    let info = status(dir.path())?;
    assert_eq!(info["dropped"], 10);
    assert_eq!(info["gaps"], 2);
    assert_eq!(info["pending"], 4);
    let kept = next(&mut db, "a")?.unwrap();
    assert_eq!(kept.body, b"kept");
    finish(&mut db, &kept, Outcome::Delivered)?;
    let gap: Value = serde_json::from_slice(&next(&mut db, "a")?.unwrap().body)?;
    assert_eq!(gap["reason"], "capacity");
    assert_eq!(next(&mut db, "b")?.unwrap().body, b"ok");
    Ok(())
}

#[test]
fn withdrawing_policy_discards_without_redirecting_backlog() -> Result<()> {
    let dir = account()?;
    let mut db = open(dir.path())?;
    let mut hook = test_hook();
    let original = hook.key();
    insert(&mut db, &original, b"private")?;
    hook.url = "https://new.example.org/".into();
    reconcile(&mut db, std::slice::from_ref(&hook), 42)?;
    assert!(next(&mut db, &original)?.is_none());
    assert!(next(&mut db, &hook.key())?.is_none());
    assert_eq!(status(dir.path())?["suppressed"], 1);
    Ok(())
}

#[test]
fn requires_private_storage_and_matching_owner() -> Result<()> {
    let dir = account()?;
    drop(open(dir.path())?);
    let path = dir.path().join("webhooks.sqlite3");
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    let other = tempdir()?;
    config::pin_account(other.path(), 43)?;
    fs::copy(&path, other.path().join("webhooks.sqlite3"))?;
    assert!(open(other.path()).is_err());
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    assert!(open(dir.path()).is_err());
    Ok(())
}

struct State(bool);

#[async_trait::async_trait]
impl Telegram for State {
    async fn request(&self, _: Value) -> Result<Value> {
        assert!(self.0, "signed-out queue queried TDLib");
        Ok(json!({"@type":"message","id":41,"chat_id":-7,"can_be_saved":true,"auto_delete_in":120}))
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Value> {
        unreachable!()
    }
    fn is_ready(&self) -> bool {
        self.0
    }
}

#[tokio::test]
async fn paused_session_never_attempts_delivery_and_expiring_retries_are_suppressed() -> Result<()>
{
    let dir = account()?;
    let mut db = open(dir.path())?;
    insert(&mut db, "a", b"private")?;
    db.execute("UPDATE jobs SET chat=-7,mid=41,attempts=10", [])?;
    let job = next(&mut db, "a")?.unwrap();
    let queue = Queue::new(dir.path(), db);
    assert_eq!(
        queue.dispatch(&State(false), &test_hook(), &job).await,
        Outcome::Paused
    );
    assert!(queue.pending(&job.delivery).await?);
    assert_eq!(
        queue.dispatch(&State(true), &test_hook(), &job).await,
        Outcome::Suppress
    );
    Ok(())
}

#[test]
fn concurrent_destinations_keep_order_and_depth_through_backlog() -> Result<()> {
    let dir = account()?;
    let mut db = open(dir.path())?;
    let hooks: Vec<_> = (0..16)
        .map(|i| {
            let mut h = test_hook();
            h.name = format!("channel-{i}");
            h
        })
        .collect();
    reconcile(&mut db, &hooks, 42)?;
    let keys: Vec<_> = hooks.iter().map(Hook::key).collect();
    // Sixteen recipients share each commit. Retain the first receiver's
    // backlog while others acknowledge, then recover from an actual reopen.
    for n in 0..256u32 {
        let tx = db.transaction()?;
        for key in &keys {
            put(
                &tx,
                -7,
                &Record {
                    key: key.clone(),
                    payload: n.to_le_bytes().to_vec(),
                    message: None,
                    overflow: vec![],
                },
            )?;
        }
        tx.commit()?;
    }
    drop(db);
    let mut db = open(dir.path())?;
    assert_eq!(status(dir.path())?["pending"], 4096);
    let slow = next(&mut db, &keys[0])?.unwrap();
    finish(&mut db, &slow, Outcome::Retry(120))?;
    for key in &keys[1..] {
        let first = next(&mut db, key)?.unwrap();
        assert_eq!(first.body, 0u32.to_le_bytes());
        finish(&mut db, &first, Outcome::Delivered)?;
        assert_eq!(next(&mut db, key)?.unwrap().body, 1u32.to_le_bytes());
    }
    assert_eq!(next(&mut db, &keys[0])?.unwrap().delivery, slow.delivery);
    assert_eq!(status(dir.path())?["pending"], 4081);
    Ok(())
}
