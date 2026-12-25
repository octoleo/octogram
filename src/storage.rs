//! Each named account gets a private encrypted filesystem for TDLib, SQLite,
//! downloads, incoming uploads and pending deliveries. The process which
//! releases the last lease unmounts it. Never fall back to unencrypted writes.
use crate::config;
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, TryLockError},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const MARKER: &str = ".octogram-revoked";
const SIGNED_OUT: &str = ".octogram-signed-out";

// Keep a durable tombstone outside the encrypted volume. A service restart
// must never replay an old bootstrap bundle after confirmed device logout.
fn finish_logout(dir: &Path) -> Result<()> {
    fs::rename(dir.join(MARKER), dir.join(SIGNED_OUT))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub struct Revocation {
    dir: PathBuf,
    lost: AtomicBool,
}

impl Revocation {
    /// Called directly by the receiver. A watch channel can coalesce LoggingOut
    /// and Closed, so retain the irreversible transition independently.
    pub fn record(&self) {
        self.lost.store(true, Ordering::Release);
        if self.mark().is_err() {
            eprintln!("Could not persist logout marker. Immediate cleanup required.");
        }
    }

    fn mark(&self) -> Result<()> {
        let path = self.dir.join(MARKER);
        if !path.try_exists()? {
            File::create_new(path)?.sync_all()?;
            File::open(&self.dir)?.sync_all()?;
        }
        Ok(())
    }

    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}

pub struct Storage {
    pub root: PathBuf,
    pub revoke: Arc<Revocation>,
    vault: Option<Vault>,
}

pub enum OpenMode {
    Existing,
    Interactive,
    Import,
}

fn private(path: PathBuf) -> Result<PathBuf> {
    config::private_dir(Some(path))
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

impl Storage {
    pub fn account_root(&self) -> Result<PathBuf> {
        crate::session::active(&self.root)
    }

    pub fn signed_out(&self) -> Result<bool> {
        Ok(self.revoke.dir.join(SIGNED_OUT).try_exists()?)
    }

    pub fn open(base: PathBuf, name: Option<&str>, mode: OpenMode) -> Result<Self> {
        let (root, dir, vault) = if let Some(name) = name {
            ensure!(
                valid_name(name),
                "Account names use 1-64 ASCII letters, digits, _ or -"
            );
            let profiles = private(base.join("accounts"))?;
            let dir = private(profiles.join(name))?;
            let key_dir = private(
                env::var_os("OCTOGRAM_KEY_DIR")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("HOME").map(|p| PathBuf::from(p).join(".config/octogram/keys"))
                    })
                    .context("Set OCTOGRAM_KEY_DIR outside the state directory")?,
            )?;
            ensure!(
                !key_dir.starts_with(&base),
                "Keep OCTOGRAM_KEY_DIR outside the state directory"
            );
            let vault = Vault::acquire(&dir, &key_dir, mode)?;
            (vault.mount.clone(), dir, Some(vault))
        } else {
            // Existing single-account installations may use their own encrypted mount.
            if base.join(MARKER).try_exists()? {
                clean_known(&base)?;
                bail!("Finished previous logout. Authenticate again.");
            }
            (base.clone(), base, None)
        };
        let revoke = Arc::new(Revocation {
            dir,
            lost: AtomicBool::new(false),
        });
        Ok(Self {
            root,
            revoke,
            vault,
        })
    }

    pub fn finish(mut self) -> Result<()> {
        if self.revoke.lost() {
            let marked = self.revoke.mark();
            if let Some(mut vault) = self.vault.take() {
                vault.release(true)?;
            } else {
                clean_known(&self.root)?;
            }
            marked?;
            bail!("Telegram authorization lost. Local account removed. Authenticate again.");
        }
        if let Some(mut vault) = self.vault.take() {
            vault.release(false)?;
        }
        Ok(())
    }
}

// Never recursively delete an operator-supplied directory. Legacy directories
// can contain unrelated files or sibling named accounts.
fn clean_known(base: &Path) -> Result<()> {
    let dir = crate::session::active(base)?;
    for file in [
        "credentials.json",
        "webhooks.json",
        "account",
        "access.sqlite3",
        "webhooks.sqlite3",
    ] {
        remove_file(&dir.join(file))?;
        if file.ends_with(".sqlite3") {
            for suffix in ["-shm", "-wal", "-journal"] {
                remove_file(&dir.join(format!("{file}{suffix}")))?;
            }
        }
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if matches!(name, "db" | "files")
            || name.strip_prefix("upload-").is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else if file_type.is_symlink() {
                fs::remove_file(entry.path())?;
            }
        }
    }
    File::open(dir)?.sync_all()?;
    finish_logout(base)
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

struct Vault {
    dir: PathBuf,
    mount: PathBuf,
    cipher: PathBuf,
    key: PathBuf,
    guard: File,
    lease: Option<File>,
}

fn lock_file(dir: &Path, name: &str) -> Result<File> {
    let path = dir.join(name);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Expected a regular lock file");
    Ok(file)
}

impl Vault {
    fn acquire(dir: &Path, keys: &Path, mode: OpenMode) -> Result<Self> {
        let guard = lock_file(dir, ".mount-lock")?;
        guard.lock()?;
        // Check under the mount lock before creating any volume or key. A
        // subsequent interactive setup can authorize a new profile normally.
        if matches!(mode, OpenMode::Import)
            && dir.join(SIGNED_OUT).try_exists()?
            && !dir.join(MARKER).try_exists()?
            && !dir.join("encrypted/gocryptfs.conf").try_exists()?
        {
            bail!("Telegram signed out. Run octogram setup to authorize this profile again.");
        }
        let lease = lock_file(dir, ".users")?;
        let key = keys.join(format!(
            "{:x}.key",
            Sha256::digest(dir.as_os_str().as_encoded_bytes())
        ));
        let mut vault = Self {
            dir: dir.into(),
            mount: private(dir.join("open"))?,
            cipher: private(dir.join("encrypted"))?,
            key,
            guard,
            lease: None,
        };
        if dir.join(MARKER).try_exists()? {
            lease.try_lock().context("Account logout in progress")?;
            vault.erase()?;
            bail!("Finished previous logout. Authenticate again.");
        }
        if !vault.mounted()? {
            ensure!(
                fs::read_dir(&vault.mount)?.next().is_none(),
                "Refusing non-empty account mount point"
            );
            if !vault.cipher.join("gocryptfs.conf").try_exists()? {
                ensure!(
                    !matches!(mode, OpenMode::Existing)
                        && fs::read_dir(&vault.cipher)?.next().is_none(),
                    "No encrypted account. Run setup first"
                );
                if !vault.key.try_exists()? {
                    let mut f = File::options()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&vault.key)?;
                    writeln!(f, "{}", STANDARD.encode(rand::random::<[u8; 32]>()))?;
                    f.sync_all()?;
                    File::open(keys)?.sync_all()?;
                }
                vault.run(true)?;
            }
            vault.run(false)?;
            ensure!(vault.mounted()?, "Account filesystem did not mount");
        }
        lease.lock_shared()?;
        vault.lease = Some(lease);
        vault.guard.unlock()?;
        Ok(vault)
    }

    fn mounted(&self) -> Result<bool> {
        if fs::metadata(&self.mount)?.dev() == fs::metadata(&self.dir)?.dev() {
            return Ok(false);
        }
        let escaped = |p: &Path| -> Result<String> {
            Ok(p.to_str()
                .context("Invalid mount path")?
                .replace('\\', "\\134")
                .replace(' ', "\\040")
                .replace('\t', "\\011")
                .replace('\n', "\\012"))
        };
        let target = escaped(&self.mount)?;
        let source = escaped(&self.cipher)?;
        let expected = fs::read_to_string("/proc/self/mountinfo")?
            .lines()
            .any(|line| {
                let Some((pre, post)) = line.split_once(" - ") else {
                    return false;
                };
                let mut fields = post.split_ascii_whitespace();
                pre.split_ascii_whitespace().nth(4) == Some(target.as_str())
                    && fields.next() == Some("fuse.gocryptfs")
                    && fields.next() == Some(source.as_str())
            });
        ensure!(expected, "Unexpected filesystem at account mount point");
        Ok(true)
    }

    fn run(&self, init: bool) -> Result<()> {
        ensure!(
            config::read_private(&self.key)?.is_some_and(|s| !s.trim().is_empty()),
            "Missing private account key"
        );
        let mut cmd = Command::new("/usr/bin/gocryptfs");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-q", "-nosyslog", "-passfile"])
            .arg(&self.key);
        if init {
            cmd.arg("-init");
        }
        cmd.arg(&self.cipher);
        if !init {
            cmd.arg(&self.mount);
        }
        // gocryptfs may display recovery material during initialization.
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("Named accounts require gocryptfs and FUSE")?;
        ensure!(
            status.success(),
            "Could not open encrypted account. Check gocryptfs, FUSE and private key"
        );
        Ok(())
    }

    fn unmount(&self) -> Result<()> {
        if self.mounted()? {
            let mut ok = false;
            for binary in ["/usr/bin/fusermount3", "/usr/bin/fusermount"] {
                if Command::new(binary)
                    .arg("-u")
                    .arg(&self.mount)
                    .status()
                    .is_ok_and(|s| s.success())
                {
                    ok = true;
                    break;
                }
            }
            ensure!(
                ok && !self.mounted()?,
                "Failed to unmount encrypted account"
            );
        }
        Ok(())
    }

    fn erase(&mut self) -> Result<()> {
        remove_file(&self.key)?;
        File::open(self.key.parent().unwrap())?.sync_all()?;
        self.unmount()?;
        fs::remove_dir_all(&self.cipher)?;
        finish_logout(&self.dir)
    }

    fn release(&mut self, revoke: bool) -> Result<()> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        self.guard.lock()?;
        lease.unlock()?;
        let last = match lease.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(e)) => return Err(e.into()),
        };
        if revoke || self.dir.join(MARKER).try_exists()? {
            // Destroy the local key even if a concurrent CLI is still exiting.
            remove_file(&self.key)?;
            File::open(self.key.parent().unwrap())?.sync_all()?;
            ensure!(
                last,
                "Logout key removed. Waiting for other account commands to finish cleanup"
            );
            self.erase()?;
        } else if last {
            self.unmount()?;
        }
        Ok(())
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        if self.release(false).is_err() {
            eprintln!("Encrypted account cleanup requires attention");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_out_import_does_not_recreate_a_vault() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let keys = tempfile::tempdir()?;
        File::create_new(dir.path().join(SIGNED_OUT))?;
        assert!(Vault::acquire(dir.path(), keys.path(), OpenMode::Import).is_err());
        assert!(!dir.path().join("encrypted").try_exists()?);
        assert!(fs::read_dir(keys.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn logout_is_scoped_and_restart_safe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = private(dir.path().join("account-a"))?;
        let sibling = private(dir.path().join("account-b"))?;
        fs::write(sibling.join("sentinel"), "untouched")?;
        std::os::unix::fs::symlink(&sibling, root.join("files"))?;
        fs::write(root.join("webhooks.sqlite3-wal"), "payload")?;
        fs::write(root.join("credentials.json"), "key")?;
        fs::write(root.join("keep.txt"), "unrelated")?;
        let state = Storage::open(root.clone(), None, OpenMode::Existing)?;
        state.revoke.record();
        drop(state);
        assert!(Storage::open(root.clone(), None, OpenMode::Existing).is_err());
        assert!(root.join("keep.txt").exists() && sibling.join("sentinel").exists());
        for name in ["credentials.json", "webhooks.sqlite3-wal", "files", MARKER] {
            assert!(!root.join(name).try_exists()?);
        }
        assert!(!valid_name("../account-b") && valid_name("account-a"));
        Ok(())
    }
}
