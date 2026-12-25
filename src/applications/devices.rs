//! Keep external proof-bound credentials separate from the private grant.
//! The public gateway never accepts that device grant as a bearer token.
use super::{registry::Policy, secret, Registry, ACCESS_TTL, PAIR_TTL};
use crate::{access::Store, config, managed::Profile, Error};
use anyhow::{ensure, Result};
use jsonwebtoken::get_current_timestamp as now;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token).into()
}

pub(crate) struct Access {
    pub device: String,
    pub hash: [u8; 32],
    pub until: u64,
    pub bearer: String,
}

struct Tokens {
    access: String,
    refresh: String,
    until: u64,
}
impl Tokens {
    fn new(deadline: u64) -> Self {
        Self {
            access: secret("oa_"),
            refresh: secret("or_"),
            until: deadline.min(now() + ACCESS_TTL),
        }
    }
    fn response(self, device: &str, expires: u64, policy: &Policy) -> Value {
        json!({"state":"ready","device_id":device,"api_base":format!("/v1/accounts/{device}"),
            "token_type":"DPoP","access_token":self.access,"refresh_token":self.refresh,
            "expires_in":self.until.saturating_sub(now()),"device_expires_at":expires,"scope":policy.scopes.join(" ")})
    }
}

impl Registry {
    pub fn reserve(&self, p: &Policy, key: &str, device: &str) -> Result<(), Error> {
        let mut db = self.db().map_err(|_| Error::Unavailable)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| Error::Unavailable)?;
        let changed=tx.execute(
            "INSERT INTO devices(device,client,revision,thumbprint,expires)
             SELECT ?1,client,revision,?2,unixepoch()+?3 FROM apps
             WHERE client=?4 AND revision=?5 AND status='open'
             AND (SELECT count(*) FROM devices WHERE client=?4 AND revoked=0 AND expires>unixepoch()) < ?6",
            params![device,key,PAIR_TTL,p.client_id,p.revision,p.max_devices]).map_err(|_|Error::Unavailable)?;
        if changed != 1 {
            return Err(Error::Busy);
        }
        tx.commit().map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    pub fn pending(&self, device: &str) -> Result<bool> {
        Ok(self.db()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices d JOIN apps a ON d.client=a.client AND d.revision=a.revision
             WHERE d.device=?1 AND d.account IS NULL AND d.revoked=0 AND d.expires>unixepoch() AND a.status='open')",
             [device],|row|row.get(0))?)
    }

    // The pairing worker has closed TDLib and pinned a server-verified ID.
    // Never attach fresh grants to an existing CLI account with the same ID.
    pub fn issue(&self, device: &str, p: &Policy) -> Result<Value> {
        let profile = Profile::existing(&self.base, device)?;
        let _lease = profile.lease()?;
        let root = profile.state()?;
        let user = config::account_id(&root)?;
        ensure!(
            !profile.enabled()? && root.join("db").is_dir() && self.pending(device)?,
            "Pairing expired"
        );
        if let Some(hooks) = &p.webhooks {
            hooks.install(&root)?;
        }
        let deadline = now() + p.lifetime;
        let tokens = Tokens::new(deadline);
        Store::open(&root)?.bind_device(
            &p.client_id,
            &p.grant(user, deadline),
            &self.keys(device)?.bearer(),
        )?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(tx.execute(
            "UPDATE devices SET account=?1,access=?2,access_until=?3,refresh=?4,expires=?5,notifications=?9
             WHERE device=?6 AND client=?7 AND revision=?8 AND revoked=0 AND account IS NULL
             AND expires>unixepoch() AND EXISTS(SELECT 1 FROM apps WHERE client=?7 AND revision=?8 AND status='open')",
             params![user,digest(&tokens.access),tokens.until,digest(&tokens.refresh),deadline,device,p.client_id,p.revision,p.webhooks.is_some()])?==1,
             "Pairing invalidated");
        profile.enable(user)?;
        tx.commit()?;
        Ok(tokens.response(device, deadline, p))
    }

    pub fn refresh(&self, id: &str, key: &str, refresh: &str) -> Result<Option<Value>> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row:Option<(String,u64,String,i64)>=tx.query_row(
            "SELECT d.device,d.expires,a.policy,d.account FROM devices d JOIN apps a ON d.client=a.client AND d.revision=a.revision
             WHERE d.client=?1 AND d.thumbprint=?2 AND d.refresh=?3 AND d.revoked=0 AND d.expires>unixepoch() AND a.status!='disabled'",
            params![id,key,digest(refresh)],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let Some((device, expires, policy, account)) = row else {
            return Ok(None);
        };
        let profile = Profile::existing(&self.base, &device)?;
        if !profile.enabled()? || config::account_id(&profile.state()?).ok() != Some(account) {
            return Ok(None);
        }
        let tokens = Tokens::new(expires);
        let policy: Policy = serde_json::from_str(&policy)?;
        ensure!(tx.execute("UPDATE devices SET access=?2,access_until=?3,refresh=?4 WHERE device=?1 AND refresh=?5",
            params![device,digest(&tokens.access),tokens.until,digest(&tokens.refresh),digest(refresh)])?==1,"Device changed");
        tx.commit()?;
        Ok(Some(tokens.response(&device, expires, &policy)))
    }

    pub fn lookup(&self, token: &str, key: &str) -> Result<Option<Access>> {
        let hash = digest(token);
        let row:Option<(String,u64)>=self.db()?.query_row(
            "SELECT d.device,d.access_until FROM devices d JOIN apps a ON d.client=a.client AND d.revision=a.revision
             WHERE d.access=?1 AND d.thumbprint=?2 AND d.access_until>unixepoch() AND d.expires>unixepoch() AND d.revoked=0 AND a.status!='disabled'",
            params![hash,key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        row.map(|(device, until)| {
            Ok(Access {
                bearer: self.keys(&device)?.bearer(),
                device,
                until,
                hash,
            })
        })
        .transpose()
    }

    pub fn active(&self, a: &Access) -> Result<bool> {
        Ok(self.db()?.query_row("SELECT EXISTS(SELECT 1 FROM devices WHERE device=?1 AND access=?2 AND revoked=0 AND access_until>unixepoch())",
            params![a.device,a.hash],|r|r.get(0))?)
    }

    pub fn revoke(&self, device: &str) -> Result<()> {
        self.db()?
            .execute("UPDATE devices SET revoked=1 WHERE device=?1", [device])?;
        Ok(())
    }
}
