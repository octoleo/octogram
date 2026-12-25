//! Local bearer tokens and OIDC principals share the same explicit chat policy.
//! The service reads SQLite on each authorization so a separate CLI can revoke access.

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::config;
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use clap::{Args, Subcommand};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, Connection, Row, TransactionBehavior};
use serde::Serialize;
use sha2::{Digest, Sha256};

// These scopes apply to selected chats. Account-level permissions have
// separate rules below, including explicit opt-in for the TDLib client.
pub(crate) const SCOPES: &[&str] = &[
    "chats:read",
    "chats:manage",
    "messages:read",
    "messages:view",
    "messages:send",
    "messages:forward",
    "bots:send",
    "messages:edit",
    "messages:delete",
    "media:read",
    "media:sign",
    "media:send",
    "events:read",
    "members:manage",
    "sponsors:report",
];
pub(crate) const ACCOUNT_SCOPES: &[&str] = &["chats:create", "tdlib:client"];

/// Telegram login and third-party verification codes are never delegated.
pub(crate) fn service_chat(id: i64) -> bool {
    matches!(id, 777000 | 424000)
}

/// Cloud dialogs only. The gap around -2 trillion is reserved for secret chats.
/// See https://core.telegram.org/api/bots/ids for TDLib's signed ID ranges.
pub fn valid_chat(id: i64) -> bool {
    !service_chat(id)
        && matches!(
            id,
            -4_000_000_000_000..=-2_002_147_483_649
                | -1_997_852_516_352..=-1_000_000_000_001
                | -999_999_999_999..=-1
                | 1..=1_099_511_627_775
        )
}

#[derive(Subcommand)]
pub enum TokenCommand {
    /// Print a new bearer token once. Store it securely.
    Create(Policy),
    /// List grants as JSON, including expired and revoked grants.
    List,
    /// Revoke a grant by its numeric ID from "token list".
    Revoke { id: i64 },
    /// Set or replace the complete policy for an exact OIDC issuer and subject.
    GrantOidc {
        #[arg(long)]
        issuer: String,
        #[arg(long)]
        sub: String,
        #[command(flatten)]
        policy: Policy,
    },
    /// Revoke one OIDC identity without affecting other issuers.
    RevokeOidc {
        #[arg(long)]
        issuer: String,
        #[arg(long)]
        sub: String,
    },
}

#[derive(Args)]
pub struct Policy {
    /// A descriptive label for the grant.
    #[arg(long)]
    name: String,
    /// Signed Telegram chat ID. Repeat for additional chats.
    #[arg(
        long = "chat",
        required_unless_present = "all_chats",
        conflicts_with = "all_chats",
        allow_negative_numbers = true
    )]
    chats: Vec<i64>,
    /// Grant the selected scopes in every supported cloud chat, including future chats.
    #[arg(long)]
    all_chats: bool,
    /// Comma-separated permissions, e.g. messages:read,media:read.
    #[arg(
        long = "scope",
        required_unless_present = "all_scopes",
        conflicts_with = "all_scopes",
        value_delimiter = ','
    )]
    scopes: Vec<String>,
    /// Include current scoped permissions, including administration. Excludes tdlib:client.
    #[arg(long)]
    all_scopes: bool,
    /// Lifetime, e.g. 1h or 365d.
    #[arg(long, value_name = "DURATION")]
    expires: humantime::Duration,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

impl Policy {
    fn into_grant(self, account_id: i64) -> Result<(String, Grant)> {
        let expires = now()?
            .checked_add(self.expires.as_secs())
            .context("expiry overflow")?;
        let chats = if self.all_chats {
            Chats::All
        } else {
            Chats::Selected(self.chats)
        };
        // Snapshot permissions at issue time. Upgrades must never expand an old grant.
        let scopes = if self.all_scopes {
            let mut scopes: Vec<_> = SCOPES.iter().map(|s| (*s).to_owned()).collect();
            if self.all_chats {
                scopes.push("chats:create".into());
            }
            scopes
        } else {
            self.scopes
        };
        Ok((
            self.name,
            Grant {
                id: 0,
                account_id,
                chats,
                scopes,
                expires,
            },
        ))
    }
}

/// Preserve the original JSON arrays in SQLite. Only the explicit string
/// "all" grants account-wide access. Even an empty array grants nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Chats {
    #[serde(rename = "all")]
    All,
    #[serde(untagged)]
    Selected(Vec<i64>),
}

#[derive(Clone, Debug, Serialize)]
pub struct Grant {
    /// Internal handle for rechecking short-lived media links. Never a credential.
    #[serde(skip)]
    pub id: i64,
    /// Verified Telegram user, distinct from both the OIDC subject and the chat ID.
    pub account_id: i64,
    pub chats: Chats,
    pub scopes: Vec<String>,
    pub expires: u64,
}

impl Grant {
    fn read(row: &Row<'_>) -> Result<Self> {
        let raw: String = row.get("chats")?;
        let chats = match raw.as_str() {
            r#""all""# => Chats::All,
            _ => Chats::Selected(serde_json::from_str(&raw)?),
        };
        Ok(Self {
            id: row.get("id")?,
            account_id: row.get("account_id")?,
            chats,
            scopes: serde_json::from_str(&row.get::<_, String>("scopes")?)?,
            expires: row.get("expires")?,
        })
    }

    pub(crate) fn validate(&self, account_id: i64) -> Result<()> {
        ensure!(
            self.account_id == account_id,
            "Grant belongs to another account"
        );
        if let Chats::Selected(ids) = &self.chats {
            ensure!(!ids.is_empty(), "at least one chat is required");
            for &id in ids {
                ensure!(id != 0, "chat ID cannot be zero");
                ensure!(valid_chat(id), "chat ID {id} is unavailable for delegation");
            }
        }
        ensure!(!self.scopes.is_empty(), "at least one scope is required");
        for scope in &self.scopes {
            if ACCOUNT_SCOPES.contains(&scope.as_str()) {
                ensure!(self.chats == Chats::All, "{scope} requires --all-chats");
            } else {
                ensure!(SCOPES.contains(&scope.as_str()), "unknown scope {scope:?}");
            }
        }
        ensure!(self.expires > now()?, "expiry must be in the future");
        ensure!(self.expires <= i64::MAX as u64, "expiry out of range");
        Ok(())
    }
}

#[derive(Serialize)]
struct ListedGrant {
    id: i64,
    name: String,
    issuer: Option<String>,
    sub: Option<String>,
    #[serde(flatten)]
    policy: Grant,
    revoked_at: Option<u64>,
}

#[derive(Clone)]
pub struct Store {
    connection: Arc<Mutex<Connection>>,
    root: Arc<Path>,
    account_id: i64,
}

/// Empty installations support inspection without creating an unbound database.
pub fn manage(root: &Path, command: TokenCommand) -> Result<()> {
    if matches!(command, TokenCommand::List) && !root.join("account").try_exists()? {
        println!("[]");
        return Ok(());
    }
    Store::open(root)?.run(command)
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let account_id = config::account_id(dir)?;
        let path = dir.join("access.sqlite3");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if let Err(err) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(err.into());
                }
                let meta = path.symlink_metadata()?;
                ensure!(
                    meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                    "access.sqlite3 must be a private regular file (mode 0600)"
                );
            }
        }
        let mut db = Connection::open(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS grants (
                id INTEGER PRIMARY KEY,
                account_id INTEGER NOT NULL CHECK (account_id > 0),
                name TEXT NOT NULL,
                digest BLOB UNIQUE,
                issuer TEXT,
                sub TEXT,
                chats TEXT NOT NULL,
                scopes TEXT NOT NULL,
                expires INTEGER NOT NULL,
                revoked_at INTEGER,
                UNIQUE (issuer, sub),
                CHECK ((digest IS NOT NULL AND issuer IS NULL AND sub IS NULL)
                    OR (digest IS NULL AND issuer IS NOT NULL AND sub IS NOT NULL))
            );",
        )?;
        // Older versions allowed issuance before login. Even if the directory
        // has a pin today, we cannot prove who owned an unbound grant.
        let legacy: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('grants') WHERE name='account_id')",
            [],
            |row| row.get(0),
        )?;
        if legacy {
            tx.execute_batch(
                "ALTER TABLE grants ADD COLUMN account_id INTEGER CHECK (account_id > 0)",
            )?;
        }
        let foreign: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM grants WHERE account_id <> ?1)",
            [account_id],
            |row| row.get(0),
        )?;
        ensure!(
            !foreign,
            "Access database belongs to another Telegram account"
        );
        let retired = tx.execute(
            "UPDATE grants SET revoked_at=unixepoch() WHERE account_id IS NULL AND revoked_at IS NULL",
            [],
        )?;
        tx.commit()?;
        if retired > 0 {
            eprintln!(
                "Disabled {retired} legacy grants without a verified owner. Reissue them for Telegram account {account_id}."
            );
        }
        Ok(Self {
            connection: Arc::new(Mutex::new(db)),
            root: Arc::from(dir),
            account_id,
        })
    }

    fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        ensure!(
            config::account_id(&self.root)? == self.account_id,
            "Telegram account binding changed"
        );
        self.connection
            .lock()
            .map_err(|_| anyhow!("access database lock poisoned"))
    }

    pub fn run(&self, cmd: TokenCommand) -> Result<()> {
        match cmd {
            TokenCommand::Create(policy) => {
                let (name, grant) = policy.into_grant(self.account_id)?;
                let token = self.issue_grant(&name, &grant)?;
                println!("{token}");
            }
            TokenCommand::List => println!("{}", serde_json::to_string_pretty(&self.list()?)?),
            TokenCommand::Revoke { id } => self.revoke(Some(id), None)?,
            TokenCommand::GrantOidc {
                issuer,
                sub,
                policy,
            } => {
                for field in [&issuer, &sub] {
                    ensure!(
                        !field.trim().is_empty() && !field.contains('*'),
                        "OIDC issuer and subject must be explicit"
                    );
                }
                let (name, grant) = policy.into_grant(self.account_id)?;
                self.save(&name, &grant, None, Some((&issuer, &sub)))?;
            }
            TokenCommand::RevokeOidc { issuer, sub } => self.revoke(None, Some((&issuer, &sub)))?,
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn issue(
        &self,
        name: &str,
        chats: Vec<i64>,
        scopes: Vec<String>,
        expires: u64,
    ) -> Result<String> {
        let grant = Grant {
            id: 0,
            account_id: self.account_id,
            chats: Chats::Selected(chats),
            scopes,
            expires,
        };
        self.issue_grant(name, &grant)
    }

    pub(crate) fn bind_device(&self, name: &str, grant: &Grant, token: &str) -> Result<()> {
        self.save(name, grant, Some(&Sha256::digest(token.as_bytes())), None)
    }

    fn issue_grant(&self, name: &str, grant: &Grant) -> Result<String> {
        let mut bytes = [0_u8; 32];
        OsRng.try_fill_bytes(&mut bytes)?;
        let token = format!("og_{}", URL_SAFE_NO_PAD.encode(bytes));
        let digest = Sha256::digest(token.as_bytes());
        self.save(name, grant, Some(&digest[..]), None)?;
        Ok(token)
    }

    fn save(
        &self,
        name: &str,
        grant: &Grant,
        digest: Option<&[u8]>,
        subject: Option<(&str, &str)>,
    ) -> Result<()> {
        ensure!(!name.trim().is_empty(), "grant name cannot be empty");
        grant.validate(self.account_id)?;
        let (issuer, sub) = subject.unzip();
        // An OIDC replacement gets the fresh insert ID, even for identical
        // permissions. Re-granting a subject cannot resurrect an old link.
        let changed = self.db()?.execute(
            "INSERT INTO grants (name, digest, issuer, sub, chats, scopes, expires, account_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (issuer, sub) DO UPDATE SET
                id=excluded.id, name=excluded.name, chats=excluded.chats, scopes=excluded.scopes,
                expires=excluded.expires, account_id=excluded.account_id, revoked_at=NULL
             WHERE grants.account_id=excluded.account_id OR
                   (grants.account_id IS NULL AND grants.revoked_at IS NOT NULL)",
            params![
                name,
                digest,
                issuer,
                sub,
                serde_json::to_string(&grant.chats)?,
                serde_json::to_string(&grant.scopes)?,
                grant.expires,
                self.account_id,
            ],
        )?;
        ensure!(changed == 1, "Grant belongs to another Telegram account");
        Ok(())
    }

    pub fn lookup(&self, token: &str) -> Result<Option<Grant>> {
        if token.len() != 46 || !token.starts_with("og_") {
            return Ok(None);
        }
        let digest = Sha256::digest(token.as_bytes());
        self.resolve(Some(&digest[..]), None)
    }

    /// The caller must verify the access token before submitting its iss/sub claims.
    pub fn oidc(&self, issuer: &str, sub: &str) -> Result<Option<Grant>> {
        self.resolve(None, Some((issuer, sub)))
    }

    fn resolve(
        &self,
        digest: Option<&[u8]>,
        subject: Option<(&str, &str)>,
    ) -> Result<Option<Grant>> {
        let (issuer, sub) = subject.unzip();
        let db = self.db()?;
        let mut stmt = db.prepare_cached(
            "SELECT id, account_id, chats, scopes, expires FROM grants
             WHERE (digest=?1 OR (issuer=?2 AND sub=?3))
             AND account_id=?4 AND revoked_at IS NULL AND expires>unixepoch()",
        )?;
        let mut rows = stmt.query(params![digest, issuer, sub, self.account_id])?;
        rows.next()?.map(Grant::read).transpose()
    }

    /// Only called with an ID from an authenticated request or verified ticket.
    pub(crate) async fn active(&self, id: i64) -> Result<Grant, crate::Error> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<Grant>> {
            let db = store.db()?;
            let mut stmt = db.prepare_cached(
                "SELECT id, account_id, chats, scopes, expires FROM grants
                 WHERE id=?1 AND account_id=?2 AND revoked_at IS NULL AND expires>unixepoch()",
            )?;
            let mut rows = stmt.query([id, store.account_id])?;
            rows.next()?.map(Grant::read).transpose()
        })
        .await
        .map_err(|_| crate::Error::Unavailable)?
        .map_err(|_| crate::Error::Unavailable)?
        .ok_or(crate::Error::Unauthorized)
    }

    fn revoke(&self, id: Option<i64>, subject: Option<(&str, &str)>) -> Result<()> {
        let (issuer, sub) = subject.unzip();
        let changed = self.db()?.execute(
            "UPDATE grants SET revoked_at=unixepoch()
             WHERE (id=?1 OR (issuer=?2 AND sub=?3)) AND account_id=?4 AND revoked_at IS NULL",
            params![id, issuer, sub, self.account_id],
        )?;
        ensure!(changed == 1, "grant not found or already revoked");
        Ok(())
    }

    fn list(&self) -> Result<Vec<ListedGrant>> {
        let db = self.db()?;
        let mut stmt = db.prepare(
            "SELECT id, account_id, name, issuer, sub, chats, scopes, expires, revoked_at
             FROM grants WHERE account_id=?1 ORDER BY id",
        )?;
        let mut rows = stmt.query([self.account_id])?;
        let mut grants = Vec::new();
        while let Some(row) = rows.next()? {
            grants.push(ListedGrant {
                id: row.get("id")?,
                name: row.get("name")?,
                issuer: row.get("issuer")?,
                sub: row.get("sub")?,
                policy: Grant::read(row)?,
                revoked_at: row.get("revoked_at")?,
            });
        }
        Ok(grants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tempfile::tempdir;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: TokenCommand,
    }

    fn verified_dir() -> Result<tempfile::TempDir> {
        let dir = tempdir()?;
        config::pin_account(dir.path(), 7)?;
        Ok(dir)
    }

    #[test]
    fn no_grants_or_database_before_account_verification() -> Result<()> {
        let dir = tempdir()?;
        manage(dir.path(), TokenCommand::List)?;
        for args in [
            vec!["token", "create"],
            vec![
                "token",
                "grant-oidc",
                "--issuer",
                "https://id.example",
                "--sub",
                "feed",
            ],
        ] {
            let args = args.into_iter().chain([
                "--name",
                "feed",
                "--all-chats",
                "--scope",
                "messages:read",
                "--expires",
                "1h",
            ]);
            assert!(manage(dir.path(), Cli::try_parse_from(args)?.command).is_err());
        }
        assert!(!dir.path().join("access.sqlite3").exists());
        Ok(())
    }

    #[tokio::test]
    async fn account_changes_invalidate_bearer_oidc_and_live_rechecks() -> Result<()> {
        let dir = verified_dir()?;
        let store = Store::open(dir.path())?;
        let token = store.issue("feed", vec![42], vec!["messages:read".into()], now()? + 600)?;
        let grant = store.lookup(&token)?.unwrap();
        let subject = ("https://id.example", "feed");
        store.save("oidc", &grant, None, Some(subject))?;
        assert_eq!(store.oidc(subject.0, subject.1)?.unwrap().account_id, 7);
        let pin = dir.path().join("account");
        std::fs::write(&pin, "8")?;
        assert!(Store::open(dir.path()).is_err());
        assert!(store.lookup(&token).is_err());
        assert!(store.oidc(subject.0, subject.1).is_err());
        assert!(store.active(grant.id).await.is_err());
        assert!(store.revoke(Some(grant.id), None).is_err());
        assert!(store.revoke(None, Some(subject)).is_err());
        assert!(store.issue_grant("changed", &grant).is_err());
        std::fs::write(&pin, "7")?;
        // Even a row changed independently of the pin stays out of scope.
        store.db()?.execute("UPDATE grants SET account_id=8", [])?;
        assert!(store.lookup(&token)?.is_none());
        assert!(store.oidc(subject.0, subject.1)?.is_none());
        assert!(store.list()?.is_empty());
        assert!(store.active(grant.id).await.is_err());
        assert!(store.revoke(Some(grant.id), None).is_err());
        assert!(store.revoke(None, Some(subject)).is_err());
        assert!(store.save("other", &grant, None, Some(subject)).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn legacy_grants_are_retired_even_if_a_pin_exists_today() -> Result<()> {
        let dir = verified_dir()?;
        let path = dir.path().join("access.sqlite3");
        std::fs::File::create_new(&path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let db = Connection::open(path)?;
        let token = format!("og_{}", "x".repeat(43));
        let digest = Sha256::digest(token.as_bytes());
        db.execute_batch(
            "CREATE TABLE grants (
                id INTEGER PRIMARY KEY, name TEXT, digest BLOB UNIQUE, issuer TEXT, sub TEXT,
                chats TEXT, scopes TEXT, expires INTEGER, revoked_at INTEGER, UNIQUE (issuer, sub)
            )",
        )?;
        db.execute(
            r#"INSERT INTO grants VALUES
               (1, 'bearer', ?1, NULL, NULL, '[42]', '["messages:read"]', unixepoch()+600, NULL),
               (2, 'oidc', NULL, 'issuer', 'app', '[42]', '["messages:read"]', unixepoch()+600, NULL)"#,
            [&digest[..]],
        )?;
        drop(db);
        let store = Store::open(dir.path())?;
        assert!(store.lookup(&token)?.is_none());
        assert!(store.oidc("issuer", "app")?.is_none());
        assert!(store.active(1).await.is_err());
        assert!(store.list()?.is_empty());
        let count: i64 = store.db()?.query_row(
            "SELECT count(*) FROM grants WHERE account_id IS NULL AND revoked_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 2);
        let fresh = store.issue("feed", vec![42], vec!["messages:read".into()], now()? + 600)?;
        let grant = store.lookup(&fresh)?.unwrap();
        store.save("app", &grant, None, Some(("issuer", "app")))?;
        assert!(store.active(2).await.is_err());
        let reopened = Store::open(dir.path())?;
        assert_eq!(reopened.oidc("issuer", "app")?.unwrap().account_id, 7);
        assert_eq!(reopened.lookup(&fresh)?.unwrap().account_id, 7);
        assert!(reopened.lookup(&token)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn all_chats_and_all_scopes_are_independent_and_explicit() -> Result<()> {
        let parse = |selection: &[&str]| {
            let mut args = vec!["token", "create", "--name", "test", "--expires", "1h"];
            args.extend_from_slice(selection);
            Cli::try_parse_from(args)
        };
        for invalid in [
            &["--all-chats"][..],
            &["--all-scopes"],
            &["--all-chats", "--chat", "42", "--all-scopes"],
            &["--all-scopes", "--scope", "messages:read", "--all-chats"],
        ] {
            assert!(parse(invalid).is_err());
        }
        let dir = verified_dir()?;
        let store = Store::open(dir.path())?;
        let issue = |selection: &[&str]| -> Result<Grant> {
            let TokenCommand::Create(policy) = parse(selection)?.command else {
                unreachable!()
            };
            let (name, grant) = policy.into_grant(store.account_id)?;
            let token = store.issue_grant(&name, &grant)?;
            store.lookup(&token)?.context("grant missing")
        };
        let feed = issue(&["--all-chats", "--scope", "messages:read"])?;
        assert_eq!(feed.chats, Chats::All);
        for id in [-1001234567890, -77, 42] {
            assert!(feed.require(id, &["messages:read"]).is_ok());
            assert!(feed.require(id, &["messages:send"]).is_err());
        }
        let admin = issue(&["--chat", "-77", "--all-scopes"])?;
        assert!(admin.require(-77, SCOPES).is_ok());
        assert!(!admin.has(&["tdlib:client"]));
        assert!(!admin.has(&["chats:create"]));
        assert!(admin.require(42, &["messages:read"]).is_err());
        let full = issue(&["--all-chats", "--all-scopes"])?;
        assert!(full.require(42, SCOPES).is_ok());
        assert!(full.require_all(&["chats:create"]).is_ok());
        assert!(!full.has(&["tdlib:client"]));
        for scope in ACCOUNT_SCOPES {
            assert!(issue(&["--chat", "42", "--scope", scope]).is_err());
        }
        let elevated = issue(&["--all-chats", "--scope", "tdlib:client"])?;
        assert!(elevated.require_all(&["tdlib:client"]).is_ok());
        assert!(elevated.require_all(&["chats:create"]).is_err());
        for id in [0, i64::MAX, -2_000_000_000_000, 777000, 424000] {
            assert!(full.require(id, &["messages:read"]).is_err());
            assert!(full.require(id, &["messages:send"]).is_err());
            assert!(issue(&["--chat", &id.to_string(), "--all-scopes"]).is_err());
        }
        let listed = serde_json::to_value(store.list()?)?;
        assert_eq!(listed[0]["chats"], "all");
        assert_eq!(listed[1]["chats"], serde_json::json!([-77]));
        assert_eq!(listed[2]["account_id"], 7);
        assert_eq!(listed[2]["scopes"], serde_json::json!(full.scopes));
        assert_eq!(store.active(full.id).await.unwrap().chats, Chats::All);
        store.run(TokenCommand::Revoke { id: full.id })?;
        assert_eq!(
            store.active(full.id).await.unwrap_err(),
            crate::Error::Unauthorized
        );
        Ok(())
    }

    #[test]
    fn bearer_is_stored_as_a_digest_and_revocation_crosses_connections() -> Result<()> {
        let dir = verified_dir()?;
        let cli = Store::open(dir.path())?;
        let server = Store::open(dir.path())?;
        let expires = now()? + 3600;
        let token = cli.issue(
            "sermons",
            vec![-100123],
            vec!["messages:read".into()],
            expires,
        )?;
        assert!(token.starts_with("og_"));
        let grant = server.lookup(&token)?.unwrap();
        assert_eq!(grant.chats, Chats::Selected(vec![-100123]));
        assert_eq!(grant.scopes, ["messages:read"]);
        assert_eq!(grant.expires, expires);
        assert!(server.lookup(&format!("og_{}", "x".repeat(43)))?.is_none());
        let bytes = std::fs::read(dir.path().join("access.sqlite3"))?;
        assert!(!bytes
            .windows(token.len())
            .any(|part| part == token.as_bytes()));
        let listed = cli.list()?;
        let json = serde_json::to_string(&listed)?;
        assert!(!json.contains(&token) && !json.contains("digest"));
        cli.run(TokenCommand::Revoke { id: listed[0].id })?;
        assert!(server.lookup(&token)?.is_none());
        assert!(cli.list()?[0].revoked_at.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn issuer_and_subject_are_both_required_and_grants_replace_permissions() -> Result<()> {
        let dir = verified_dir()?;
        let store = Store::open(dir.path())?;
        let issuer = "https://login.example.test";
        let grant = |issuer: &str, scope: &str| -> Result<()> {
            let cli = Cli::try_parse_from([
                "token",
                "grant-oidc",
                "--issuer",
                issuer,
                "--sub",
                "app",
                "--name",
                "feed",
                "--chat",
                "-100123",
                "--chat",
                "42",
                "--scope",
                scope,
                "--expires",
                "365d",
            ])?;
            store.run(cli.command)
        };
        grant(issuer, "messages:read,media:read")?;
        assert!(store.oidc(issuer, "App")?.is_none());
        assert!(store.oidc("https://other.example.test", "app")?.is_none());
        let user = store.oidc(issuer, "app")?.unwrap();
        assert_eq!(user.chats, Chats::Selected(vec![-100123, 42]));
        assert_eq!(user.scopes, ["messages:read", "media:read"]);
        assert_eq!(store.active(user.id).await.unwrap().chats, user.chats);
        grant(issuer, "messages:read")?;
        assert_eq!(
            store.active(user.id).await.unwrap_err(),
            crate::Error::Unauthorized
        );
        assert_eq!(
            store.oidc(issuer, "app")?.unwrap().scopes,
            ["messages:read"]
        );
        grant("https://other.example.test", "chats:read")?;
        store.run(TokenCommand::RevokeOidc {
            issuer: issuer.into(),
            sub: "app".into(),
        })?;
        assert!(store.oidc(issuer, "app")?.is_none());
        assert!(store.oidc("https://other.example.test", "app")?.is_some());
        Ok(())
    }

    #[test]
    fn invalid_or_expired_grants_fail_closed() -> Result<()> {
        let dir = verified_dir()?;
        let store = Store::open(dir.path())?;
        let expires = now()? + 3600;
        for chats in [vec![], vec![0], vec![i64::MAX], vec![-2_000_000_000_000]] {
            assert!(store
                .issue("bad", chats, vec!["messages:read".into()], expires)
                .is_err());
        }
        for scopes in [vec![], vec!["*".into()], vec!["messages:write".into()]] {
            assert!(store.issue("bad", vec![42], scopes, expires).is_err());
        }
        assert!(store
            .issue("old", vec![42], vec!["chats:read".into()], 0)
            .is_err());
        let token = store.issue("feed", vec![42], vec!["chats:read".into()], expires)?;
        store
            .db()?
            .execute("UPDATE grants SET expires=unixepoch()", [])?;
        assert!(store.lookup(&token)?.is_none());
        Ok(())
    }
}
