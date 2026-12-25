//! Operator profiles and private, server-named application devices.
//! Each registration pins one verified Telegram identity.
mod gateway;
mod supervisor;

use crate::{config, session, storage};
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Write},
    os::fd::AsFd,
    os::unix::fs::OpenOptionsExt,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

pub use gateway::serve_worker;
pub use supervisor::run;

static WORKER: OnceLock<String> = OnceLock::new();

pub fn worker_name() -> Option<&'static str> {
    WORKER.get().map(String::as_str)
}

#[derive(Subcommand)]
pub enum Command {
    /// Sign in, import a package, or re-enable a retained profile.
    Add {
        name: String,
        #[command(flatten)]
        session: session::Import,
    },
    /// Show local account identities, worker PIDs and readiness as JSON.
    List,
    /// Show the current state of one registered account.
    Status { name: String },
    /// Restart just this account, for example after changing its webhooks.
    Restart { name: String },
    /// Stop serving this account. Retain private state for recovery or reactivation.
    Remove { name: String },
}

#[derive(Clone, Debug)]
pub struct Profile {
    name: String,
    dir: PathBuf,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Registration {
    account_id: i64,
    generation: String,
}

#[derive(Serialize, Deserialize)]
struct Runtime {
    generation: String,
    status: String,
    pid: Option<u32>,
}

fn save(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&serde_json::to_vec(value)?)?;
    temp.as_file().sync_all()?;
    temp.persist(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn registry(base: &Path) -> Result<PathBuf> {
    config::private_dir(Some(base.join("managed")))
}

fn names(dir: &Path) -> Result<Vec<String>> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string() {
            if storage::valid_name(&name) && entry.file_type()?.is_dir() {
                all.push(name);
            }
        }
    }
    all.sort_unstable();
    Ok(all)
}

impl Profile {
    fn open(dir: &Path, name: &str, create: bool) -> Result<Self> {
        ensure!(
            storage::valid_name(name),
            "Use 1-64 ASCII letters, digits, _ or - for the account name"
        );
        let path = dir.join(name);
        let dir = if create {
            config::private_dir(Some(path))?
        } else {
            config::check_private_dir(&path).context("Unknown or unsafe managed account")?;
            path
        };
        Ok(Self {
            name: name.into(),
            dir,
        })
    }

    pub fn existing(base: &Path, name: &str) -> Result<Self> {
        Self::open(&registry(base)?, name, false)
    }

    pub fn state(&self) -> Result<PathBuf> {
        config::private_dir(Some(self.dir.join("state")))
    }

    fn lease_file(&self) -> Result<File> {
        Ok(File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(self.dir.join("worker.lock"))?)
    }

    pub fn lease(&self) -> Result<File> {
        let file = self.lease_file()?;
        file.try_lock().context("The account is in use")?;
        Ok(file)
    }

    fn registration(&self) -> Result<Option<Registration>> {
        config::read_private(&self.dir.join("enabled.json"))?
            .map(|s| serde_json::from_str(&s).context("Invalid managed account registration"))
            .transpose()
    }

    pub fn verify_identity(&self) -> Result<()> {
        if let Some(record) = self.registration()? {
            ensure!(
                config::account_id(&session::active(&self.state()?)?)? == record.account_id,
                "Managed account identity mismatch"
            );
        }
        Ok(())
    }

    pub fn enabled(&self) -> Result<bool> {
        self.dir
            .join("enabled.json")
            .try_exists()
            .map_err(Into::into)
    }

    pub(crate) fn enable(&self, account_id: i64) -> Result<()> {
        save(
            &self.dir,
            "enabled.json",
            &Registration {
                account_id,
                generation: format!("{:032x}", rand::random::<u128>()),
            },
        )
    }

    fn runtime(&self, registration: &Registration, status: &str, pid: Option<u32>) -> Result<()> {
        save(
            &self.dir,
            "runtime.json",
            &Runtime {
                generation: registration.generation.clone(),
                status: status.into(),
                pid,
            },
        )
    }

    fn status(&self) -> Result<Value> {
        let root = self.dir.join("state");
        let record = match self.registration() {
            Ok(value) => value,
            Err(_) => {
                return Ok(
                    json!({"name":self.name,"account_id":null,"status":"invalid","pid":null}),
                )
            }
        };
        let id = config::account_id(&session::active(&root)?).ok();
        let mut status = if record.is_some() {
            "stopped"
        } else {
            "disabled"
        }
        .to_string();
        let mut pid = None;
        if let Some(record) = record {
            if root.join(storage::SIGNED_OUT).try_exists()?
                || root.join(storage::REVOKED).try_exists()?
            {
                status = "signed_out".into();
            } else if record.account_id != id.unwrap_or_default() {
                status = "invalid".into();
            } else if matches!(
                File::open(self.dir.parent().unwrap())?.try_lock_shared(),
                Err(TryLockError::WouldBlock)
            ) {
                status = "starting".into();
                if let Some(data) = config::read_private(&self.dir.join("runtime.json"))? {
                    let current: Runtime = serde_json::from_str(&data)?;
                    if current.generation == record.generation {
                        status = current.status;
                        pid = current.pid;
                    }
                }
            }
        }
        Ok(json!({"name":self.name, "account_id":id, "status":status, "pid":pid}))
    }

    async fn add(&self, session: session::Import) -> Result<()> {
        let _lease = self.lease()?;
        ensure!(
            !self.enabled()?,
            "Managed account already enabled. Remove it before reconfiguration."
        );
        let state = storage::Storage::open(
            self.state()?,
            None,
            if session.enabled() {
                storage::OpenMode::Import
            } else {
                storage::OpenMode::Interactive
            },
        )?;
        let result = async {
            if session.enabled() {
                ensure!(!state.account_root()?.join("account").try_exists()?, "Refusing to replace retained state. Re-enable without import flags or use another name.");
                session.install(&state).await?;
            } else if !state.account_root()?.join("account").try_exists()? {
                crate::execute(crate::Command::Setup, Some(&state)).await?;
            }
            let root = state.account_root()?;
            config::validate_bundle(&root)?;
            ensure!(root.join("db").is_dir(), "Missing Telegram database");
            config::account_id(&root)
        }.await;
        state.finish()?;
        self.enable(result?)
    }

    pub(crate) async fn remove(&self) -> Result<()> {
        match fs::remove_file(self.dir.join("enabled.json")) {
            Ok(()) => File::open(&self.dir)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // Once disabled, even a concurrent worker spawn must re-read the
        // registration under this lease before it can open Telegram.
        let file = self.lease_file()?;
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                match file.try_lock() {
                    Ok(()) => return Ok::<(), io::Error>(()),
                    Err(TryLockError::WouldBlock) => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    Err(TryLockError::Error(e)) => return Err(e),
                }
            }
        })
        .await
        .context("Account disabled, still waiting for worker shutdown")??;
        Ok(())
    }
}

pub async fn manage(base: &Path, command: Command) -> Result<()> {
    let dir = registry(base)?;
    let name = match &command {
        Command::List => {
            let rows: Vec<_> = names(&dir)?
                .into_iter()
                .filter(|name| {
                    !crate::applications::is_device(&dir.join(name))
                        || dir.join(name).join("enabled.json").exists()
                })
                .map(|name| {
                    Profile::open(&dir, &name, false)
                        .and_then(|p| p.status())
                        .unwrap_or_else(|_| json!({"name":name,"status":"invalid"}))
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
            return Ok(());
        }
        Command::Add { name, .. }
        | Command::Status { name }
        | Command::Restart { name }
        | Command::Remove { name } => name,
    };
    let profile = Profile::open(&dir, name, matches!(command, Command::Add { .. }))?;
    ensure!(
        !crate::applications::is_device(&profile.dir)
            || matches!(command, Command::Status { .. } | Command::Restart { .. }),
        "Use application revoke to disconnect a paired device"
    );
    let guard = File::open(&profile.dir)?;
    if !matches!(command, Command::Status { .. }) {
        guard
            .try_lock()
            .context("Another account change is in progress")?;
    }
    match command {
        Command::Add { session, .. } => profile.add(session).await?,
        Command::Remove { .. } => profile.remove().await?,
        Command::Restart { .. } => {
            let record = profile.registration()?.context("Account is disabled")?;
            ensure!(
                config::account_id(&session::active(&profile.state()?)?)? == record.account_id,
                "Account identity mismatch"
            );
            profile.enable(record.account_id)?;
        }
        Command::Status { .. } => {}
        Command::List => unreachable!(),
    }
    println!("{}", profile.status()?);
    Ok(())
}

pub fn prepare_worker(root: &Path, name: &str, generation: &str) -> Result<File> {
    UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?)
        .peer_addr()
        .context("Worker must be launched by the manager")?;
    let parent = root.parent().context("Missing worker profile")?;
    ensure!(
        parent.file_name().is_some_and(|n| n == name) && storage::valid_name(name),
        "Invalid worker profile"
    );
    let profile = Profile {
        name: name.into(),
        dir: parent.to_owned(),
    };
    let lease = profile.lease()?;
    let record = profile.registration()?.context("Account disabled")?;
    ensure!(record.generation == generation, "Registration changed");
    // Allow pending revocation cleanup before opening the database.
    if !root.join(storage::REVOKED).try_exists()? {
        ensure!(
            config::account_id(&session::active(root)?)? == record.account_id,
            "Managed account identity mismatch"
        );
    }
    WORKER
        .set(name.to_owned())
        .map_err(|_| anyhow::anyhow!("Worker already initialized"))?;
    Ok(lease)
}
