//! A bundle initializes an empty profile once. Publish only a verified, selected
//! installation by renaming it on the same filesystem as the running account.
use crate::{config, storage::Storage};
use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::Args;
use std::{
    collections::HashSet,
    env,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const MAX_INPUT: u64 = 256 * 1024 * 1024;
const MAX_PLAIN: u64 = 512 * 1024 * 1024;
const MARKER: &str = ".octogram-imported";

#[derive(Args)]
pub struct Import {
    /// Read a local encrypted session bundle on first start.
    #[arg(long, env = "OCTOGRAM_SESSION_FILE")]
    session_file: Option<PathBuf>,
    /// Fetch a direct HTTPS session bundle on first start. No redirects.
    #[arg(long, env = "OCTOGRAM_SESSION_URL", hide_env_values = true)]
    session_url: Option<String>,
    /// File containing the bundle key. Never pass the key itself.
    #[arg(long, env = "OCTOGRAM_SESSION_KEY_FILE")]
    session_key_file: Option<PathBuf>,
    /// Select the first (a, default) or second (b) account in a LiveTest bundle.
    #[arg(long, env = "OCTOGRAM_SESSION_PROFILE", value_parser = ["a", "b"])]
    session_profile: Option<String>,
}

/// All CLI operations resolve imported state here, including logout cleanup.
/// A directory called "session" alone is never enough to switch accounts.
pub fn active(base: &Path) -> Result<PathBuf> {
    let dir = base.join("session");
    if !base.join("account").try_exists()?
        && dir.is_dir()
        && !dir.is_symlink()
        && dir.join(MARKER).try_exists()?
    {
        return config::private_dir(Some(dir));
    }
    Ok(base.to_owned())
}

impl Import {
    pub fn enabled(&self) -> bool {
        self.session_file.is_some()
            || self.session_url.is_some()
            || self.session_key_file.is_some()
            || self.session_profile.is_some()
    }

    pub async fn install(&self, state: &Storage) -> Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        let root = &state.root;
        let guard = File::open(root)?;
        guard
            .try_lock()
            .context("A session import is in progress")?;
        // An existing account always wins, even if an old URL or secret mount
        // is no longer available. Never replace a partial or revoked profile.
        if state.account_root()?.join("account").try_exists()? {
            return Ok(());
        }
        ensure!(
            !state.signed_out()?,
            "Telegram signed out. Run octogram setup to authorize this profile again."
        );
        for entry in fs::read_dir(root)? {
            ensure!(
                entry?.file_name() == "accounts",
                "Session import requires an empty account directory"
            );
        }
        let key = key_file(
            self.session_key_file
                .as_deref()
                .context("Session import requires --session-key-file")?,
        )?;
        let work = tempfile::tempdir_in(root)?;
        let dir = work.path();
        let mut file = File::create_new(dir.join("bundle.gpg"))?;
        match (&self.session_file, &self.session_url) {
            (Some(path), None) => {
                let mut source = regular_file(path)?.take(MAX_INPUT + 1);
                let size = io::copy(&mut source, &mut file)?;
                ensure!((1..=MAX_INPUT).contains(&size), "Invalid session file size");
            }
            (None, Some(url)) => download(url, &mut file).await?,
            _ => bail!("Set exactly one of --session-file and --session-url"),
        }
        drop(file);
        decrypt(dir, key)?;
        let profile = self.session_profile.as_deref().unwrap_or("a");
        let selected = extract(dir, profile)?;
        let id = config::account_id(&selected)?.to_string();
        config::validate_bundle(&selected)?;
        if dir.join("targets.json").is_file() {
            let targets: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join("targets.json"))?)?;
            ensure!(targets[profile] == id, "LiveTest account mismatch");
        }
        File::create_new(selected.join(MARKER))?.sync_all()?;
        File::open(&selected)?.sync_all()?;
        ensure!(
            !root.join("account").try_exists()? && !root.join("session").try_exists()?,
            "Account changed during session import"
        );
        fs::rename(selected, root.join("session"))?;
        guard.sync_all()?;
        Ok(())
    }
}

fn regular_file(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "Expected a regular session file"
    );
    Ok(file)
}

fn key_file(path: &Path) -> Result<File> {
    let mut file = regular_file(path)?;
    ensure!(
        file.metadata()?.permissions().mode() & 0o077 == 0,
        "Use a private session key file (0400 or 0600)"
    );
    let mut bytes = Vec::new();
    (&mut file).take(66).read_to_end(&mut bytes)?;
    let key = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    ensure!(
        key.len() == 64 && key.iter().all(u8::is_ascii_hexdigit),
        "Invalid session key file"
    );
    file.rewind()?;
    Ok(file)
}

async fn download(url: &str, file: &mut File) -> Result<()> {
    let mut client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60));
    if let Some(path) = env::var_os("SSL_CERT_FILE") {
        for ca in reqwest::Certificate::from_pem_bundle(&fs::read(path)?)? {
            client = client.add_root_certificate(ca);
        }
    }
    // A signed URL can include a credential. Never propagate reqwest's URL.
    let mut response = client
        .build()?
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("Session download failed. Check the direct HTTPS URL"))?;
    ensure!(
        response.status() == reqwest::StatusCode::OK
            && response.content_length().is_none_or(|n| n <= MAX_INPUT),
        "Expected a direct HTTPS download of at most 256 MiB"
    );
    let mut size = 0;
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Session download interrupted"))?
    {
        size += bytes.len() as u64;
        ensure!(size <= MAX_INPUT, "Session download exceeds 256 MiB");
        file.write_all(&bytes)?;
    }
    ensure!(size > 0, "Empty session download");
    Ok(())
}

// Never inherit API secrets, TAR_OPTIONS, or per-user GnuPG configuration.
// Bound listing/status output and suppress diagnostics containing member names.
fn checked(command: &mut Command) -> Result<String> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut child = command
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Session import requires gpg and GNU tar")?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(LIMIT + 1)
        .read_to_end(&mut output)?;
    ensure!(
        child.wait()?.success() && output.len() as u64 <= LIMIT,
        "Session bundle verification failed. Check the archive and key."
    );
    Ok(String::from_utf8(output)?)
}

fn decrypt(dir: &Path, key: File) -> Result<()> {
    let status = checked(Command::new("gpg").current_dir(dir).stdin(key).args([
        "--no-options",
        "--homedir",
        ".",
        "--batch",
        "--pinentry-mode",
        "loopback",
        "--no-autostart",
        "--no-symkey-cache",
        "--passphrase-fd",
        "0",
        "--status-fd",
        "1",
        "--max-output",
        &MAX_PLAIN.to_string(),
        "--output",
        "bundle.tar",
        "--decrypt",
        "bundle.gpg",
    ]))?;
    ensure!(
        status.lines().any(|s| s == "[GNUPG:] DECRYPTION_OKAY")
            && status.lines().any(|s| s == "[GNUPG:] GOODMDC"),
        "Expected an integrity-protected encrypted session"
    );
    Ok(())
}

fn extract(dir: &Path, profile: &str) -> Result<PathBuf> {
    // List absolute paths verbatim and reject escaped names. Use the same
    // immutable, integrity-checked input for listing and extraction.
    let listing = checked(Command::new("tar").current_dir(dir).args([
        "--list",
        "--verbose",
        "--numeric-owner",
        "--absolute-names",
        "--quoting-style=c",
        "--file=bundle.tar",
    ]))?;
    let mut entries = HashSet::new();
    let mut total = 0;
    for line in listing.lines() {
        let (meta, quoted) = line.split_once('"').context("Invalid session archive")?;
        let name = quoted.strip_suffix('"').context("Invalid archive path")?;
        let directory = meta.starts_with('d');
        let path = name.strip_suffix('/').unwrap_or(name);
        ensure!(
            (directory || meta.starts_with('-'))
                && directory == name.ends_with('/')
                && !path.contains(['\\', '"'])
                && !path.split('/').any(|p| matches!(p, "" | "." | ".."))
                && entries.insert(path),
            "Unsafe or duplicate session archive entry"
        );
        let size: u64 = meta
            .split_ascii_whitespace()
            .nth(2)
            .context("Missing archive file size")?
            .parse()?;
        ensure!(size <= MAX_PLAIN - total, "Session archive too large");
        total += size;
        let (base, item) = path.split_once('/').unwrap_or((path, ""));
        let allowed = match item {
            "" => directory,
            "credentials.json" | "account" => !directory && size <= 4096,
            "db" | "files" => directory,
            other => other.starts_with("db/") || other.starts_with("files/"),
        };
        ensure!(
            (matches!(base, "session" | "a" | "b") && allowed)
                || (path == "targets.json" && !directory && size <= 4096),
            "Unexpected session archive entry"
        );
    }

    let mut tar = Command::new("tar");
    tar.current_dir(dir).args([
        "--extract",
        "--no-same-owner",
        "--no-same-permissions",
        "--keep-old-files",
        "--file=bundle.tar",
        "--",
    ]);
    let name = if entries.contains("session") {
        ensure!(
            profile == "a"
                && entries
                    .iter()
                    .all(|p| *p == "session" || p.starts_with("session/")),
            "Expected a single session or a LiveTest pair"
        );
        "session"
    } else {
        ensure!(
            entries.contains("a") && entries.contains("b") && entries.contains("targets.json"),
            "Incomplete LiveTest bundle"
        );
        tar.arg("targets.json");
        profile
    };
    checked(tar.arg(name))?;
    let selected = config::private_dir(Some(dir.join(name)))?;
    ensure!(selected.join("db").is_dir(), "Missing session database");
    Ok(selected)
}
