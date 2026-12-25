// The real registry and per-account SQLite stores, with a synthetic Telegram
// identity in place of the private TDLib child. No global environment changes.
use super::{registry::Policy, secret, Command, Registry};
use crate::{access::Store, config, managed::Profile, Error};
use anyhow::{Context, Result};
use clap::Parser;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, sync::Barrier, thread};
use tempfile::TempDir;

#[derive(Parser)]
struct Application {
    #[command(subcommand)]
    command: Command,
}

fn cli(registry: &Registry, args: &str) -> Result<()> {
    let cmd = Application::try_parse_from(
        ["application"]
            .into_iter()
            .chain(args.split_ascii_whitespace()),
    )?;
    super::manage(&registry.base, cmd.command)
}

fn fixture() -> Result<(TempDir, Registry, Policy)> {
    let dir = tempfile::tempdir()?;
    config::private_dir(Some(dir.path().join("managed")))?;
    let registry = Registry::open(dir.path())?;
    config::save_new(
        &registry.dir,
        "telegram-default.json",
        br#"{"api_id":12345,"hash":"0123456789abcdef0123456789abcdef"}"#,
    )?;
    cli(
        &registry,
        "create reader --name Reader --public --scope messages:read --chat -42 --max-devices 2",
    )?;
    let (p, open) = registry.policy("reader")?.context("missing reader")?;
    assert!(open);
    Ok((dir, registry, p))
}

#[derive(Deserialize)]
struct Device {
    device_id: String,
    access_token: String,
    refresh_token: String,
    device_expires_at: u64,
}

fn prepare(registry: &Registry, p: &Policy) -> Result<(String, Profile)> {
    let id = secret("dev_");
    registry.reserve(p, "key", &id).expect("free device slot");
    registry.prepare(&id, &p.profile)?;
    let profile = Profile::existing(&registry.base, &id)?;
    config::private_dir(Some(profile.state()?.join("db")))?;
    Ok((id, profile))
}

fn connect(registry: &Registry, p: &Policy) -> Result<Device> {
    let (id, profile) = prepare(registry, p)?;
    config::pin_account(&profile.state()?, 7)?;
    Ok(serde_json::from_value(registry.issue(&id, p)?)?)
}

#[test]
fn pause_preserves_existing_access_but_policy_replacement_requires_new_consent() -> Result<()> {
    let (_dir, registry, policy) = fixture()?;
    let device = connect(&registry, &policy)?;
    let (pending, _) = prepare(&registry, &policy)?;
    cli(&registry, "pause reader")?;
    let (paused, open) = registry.policy("reader")?.unwrap();
    assert!(!open);
    assert_eq!(paused.metadata(open)["registration_open"], false);
    assert!(!registry.pending(&pending)?);
    assert!(registry.reserve(&policy, "key", &secret("dev_")).is_err());
    assert!(registry.lookup(&device.access_token, "key")?.is_some());

    cli(&registry, "resume reader")?;
    assert!(!registry.pending(&pending)?);
    cli(&registry, "update reader --name Reader --oauth-client-id reader-native --scope messages:read,media:read --chat -42 --qr-only")?;
    let (updated, open) = registry.policy("reader")?.unwrap();
    assert!(open);
    assert_ne!(policy.revision, updated.revision);
    let info = updated.metadata(open);
    assert_eq!(info["enrollment"], "oauth");
    assert_eq!(info["oauth_client_id"], "reader-native");
    assert_eq!(info["methods"], json!(["qr"]));
    assert_eq!(info["allowed"], json!(["media:read", "messages:read"]));
    for field in ["profile", "chat_ids", "keys", "api_id", "hash"] {
        assert!(info.get(field).is_none());
    }
    assert!(registry.reserve(&policy, "key", &secret("dev_")).is_err());
    assert!(registry.lookup(&device.access_token, "key")?.is_none());
    assert!(registry
        .refresh("reader", "key", &device.refresh_token)?
        .is_none());
    Ok(())
}

#[test]
fn invalid_policies_leave_the_registered_permissions_intact() -> Result<()> {
    let (_dir, registry, policy) = fixture()?;
    for scope in [
        "tdlib:client",
        "chats:create",
        "bots:send",
        "media:sign",
        "messages:view",
        "unknown",
    ] {
        let cmd = format!("update reader --name Reader --public --scope {scope} --all-chats");
        assert!(cli(&registry, &cmd).is_err(), "{scope}");
    }
    for id in ["0", "777000", "424000", "-2000000000000"] {
        let cmd = format!("update reader --name Reader --public --scope messages:read --chat {id}");
        assert!(cli(&registry, &cmd).is_err(), "{id}");
    }
    assert_eq!(
        registry.policy("reader")?.unwrap().0.revision,
        policy.revision
    );
    Ok(())
}

#[test]
fn pending_and_connected_devices_share_the_limit_until_expiry() -> Result<()> {
    let (_dir, registry, policy) = fixture()?;
    let device = connect(&registry, &policy)?;
    let (pending, _) = prepare(&registry, &policy)?;
    let next = secret("dev_");
    assert!(matches!(
        registry.reserve(&policy, "another", &next),
        Err(Error::Busy)
    ));
    registry.db()?.execute(
        "UPDATE devices SET expires=unixepoch() WHERE device=?1",
        [&pending],
    )?;
    assert!(!registry.pending(&pending)?);
    registry.reserve(&policy, "another", &next).unwrap();

    let access = registry.lookup(&device.access_token, "key")?.unwrap();
    registry.db()?.execute(
        "UPDATE devices SET expires=unixepoch(), access_until=unixepoch() WHERE device=?1",
        [&device.device_id],
    )?;
    assert!(!registry.active(&access)?);
    assert!(registry.lookup(&device.access_token, "key")?.is_none());
    assert!(registry
        .refresh("reader", "key", &device.refresh_token)?
        .is_none());
    registry
        .reserve(&policy, "replacement", &secret("dev_"))
        .unwrap();
    Ok(())
}

#[test]
fn only_verified_accounts_receive_grants_and_only_digests_are_stored() -> Result<()> {
    let (_dir, registry, policy) = fixture()?;
    let (id, profile) = prepare(&registry, &policy)?;
    let state = profile.state()?;
    assert!(registry.issue(&id, &policy).is_err());
    assert!(!state.join("access.sqlite3").exists() && !profile.enabled()?);
    config::pin_account(&state, 7)?;
    let device: Device = serde_json::from_value(registry.issue(&id, &policy)?)?;
    assert!(registry.issue(&id, &policy).is_err());
    let (access, refresh): (Vec<u8>, Vec<u8>) = registry.db()?.query_row(
        "SELECT access,refresh FROM devices WHERE device=?1",
        [&id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(access, Sha256::digest(&device.access_token).to_vec());
    assert_eq!(refresh, Sha256::digest(&device.refresh_token).to_vec());
    let store = Store::open(&state)?;
    let private = registry.lookup(&device.access_token, "key")?.unwrap();
    assert!(store.lookup(&device.access_token)?.is_none());
    assert_eq!(store.lookup(&private.bearer)?.unwrap().account_id, 7);

    fs::write(state.join("account"), "8")?;
    assert!(profile.verify_identity().is_err());
    assert!(store.lookup(&private.bearer).is_err());
    assert!(registry
        .refresh("reader", "key", &device.refresh_token)?
        .is_none());
    Ok(())
}

#[test]
fn simultaneous_refresh_rotates_once_without_extending_device_lifetime() -> Result<()> {
    let (_dir, registry, policy) = fixture()?;
    let device = connect(&registry, &policy)?;
    let previous = registry.lookup(&device.access_token, "key")?.unwrap();
    let start = Barrier::new(2);
    let refresh = || {
        start.wait();
        registry.refresh("reader", "key", &device.refresh_token)
    };
    let (a, b) = thread::scope(|s| {
        let other = s.spawn(refresh);
        (refresh(), other.join().unwrap())
    });
    let (a, b) = (a?, b?);
    assert_ne!(a.is_some(), b.is_some());
    let rotated: Device = serde_json::from_value(a.or(b).unwrap())?;
    assert_eq!(rotated.device_id, device.device_id);
    assert_eq!(rotated.device_expires_at, device.device_expires_at);
    assert!(!registry.active(&previous)?);
    assert!(registry.lookup(&rotated.access_token, "key")?.is_some());
    assert!(registry
        .refresh("reader", "key", &device.refresh_token)?
        .is_none());
    assert!(registry
        .refresh("reader", "key", &rotated.refresh_token)?
        .is_some());
    Ok(())
}

#[test]
fn notifications_follow_one_installation_and_never_expose_account_details() -> Result<()> {
    let (_dir, r, _) = fixture()?;
    let path = r.dir.join("receivers.json");
    let hooks = json!([{"name":"alerts","url":"https://example.org/private-notice",
        "secret":"0123456789abcdef0123456789abcdef","chat":-42}]);
    config::save_new(&r.dir, "receivers.json", &serde_json::to_vec(&hooks)?)?;
    cli(&r, &format!("update reader --name Reader --public --chat -42 --scope messages:read,events:read --webhooks {}",path.display()))?;
    let (mut p, open) = r.policy("reader")?.unwrap();
    let metadata = p.metadata(open);
    assert_eq!(metadata["webhook_origins"], json!(["https://example.org"]));
    assert!(!metadata.to_string().contains("private-notice"));
    let device = connect(&r, &p)?;
    let root = Profile::existing(&r.base, &device.device_id)?.state()?;
    let config: serde_json::Value =
        serde_json::from_str(&config::read_private(&root.join("webhooks.json"))?.unwrap())?;
    assert_eq!(config["account_id"], 7);
    assert_eq!(config["hooks"][0]["payload"], "event");
    let grant = super::NotificationGrant::load(&root, 7)?.unwrap();
    assert!(grant.active()?);
    assert!(!super::NotificationGrant::load(&root, 8)?
        .unwrap()
        .active()?);
    let event = br#"{"chat_id":"-42","type":"new","message_ids":["13"],"event_id":"a"}"#;
    let body: serde_json::Value = serde_json::from_slice(&grant.event(event)?)?;
    assert_eq!(body["device_id"], device.device_id);
    assert!(!body.to_string().contains("account_id"));
    assert!(grant
        .event(br#"{"chat_id":"-42","message":"private"}"#)
        .is_err());
    p.webhooks = None;
    let other = connect(&r, &p)?;
    let other_root = Profile::existing(&r.base, &other.device_id)?.state()?;
    assert!(!other_root.join("webhooks.json").exists());
    assert!(!super::NotificationGrant::load(&other_root, 7)?
        .unwrap()
        .active()?);
    cli(&r, "pause reader")?;
    assert!(grant.active()?);
    r.revoke(&device.device_id)?;
    assert!(!grant.active()?);
    Ok(())
}
