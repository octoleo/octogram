//! Application registration is local. Only the managed listener can pair
//! an installation, and only a verified login can publish a new profile.
mod devices;
mod http;
mod pairing;
mod proof;
mod registry;
#[cfg(test)]
mod tests;

use crate::{config, managed::Profile, storage, td};
use anyhow::{ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use hmac::{Hmac, Mac};
pub(crate) use http::Service;
use rand::{rngs::OsRng, RngCore};
pub use registry::{manage, Command};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

const PAIR_TTL: u64 = 600;
const ACCESS_TTL: u64 = 900;
const MARKER: &str = ".application-device";

fn valid_id(id: &str) -> bool {
    storage::valid_name(id)
}
fn secret(prefix: &str) -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Clone)]
struct Registry {
    base: PathBuf,
    dir: PathBuf,
}

// Only a server-generated random name can identify an application device.
// Never interpret a caller's device_id as a filesystem path.
fn device_name(id: &str) -> bool {
    id.starts_with("dev_") && id.len() == 47 && valid_id(id)
}

#[derive(Serialize, Deserialize)]
struct Keys {
    profile: String,
    seed: [u8; 32],
}

impl Keys {
    // Independent purposes. The worker sees only the derived TDLib key
    // and a digest of the internal grant. Neither credential is returned.
    fn derive(&self, purpose: &[u8]) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.seed).expect("fixed-length HMAC key");
        mac.update(purpose);
        mac.finalize().into_bytes().into()
    }
    fn bearer(&self) -> String {
        format!(
            "og_{}",
            URL_SAFE_NO_PAD.encode(self.derive(b"octogram/application/grant/v1"))
        )
    }
}

impl Registry {
    fn keys(&self, id: &str) -> Result<Keys> {
        ensure!(device_name(id), "Invalid device");
        let text = config::read_private(&self.dir.join(format!("{id}.json")))?
            .context("Missing device keys")?;
        Ok(serde_json::from_str(&text)?)
    }
    fn credentials(&self, id: &str) -> Result<config::Credentials> {
        let keys = self.keys(id)?;
        let app = self.telegram(&keys.profile)?;
        Ok(config::Credentials {
            api_id: app.api_id,
            hash: app.hash,
            key: STANDARD.encode(keys.derive(b"octogram/application/database/v1")),
        })
    }

    fn prepare(&self, id: &str, profile: &str) -> Result<()> {
        ensure!(device_name(id), "Invalid device");
        self.telegram(profile)?;
        let dir = self.base.join("managed").join(id);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        config::save_new(&dir, MARKER, id.as_bytes())?;
        let mut seed = [0; 32];
        OsRng.try_fill_bytes(&mut seed)?;
        let keys = Keys {
            profile: profile.to_owned(),
            seed,
        };
        config::save_new(
            &self.dir,
            &format!("{id}.json"),
            &serde_json::to_vec(&keys)?,
        )?;
        Profile::existing(&self.base, id)?.state()?;
        Ok(())
    }
}

pub(crate) fn is_device(dir: &Path) -> bool {
    dir.join(MARKER).exists()
}

fn device_registry(root: &Path) -> Result<Option<(Registry, String)>> {
    let dir = root.parent().context("Missing worker directory")?;
    let Some(id) = config::read_private(&dir.join(MARKER))? else {
        return Ok(None);
    };
    ensure!(
        dir.file_name().is_some_and(|name| name == id.as_str()),
        "Device name changed"
    );
    let base = dir
        .parent()
        .and_then(Path::parent)
        .context("Invalid device layout")?;
    let registry = Registry {
        base: base.to_owned(),
        dir: base.join("applications"),
    };
    Ok(Some((registry, id)))
}

pub(crate) fn worker_credentials(root: &Path) -> Result<Option<config::Credentials>> {
    device_registry(root)?
        .map(|(registry, id)| registry.credentials(&id))
        .transpose()
}

/// Check enrollment immediately before each notification, including retries.
/// Token rotation has no effect on an installation's notification preference.
#[derive(Clone)]
pub(crate) struct NotificationGrant {
    registry: Registry,
    device: String,
    account: i64,
}

impl NotificationGrant {
    pub fn load(root: &Path, account: i64) -> Result<Option<Self>> {
        let Some((registry, device)) = device_registry(root)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            registry,
            device,
            account,
        }))
    }

    pub fn active(&self) -> Result<bool> {
        Ok(self.registry.db()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices d JOIN apps a ON d.client=a.client AND d.revision=a.revision
             WHERE d.device=?1 AND d.account=?2 AND d.notifications=1 AND d.revoked=0
             AND d.expires>unixepoch() AND a.status!='disabled')",
            rusqlite::params![self.device,self.account], |r|r.get(0))?)
    }

    pub fn event(&self, body: &[u8]) -> Result<Vec<u8>> {
        let mut payload: serde_json::Value = serde_json::from_slice(body)?;
        ensure!(
            payload.is_object()
                && payload.get("chat_id").is_some()
                && payload
                    .as_object()
                    .is_some_and(|fields| fields.keys().all(|k| matches!(
                        k.as_str(),
                        "type" | "chat_id" | "message_ids" | "event_id" | "reason"
                    ))),
            "Unexpected application webhook payload"
        );
        payload["device_id"] = serde_json::json!(self.device);
        Ok(serde_json::to_vec(&payload)?)
    }
}

/// Private child process. No credential ever appears in argv.
pub async fn worker(base: &Path, device: &str, qr: bool, logout: bool) -> Result<()> {
    ensure!(device_name(device), "Invalid device");
    let profile = Profile::existing(base, device)?;
    let _lease = profile.lease()?;
    ensure!(!profile.enabled()?, "Device is already active");
    let root = profile.state()?;
    let keys = worker_credentials(&root)?.context("Unregistered device")?;
    if logout {
        td::logout(&root, keys).await
    } else {
        td::pair(&root, keys, qr).await
    }
}
