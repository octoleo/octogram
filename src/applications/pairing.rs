//! One bounded, private TDLib process per in-progress login. An installation
//! can only poll its own transaction. A poll after Telegram authorization
//! is the single-use exchange that commits the verified profile.
use super::{devices::digest, registry::Policy, secret, Registry, PAIR_TTL};
use crate::{config, managed::Profile, storage, Error};
use anyhow::{ensure, Context, Result};
use futures_util::{stream, StreamExt};
use jsonwebtoken::get_current_timestamp as now;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env, fs,
    net::IpAddr,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

#[derive(Default)]
struct Limits {
    starts: HashMap<IpAddr, Vec<u64>>,
    phones: HashMap<[u8; 32], Vec<u64>>,
}

fn allow<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, Vec<u64>>,
    key: K,
    count: usize,
    period: u64,
) -> Result<(), Error> {
    let time = now();
    map.retain(|_, hits| {
        hits.retain(|t| t.saturating_add(period) > time);
        !hits.is_empty()
    });
    if map.len() >= 4096 && !map.contains_key(&key) {
        return Err(Error::Busy);
    }
    let hits = map.entry(key).or_default();
    if hits.len() >= count {
        return Err(Error::Busy);
    }
    hits.push(time);
    Ok(())
}

pub(super) struct Sessions {
    registry: Registry,
    active: Mutex<HashMap<[u8; 32], Arc<Login>>>,
    capacity: Arc<Semaphore>,
    limits: Mutex<Limits>,
}

struct Login {
    id: String,
    key: String,
    policy: Policy,
    running: AsyncMutex<Option<Running>>,
}
struct Running {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    state: Value,
    _slot: OwnedSemaphorePermit,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    state: Option<String>,
    value: Option<String>,
}

impl Registry {
    fn child(&self, id: &str) -> Result<Command> {
        let mut cmd = Command::new(env::current_exe()?);
        cmd.process_group(0)
            .env_clear()
            .kill_on_drop(true)
            .arg("--state-dir")
            .arg(&self.base)
            .arg("pair-worker")
            .arg(id)
            .stderr(Stdio::null());
        for k in [
            "PATH",
            "HOME",
            "LANG",
            "SSL_CERT_FILE",
            "OCTOGRAM_TDLIB",
            "OCTOGRAM_FIXTURE",
        ] {
            if let Some(v) = env::var_os(k) {
                cmd.env(k, v);
            }
        }
        Ok(cmd)
    }

    async fn clean(&self, id: &str) -> Result<()> {
        ensure!(super::device_name(id), "Invalid device");
        let dir = self.base.join("managed").join(id);
        if dir.try_exists()? {
            ensure!(
                config::read_private(&dir.join(super::MARKER))?.as_deref() == Some(id),
                "Unowned profile"
            );
            let profile = Profile::existing(&self.base, id)?;
            profile.remove().await?;
            let root = profile.state()?;
            if root.join("account").try_exists()?
                && !root.join(storage::SIGNED_OUT).exists()
                && !root.join(storage::REVOKED).exists()
            {
                let mut cmd = self.child(id)?;
                let status = timeout(
                    Duration::from_secs(90),
                    cmd.arg("--logout")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .status(),
                )
                .await??;
                ensure!(status.success(), "Remote logout incomplete");
            }
            let _guard = profile.lease()?;
            ensure!(!profile.enabled()?, "Profile reactivated");
            fs::remove_dir_all(&dir)?;
        }
        match fs::remove_file(self.dir.join(format!("{id}.json"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.db()?
            .execute("DELETE FROM devices WHERE device=?1 AND revoked=1", [id])?;
        Ok(())
    }

    fn retired(&self) -> Result<Vec<String>> {
        let db = self.db()?;
        db.execute(
            "UPDATE devices SET revoked=1 WHERE revoked=0 AND expires<=unixepoch()",
            [],
        )?;
        let mut stmt = db.prepare("SELECT device FROM devices WHERE revoked=1")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

impl Running {
    fn spawn(registry: &Registry, id: &str, qr: bool, slot: OwnedSemaphorePermit) -> Result<Self> {
        let mut cmd = registry.child(id)?;
        if qr {
            cmd.arg("--qr");
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let lines = BufReader::new(child.stdout.take().context("Missing pairing pipe")?).lines();
        Ok(Self {
            child,
            lines,
            state: json!({"state":"starting"}),
            _slot: slot,
        })
    }
    async fn send(&mut self, msg: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&msg)?;
        ensure!(line.len() < 8192, "Answer too long");
        line.push(b'\n');
        timeout(
            Duration::from_secs(2),
            self.child
                .stdin
                .as_mut()
                .context("Closed input")?
                .write_all(&line),
        )
        .await??;
        self.state = json!({"state":"pending"});
        Ok(())
    }
    async fn poll(&mut self) -> Result<()> {
        // Drain replaced QR URLs, never serve an obsolete queued value.
        for _ in 0..8 {
            let wait = if matches!(self.state["state"].as_str(), Some("starting" | "pending")) {
                120
            } else {
                1
            };
            let Ok(next) = timeout(Duration::from_millis(wait), self.lines.next_line()).await
            else {
                break;
            };
            let value: Value = serde_json::from_str(&next?.context("Login ended")?)?;
            self.state = value;
            if self.state["state"] == "ready" {
                break;
            }
        }
        Ok(())
    }
    async fn cancel(mut self) {
        self.child.stdin.take();
        let _ = timeout(Duration::from_secs(40), self.child.wait()).await;
    }
}

impl Sessions {
    pub fn new(registry: Registry) -> Result<Arc<Self>> {
        // The registry is owned by the single locked manager. Pending
        // exchanges cannot outlive its private pipes.
        registry
            .db()?
            .execute("UPDATE devices SET revoked=1 WHERE account IS NULL", [])?;
        Ok(Arc::new(Self {
            registry,
            active: Mutex::default(),
            capacity: Arc::new(Semaphore::new(8)),
            limits: Mutex::default(),
        }))
    }

    pub fn begin(&self, ip: IpAddr, policy: Policy, key: String, qr: bool) -> Result<Value, Error> {
        allow(
            &mut self.limits.lock().map_err(|_| Error::Unavailable)?.starts,
            ip,
            8,
            60,
        )?;
        let slot = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let id = secret("dev_");
        let token = secret("op_");
        self.registry.reserve(&policy, &key, &id)?;
        let child = self
            .registry
            .prepare(&id, &policy.profile)
            .and_then(|_| Running::spawn(&self.registry, &id, qr, slot));
        let running = child.map_err(|_| {
            let _ = self.registry.revoke(&id);
            Error::Unavailable
        })?;
        self.active.lock().map_err(|_| Error::Unavailable)?.insert(
            digest(&token),
            Arc::new(Login {
                id,
                key,
                policy,
                running: AsyncMutex::new(Some(running)),
            }),
        );
        Ok(json!({"state":"starting","pairing_token":token,"expires_in":PAIR_TTL,"interval":1}))
    }

    fn forget(&self, hash: [u8; 32]) {
        if let Ok(mut map) = self.active.lock() {
            map.remove(&hash);
        }
    }

    fn check_answer(&self, state: &str, value: &str) -> Result<(), Error> {
        if value.is_empty()
            || value.len() > 1024
            || value.contains('\0')
            || !matches!(
                state,
                "phone" | "password" | "code" | "email_code" | "email_address"
            )
        {
            return Err(Error::Invalid);
        }
        if state == "phone" {
            let digits = value.strip_prefix('+').ok_or(Error::Invalid)?;
            if !(5..=15).contains(&digits.len())
                || digits.starts_with('0')
                || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(Error::Invalid);
            }
            allow(
                &mut self.limits.lock().map_err(|_| Error::Unavailable)?.phones,
                digest(value),
                3,
                600,
            )?;
        }
        Ok(())
    }

    pub async fn next(
        &self,
        client: &str,
        key: &str,
        token: &str,
        answer: Answer,
        cancel: bool,
    ) -> Result<Value, Error> {
        let hash = digest(token);
        let login = self
            .active
            .lock()
            .map_err(|_| Error::Unavailable)?
            .get(&hash)
            .filter(|l| l.policy.client_id == client && l.key == key)
            .cloned()
            .ok_or(Error::Unauthorized)?;
        let mut guard = login.running.try_lock().map_err(|_| Error::Busy)?;
        let run = guard.as_mut().ok_or(Error::Unauthorized)?;
        if !self
            .registry
            .pending(&login.id)
            .map_err(|_| Error::Unavailable)?
        {
            return Err(Error::Unauthorized);
        }
        if cancel {
            self.registry
                .revoke(&login.id)
                .map_err(|_| Error::Unavailable)?;
            self.forget(hash);
            if let Some(r) = guard.take() {
                r.cancel().await;
            }
            return Ok(Value::Null);
        }
        match (answer.state, answer.value) {
            (Some(state), Some(value)) if run.state["state"] == state => {
                self.check_answer(&state, &value)?;
                run.send(json!({"state":state,"value":value}))
                    .await
                    .map_err(|_| Error::Upstream)?;
            }
            (None, None) => {}
            _ => return Err(Error::Invalid),
        }
        if run.poll().await.is_err() {
            self.forget(hash);
            let _ = self.registry.revoke(&login.id);
            guard.take();
            return Err(Error::Upstream);
        }
        if run.state["state"] != "ready" {
            return Ok(run.state.clone());
        }
        // Consume the pairing code before crossing the commit boundary.
        let mut run = guard.take().ok_or(Error::Unauthorized)?;
        self.forget(hash);
        let result = async {
            run.send(json!({"state":"commit"})).await?;
            ensure!(
                timeout(Duration::from_secs(45), run.child.wait())
                    .await??
                    .success(),
                "Unclean login"
            );
            self.registry.issue(&login.id, &login.policy)
        }
        .await;
        result.map_err(|_| {
            let _ = self.registry.revoke(&login.id);
            Error::Unavailable
        })
    }

    pub async fn sweep(&self) -> Result<()> {
        let snapshot: Vec<_> = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("Pairing registry unavailable"))?
            .iter()
            .map(|(k, l)| (*k, l.clone()))
            .collect();
        for (hash, login) in snapshot {
            if !self.registry.pending(&login.id)? {
                let mut running = login.running.lock().await;
                self.forget(hash);
                if let Some(r) = running.take() {
                    r.cancel().await;
                }
            }
        }
        Ok(())
    }

    pub async fn retire(&self) -> Result<()> {
        let failures = stream::iter(self.registry.retired()?)
            .map(|id| async move { self.registry.clean(&id).await })
            .buffer_unordered(4)
            .filter(|r| std::future::ready(r.is_err()))
            .count()
            .await;
        if failures != 0 {
            eprintln!("{failures} device logout(s) pending. Will retry.");
        }
        Ok(())
    }
}
