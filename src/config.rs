//! Interactive setup is optional. An operator may inject credentials from
//! a separate secrets manager and avoid persisting them in the state folder.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::{rngs::OsRng, RngCore};
use std::{
    env, fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub fn private_dir(dir: Option<PathBuf>) -> Result<PathBuf> {
    let path = dir
        .or_else(|| {
            env::var_os("XDG_STATE_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
                .map(|d| d.join("octogram"))
        })
        .context("Use --state-dir to select a private directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    check_private_dir(&path)?;
    Ok(path.canonicalize()?)
}

pub(crate) fn check_private_dir(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no arguments and always returns the effective UID.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.permissions().mode() & 0o077 == 0,
        "Use a private, owned directory with permissions 0700 and no symlink"
    );
    Ok(())
}

pub(crate) fn read_private(path: &Path) -> Result<Option<String>> {
    // Check permissions on the exact file read, including during atomic
    // credential changes. A symlink or FIFO must never be followed.
    match fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(mut file) => {
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                "Expected a private file with mode 0600 at {}",
                path.display()
            );
            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            Ok(Some(contents))
        }
    }
}

pub(crate) fn save_new(root: &Path, name: &str, data: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(root.join(name))?;
    fs::File::open(root)?.sync_all()?;
    Ok(())
}

pub struct Credentials {
    pub api_id: i32,
    pub hash: String,
    pub key: String,
}

pub fn credentials(root: &Path, setup: bool) -> Result<Credentials> {
    let path = root.join("credentials.json");
    let values = if let Some(saved) = read_private(&path)? {
        serde_json::from_str::<serde_json::Value>(&saved).context("Invalid credentials.json")?
    } else if setup {
        ensure!(!root.join("db").exists(),"Existing database detected. Restore credentials.json or supply all three environment variables and use octogram login.");
        eprintln!("Use your own Telegram API ID and hash from https://my.telegram.org/apps. OctoGram uses Telegram's client API. Input is hidden.");
        let id = env::var("TELEGRAM_API_ID").or_else(|_| rpassword::prompt_password("API ID: "))?;
        ensure!(
            id.parse::<i32>().is_ok_and(|i| i > 0),
            "Invalid numeric API ID"
        );
        let hash =
            env::var("TELEGRAM_API_HASH").or_else(|_| rpassword::prompt_password("API hash: "))?;
        ensure!(
            hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Expected a 32-character Telegram API hash"
        );
        let key = env::var("OCTOGRAM_DB_KEY").unwrap_or_else(|_| {
            let mut bytes = [0u8; 32];
            OsRng.fill_bytes(&mut bytes);
            STANDARD.encode(bytes)
        });
        ensure!(
            STANDARD.decode(&key).is_ok_and(|k| k.len() == 32),
            "Invalid base64 database key"
        );
        let values = serde_json::json!({"TELEGRAM_API_ID":id,"TELEGRAM_API_HASH":hash,"OCTOGRAM_DB_KEY":key});
        save_new(root, "credentials.json", &serde_json::to_vec(&values)?)?;
        eprintln!(
            "Saved private settings and database key in {}. Keep this directory private.",
            path.display()
        );
        values
    } else {
        serde_json::Value::Null
    };
    parse_credentials(&values, true)
}

/// Check the bundle itself before publication, independently of environment overrides.
pub fn validate_bundle(root: &Path) -> Result<()> {
    let saved = read_private(&root.join("credentials.json"))?.context("Missing credentials")?;
    let credentials = parse_credentials(&serde_json::from_str(&saved)?, false)?;
    ensure!(
        credentials.hash.len() == 32 && credentials.hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid Telegram API hash"
    );
    Ok(())
}

fn parse_credentials(values: &serde_json::Value, overrides: bool) -> Result<Credentials> {
    let get = |name: &str| -> Result<String> {
        let value = env::var(name)
            .ok()
            .filter(|_| overrides)
            .or_else(|| values[name].as_str().map(str::to_owned))
            .context(
                "Run octogram setup first or supply all Telegram settings in the environment",
            )?;
        ensure!(!value.is_empty() && !value.contains('\0'), "Invalid {name}");
        Ok(value)
    };
    let api_id = get("TELEGRAM_API_ID")?
        .parse()
        .context("Invalid TELEGRAM_API_ID")?;
    ensure!(api_id > 0, "Invalid TELEGRAM_API_ID");
    let hash = get("TELEGRAM_API_HASH")?;
    let key = get("OCTOGRAM_DB_KEY")?;
    ensure!(
        STANDARD.decode(&key).is_ok_and(|k| k.len() == 32),
        "OCTOGRAM_DB_KEY must be 32 bytes encoded as standard base64"
    );
    Ok(Credentials { api_id, hash, key })
}

/// Read the identity saved only after getMe verified the Telegram user.
/// A directory name, supplied phone number or grant cannot establish identity.
pub fn account_id(root: &Path) -> Result<i64> {
    let value = read_private(&root.join("account"))?
        .context("No verified Telegram account. Run octogram setup or login first.")?;
    let id = value
        .parse::<i64>()
        .context("Invalid Telegram account pin")?;
    ensure!(
        (1..=1_099_511_627_775).contains(&id) && value == id.to_string(),
        "Invalid Telegram account pin"
    );
    Ok(id)
}

/// Keeping old grants while switching accounts could expose a different
/// conversation under the same numeric Telegram chat ID.
pub fn pin_account(root: &Path, id: i64) -> Result<()> {
    ensure!((1..=1_099_511_627_775).contains(&id), "Invalid account");
    if root.join("account").try_exists()? {
        ensure!(
            account_id(root)? == id,
            "This state directory is bound to another Telegram user. Select a different account."
        );
    } else {
        save_new(root, "account", id.to_string().as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_account_switch_and_public_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = private_dir(Some(tmp.path().join("state"))).unwrap();
        assert!(account_id(&root).is_err());
        pin_account(&root, 42).unwrap();
        assert_eq!(account_id(&root).unwrap(), 42);
        pin_account(&root, 42).unwrap();
        assert!(pin_account(&root, 43).is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(Some(root)).is_err());
    }

    #[test]
    fn only_canonical_private_user_pins_are_accepted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = root.join("account");
        pin_account(root, 7)?;
        for invalid in ["", "0", "-7", "+7", "07", "7\n", "1099511627776"] {
            fs::write(&path, invalid)?;
            assert!(account_id(root).is_err(), "{invalid:?}");
        }
        fs::write(&path, "7")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(account_id(root).is_err());
        fs::remove_file(&path)?;
        save_new(root, "other", b"7")?;
        std::os::unix::fs::symlink(root.join("other"), &path)?;
        assert!(account_id(root).is_err());
        Ok(())
    }
}
