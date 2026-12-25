//! Only the local operator can write policies or register Telegram app credentials.
use super::{secret, valid_id, Registry};
use crate::{
    access::{Chats, Grant, ACCOUNT_SCOPES, SCOPES},
    config,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use clap::{Args, Subcommand};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Subcommand)]
pub enum Command {
    /// Save a Telegram application ID and hash once, without putting secrets on the command line.
    Credentials {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Register an application. Public enrollment is explicit.
    Create(Registration),
    /// Replace the entire policy. Existing devices must pair again.
    Update(Registration),
    /// List locally registered application policies.
    List,
    /// Suspend new logins without disconnecting existing devices.
    Pause { client_id: String },
    /// Reopen enrollment.
    Resume { client_id: String },
    /// Close enrollment and permanently revoke the current devices.
    Disable { client_id: String },
    /// List this application's device IDs, states and deadlines.
    Devices { client_id: String },
    /// Revoke one device and schedule its Telegram logout.
    Revoke {
        client_id: String,
        device_id: String,
    },
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("enrollment").required(true).args(["public","key_thumbprint","oauth_client_id"])))]
pub struct Registration {
    client_id: String,
    #[arg(long)]
    name: String,
    #[arg(long, default_value = "")]
    description: String,
    /// Public device enrollment. A client ID is not proof of app identity.
    #[arg(long)]
    public: bool,
    /// Restrict to pre-authorized ES256 device keys (RFC 7638 thumbprints). Repeat as needed.
    #[arg(long)]
    key_thumbprint: Vec<String>,
    /// Require the configured provider to authorize this client for applications:pair.
    #[arg(long)]
    oauth_client_id: Option<String>,
    #[arg(long, default_value = "default")]
    profile: String,
    #[arg(long, value_delimiter = ',', required = true)]
    scope: Vec<String>,
    #[arg(long, conflicts_with = "chat", required_unless_present = "chat")]
    all_chats: bool,
    #[arg(
        long,
        required_unless_present = "all_chats",
        allow_negative_numbers = true
    )]
    chat: Vec<i64>,
    #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u32).range(1..=10000))]
    max_devices: u32,
    #[arg(long, default_value = "90d")]
    lifetime: humantime::Duration,
    /// Private JSON file with pre-approved signed event webhooks (client opt-in).
    #[arg(long)]
    webhooks: Option<PathBuf>,
    /// Accept Telegram QR login only.
    #[arg(long)]
    qr_only: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Policy {
    pub client_id: String,
    name: String,
    description: String,
    pub profile: String,
    pub revision: String,
    pub scopes: Vec<String>,
    chats: Vec<i64>,
    pub keys: Vec<String>,
    pub oauth_client_id: Option<String>,
    pub max_devices: u32,
    pub lifetime: u64,
    pub qr_only: bool,
    pub webhooks: Option<crate::webhooks::ApplicationHooks>,
}

impl Policy {
    pub fn grant(&self, account_id: i64, expires: u64) -> Grant {
        Grant {
            id: 0,
            account_id,
            expires,
            scopes: self.scopes.clone(),
            chats: if self.chats.is_empty() {
                Chats::All
            } else {
                Chats::Selected(self.chats.clone())
            },
        }
    }

    pub fn metadata(&self, open: bool) -> Value {
        let denied: Vec<_> = SCOPES
            .iter()
            .chain(ACCOUNT_SCOPES)
            .filter(|s| !self.scopes.iter().any(|a| a == **s))
            .collect();
        json!({
            "client_id":self.client_id,"name":self.name,"description":self.description,
            "revision":self.revision, "registration_open":open,
            "enrollment":if self.oauth_client_id.is_some(){"oauth"}else if self.keys.is_empty(){"public"}else{"registered_keys"},
            "oauth_client_id":self.oauth_client_id,
            "webhook_origins":self.webhooks.as_ref().map(|h| h.origins()).unwrap_or_default(),
            "allowed":self.scopes,"denied":denied,
            "chat_selection":if self.chats.is_empty(){"all"}else{"selected"},
            "methods":if self.qr_only{vec!["qr"]}else{vec!["qr","phone"]},
            "token_type":"DPoP","proof_alg":"ES256","device_lifetime":self.lifetime,
            "session_location":"server","secret_chats":false
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct TelegramApp {
    pub api_id: i32,
    pub hash: String,
}

fn telegram_path(dir: &Path, profile: &str) -> Result<PathBuf> {
    ensure!(valid_id(profile), "Invalid Telegram credential profile");
    Ok(dir.join(format!("telegram-{profile}.json")))
}

impl Registry {
    pub fn open(base: &Path) -> Result<Self> {
        let dir = config::private_dir(Some(base.join("applications")))?;
        let registry = Self {
            base: base.to_owned(),
            dir,
        };
        registry.db()?.execute_batch(
            "CREATE TABLE IF NOT EXISTS apps (
              client TEXT PRIMARY KEY, policy TEXT NOT NULL, revision TEXT NOT NULL,
              status TEXT NOT NULL CHECK(status IN ('open','paused','disabled')));
           CREATE TABLE IF NOT EXISTS devices (
              device TEXT PRIMARY KEY, client TEXT NOT NULL REFERENCES apps(client),
              revision TEXT NOT NULL, thumbprint TEXT NOT NULL, expires INTEGER NOT NULL,
              account INTEGER, access BLOB UNIQUE, access_until INTEGER, refresh BLOB UNIQUE,
              notifications INTEGER NOT NULL DEFAULT 0, revoked INTEGER NOT NULL DEFAULT 0);
           CREATE INDEX IF NOT EXISTS devices_client ON devices(client);
           CREATE INDEX IF NOT EXISTS devices_retire ON devices(revoked,expires);",
        )?;
        Ok(registry)
    }

    pub fn db(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            self.dir.join("registry.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        Ok(db)
    }

    pub fn telegram(&self, profile: &str) -> Result<TelegramApp> {
        let text = config::read_private(&telegram_path(&self.dir, profile)?)?
            .context("First run application credentials for this profile")?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn policy(&self, id: &str) -> Result<Option<(Policy, bool)>> {
        let row: Option<(String, bool)> = self
            .db()?
            .query_row(
                "SELECT policy,status='open' FROM apps WHERE client=?1 AND status!='disabled'",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(json, open)| Ok((serde_json::from_str(&json)?, open)))
            .transpose()
    }

    fn register(&self, reg: Registration, update: bool) -> Result<Value> {
        ensure!(valid_id(&reg.client_id), "Expected a short application ID");
        ensure!(
            !reg.name.trim().is_empty()
                && reg.name.len() <= 100
                && reg.description.len() <= 500
                && !reg
                    .name
                    .chars()
                    .chain(reg.description.chars())
                    .any(char::is_control),
            "Invalid application name or description"
        );
        ensure!(
            (reg.public as u8
                + (!reg.key_thumbprint.is_empty()) as u8
                + reg.oauth_client_id.is_some() as u8)
                == 1
                && reg.oauth_client_id.as_ref().is_none_or(|id| !id.is_empty()
                    && id.len() <= 255
                    && id.bytes().all(|b| b.is_ascii_graphic()))
                && reg
                    .key_thumbprint
                    .iter()
                    .all(|k| URL_SAFE_NO_PAD.decode(k).is_ok_and(|v| v.len() == 32)),
            "Choose --public, a valid --key-thumbprint or --oauth-client-id"
        );
        self.telegram(&reg.profile)?;
        ensure!(
            (60..=31536000).contains(&reg.lifetime.as_secs()),
            "Device lifetime must be 1m to 365d"
        );
        let mut scopes = reg.scope;
        scopes.sort();
        scopes.dedup();
        ensure!(
            scopes.iter().all(|s| SCOPES.contains(&s.as_str())
                && !matches!(s.as_str(), "media:sign" | "bots:send")),
            "Only scoped user operations with device proof are allowed"
        );
        for (scope, required) in [
            ("events:read", "messages:read"),
            ("messages:view", "messages:read"),
            ("media:send", "messages:send"),
            ("messages:forward", "messages:read"),
            ("messages:forward", "media:read"),
            ("messages:forward", "media:send"),
            ("sponsors:report", "messages:read"),
        ] {
            if scopes.iter().any(|s| s == scope) {
                ensure!(
                    scopes.iter().any(|s| s == required),
                    "{scope} requires {required}"
                );
            }
        }
        let mut chats = reg.chat;
        chats.sort();
        chats.dedup();
        ensure!(
            reg.all_chats == chats.is_empty() && chats.len() <= 1000,
            "Choose all chats or 1–1000 chat IDs"
        );
        let webhooks = if let Some(path) = reg.webhooks {
            ensure!(
                scopes.iter().any(|s| s == "events:read"),
                "Application webhooks require events:read"
            );
            Some(crate::webhooks::ApplicationHooks::from_file(&path, &chats)?)
        } else {
            None
        };
        let p = Policy {
            webhooks,
            client_id: reg.client_id,
            name: reg.name,
            description: reg.description,
            scopes,
            chats,
            keys: reg.key_thumbprint,
            oauth_client_id: reg.oauth_client_id,
            revision: secret("rev_"),
            profile: reg.profile,
            max_devices: reg.max_devices,
            lifetime: reg.lifetime.as_secs(),
            qr_only: reg.qr_only,
        };
        p.grant(1, i64::MAX as u64).validate(1)?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let text = serde_json::to_string(&p)?;
        if update {
            ensure!(
                tx.execute(
                    "UPDATE apps SET policy=?2,revision=?3 WHERE client=?1",
                    params![p.client_id, text, p.revision]
                )? == 1,
                "Unknown application"
            );
            tx.execute(
                "UPDATE devices SET revoked=1 WHERE client=?1",
                [&p.client_id],
            )?;
        } else {
            tx.execute(
                "INSERT INTO apps VALUES(?1,?2,?3,'open')",
                params![p.client_id, text, p.revision],
            )
            .context("Unable to create application. Use update for an existing registration")?;
        }
        tx.commit()?;
        self.describe(&p.client_id)
    }

    fn describe(&self, id: &str) -> Result<Value> {
        let (text, status): (String, String) = self.db()?.query_row(
            "SELECT policy,status FROM apps WHERE client=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let p: Policy = serde_json::from_str(&text)?;
        let mut data = p.metadata(status == "open");
        data["status"] = json!(status);
        data["max_devices"] = json!(p.max_devices);
        data["profile"] = json!(p.profile);
        data["chat_ids"] = json!(p.chats.iter().map(i64::to_string).collect::<Vec<_>>());
        Ok(data)
    }

    fn set_status(&self, id: &str, status: &str) -> Result<Value> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(tx.execute("UPDATE apps SET status=?2 WHERE client=?1 AND (status!='disabled' OR ?2!='paused')",params![id,status])?==1,"Unknown or disabled application");
        if status != "open" {
            tx.execute("UPDATE devices SET revoked=1 WHERE client=?1 AND (account IS NULL OR ?2='disabled')",params![id,status])?;
        }
        tx.commit()?;
        self.describe(id)
    }

    fn run(&self, command: Command) -> Result<Value> {
        match command {
            Command::Credentials { profile } => {
                let path = telegram_path(&self.dir, &profile)?;
                ensure!(
                    !path.try_exists()?,
                    "Choose a new profile to rotate Telegram credentials"
                );
                let read = |var: &str, prompt: &str| {
                    env::var(var).or_else(|_| rpassword::prompt_password(prompt))
                };
                let api_id = read("TELEGRAM_API_ID", "Telegram API ID: ")?.parse::<i32>()?;
                let hash = read("TELEGRAM_API_HASH", "Telegram API hash: ")?;
                ensure!(
                    api_id > 0 && hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Invalid credentials"
                );
                config::save_new(
                    &self.dir,
                    path.file_name().unwrap().to_str().unwrap(),
                    &serde_json::to_vec(&TelegramApp { api_id, hash })?,
                )?;
                Ok(json!({"profile":profile}))
            }
            Command::Create(r) => self.register(r, false),
            Command::Update(r) => self.register(r, true),
            Command::Pause { client_id } => self.set_status(&client_id, "paused"),
            Command::Resume { client_id } => self.set_status(&client_id, "open"),
            Command::Disable { client_id } => self.set_status(&client_id, "disabled"),
            Command::List => {
                let db = self.db()?;
                let mut stmt = db.prepare("SELECT client FROM apps ORDER BY client")?;
                let ids = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(Value::Array(
                    ids.iter()
                        .map(|id| self.describe(id))
                        .collect::<Result<_>>()?,
                ))
            }
            Command::Devices { client_id } => {
                self.describe(&client_id)?;
                let db = self.db()?;
                let mut stmt=db.prepare("SELECT device,account,expires,revoked FROM devices WHERE client=?1 ORDER BY device")?;
                let rows=stmt.query_map([client_id],|r|{
                    let account=r.get::<_,Option<i64>>(1)?;
                    Ok(json!({"device_id":r.get::<_,String>(0)?,"account_id":account.map(|v|v.to_string()),
                    "expires":r.get::<_,u64>(2)?,"revoked":r.get::<_,bool>(3)?,"pending":account.is_none()}))
                })?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(Value::Array(rows))
            }
            Command::Revoke {
                client_id,
                device_id,
            } => {
                ensure!(
                    self.db()?.execute(
                        "UPDATE devices SET revoked=1 WHERE device=?1 AND client=?2",
                        params![device_id, client_id]
                    )? == 1,
                    "Unknown device"
                );
                Ok(json!({"device_id":device_id,"revoked":true}))
            }
        }
    }
}

pub fn manage(base: &Path, command: Command) -> Result<()> {
    let result = Registry::open(base)?.run(command)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
