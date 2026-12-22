//! Local bearer tokens and OIDC principals share the same explicit chat policy.
//! The service reads SQLite on each authorization so a separate CLI can revoke access.

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use clap::{Args, Subcommand};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, Connection, Row};
use serde::Serialize;
use sha2::{Digest, Sha256};

const SCOPES: &[&str] = &[
    "chats:read",
    "chats:manage",
    "messages:read",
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

/// Cloud dialogs only. The gap around -2 trillion is reserved for secret chats.
/// See https://core.telegram.org/api/bots/ids for TDLib's signed ID ranges.
pub fn valid_chat(id: i64) -> bool {
    matches!(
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
    /// Include every currently defined API permission, including deletion and administration.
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
    fn into_grant(self) -> Result<(String, Grant)> {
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
            SCOPES.iter().map(|s| (*s).to_owned()).collect()
        } else {
            self.scopes
        };
        Ok((
            self.name,
            Grant {
                id: 0,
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
            chats,
            scopes: serde_json::from_str(&row.get::<_, String>("scopes")?)?,
            expires: row.get("expires")?,
        })
    }

    fn validate(&self) -> Result<()> {
        if let Chats::Selected(ids) = &self.chats {
            ensure!(!ids.is_empty(), "at least one chat is required");
            for &id in ids {
                ensure!(id != 0, "chat ID cannot be zero");
                ensure!(
                    valid_chat(id),
                    "chat ID {id} is outside the supported cloud chat ranges"
                );
            }
        }
        ensure!(!self.scopes.is_empty(), "at least one scope is required");
        for scope in &self.scopes {
            ensure!(SCOPES.contains(&scope.as_str()), "unknown scope {scope:?}");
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
pub struct Store(Arc<Mutex<Connection>>);

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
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
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS grants (
                id INTEGER PRIMARY KEY,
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
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        self.0
            .lock()
            .map_err(|_| anyhow!("access database lock poisoned"))
    }

    pub fn run(&self, cmd: TokenCommand) -> Result<()> {
        match cmd {
            TokenCommand::Create(policy) => {
                let (name, grant) = policy.into_grant()?;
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
                let (name, grant) = policy.into_grant()?;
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
            chats: Chats::Selected(chats),
            scopes,
            expires,
        };
        self.issue_grant(name, &grant)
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
        grant.validate()?;
        let (issuer, sub) = subject.unzip();
        // An OIDC replacement gets the fresh insert ID, even for identical
        // permissions. Re-granting a subject cannot resurrect an old link.
        self.db()?.execute(
            "INSERT INTO grants (name, digest, issuer, sub, chats, scopes, expires)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (issuer, sub) DO UPDATE SET
                id=excluded.id, name=excluded.name, chats=excluded.chats, scopes=excluded.scopes,
                expires=excluded.expires, revoked_at=NULL",
            params![
                name,
                digest,
                issuer,
                sub,
                serde_json::to_string(&grant.chats)?,
                serde_json::to_string(&grant.scopes)?,
                grant.expires,
            ],
        )?;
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
            "SELECT id, chats, scopes, expires FROM grants
             WHERE (digest=?1 OR (issuer=?2 AND sub=?3))
             AND revoked_at IS NULL AND expires>unixepoch()",
        )?;
        let mut rows = stmt.query(params![digest, issuer, sub])?;
        rows.next()?.map(Grant::read).transpose()
    }

    /// Only called with an ID from an authenticated request or verified ticket.
    pub(crate) async fn active(&self, id: i64) -> Result<Grant, crate::Error> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<Grant>> {
            let db = store.db()?;
            let mut stmt = db.prepare_cached(
                "SELECT id, chats, scopes, expires FROM grants
                 WHERE id=?1 AND revoked_at IS NULL AND expires>unixepoch()",
            )?;
            let mut rows = stmt.query([id])?;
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
             WHERE (id=?1 OR (issuer=?2 AND sub=?3)) AND revoked_at IS NULL",
            params![id, issuer, sub],
        )?;
        ensure!(changed == 1, "grant not found or already revoked");
        Ok(())
    }

    fn list(&self) -> Result<Vec<ListedGrant>> {
        let db = self.db()?;
        let mut stmt = db.prepare(
            "SELECT id, name, issuer, sub, chats, scopes, expires, revoked_at
             FROM grants ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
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
        let dir = tempdir()?;
        let store = Store::open(dir.path())?;
        let issue = |selection: &[&str]| -> Result<Grant> {
            let TokenCommand::Create(policy) = parse(selection)?.command else {
                unreachable!()
            };
            let (name, grant) = policy.into_grant()?;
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
        assert!(admin.require(42, &["messages:read"]).is_err());
        let full = issue(&["--all-chats", "--all-scopes"])?;
        assert!(full.require(42, SCOPES).is_ok());
        for id in [0, i64::MAX, -2_000_000_000_000] {
            assert!(full.require(id, &["messages:read"]).is_err());
        }
        let listed = serde_json::to_value(store.list()?)?;
        assert_eq!(listed[0]["chats"], "all");
        assert_eq!(listed[1]["chats"], serde_json::json!([-77]));
        assert_eq!(listed[2]["scopes"], serde_json::json!(SCOPES));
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
        let dir = tempdir()?;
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
        let dir = tempdir()?;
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
        let dir = tempdir()?;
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
