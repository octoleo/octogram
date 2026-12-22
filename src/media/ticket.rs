//! A media ticket is a short-lived capability for one specific representation.
//! It is never an API bearer token. No credentials or TDLib handles are stored
//! with the ticket, and the signing key lives only for this server process.
use super::{resolve, MediaKind};
use crate::{
    api::{Access, App, Service},
    auth,
    read::Rendition,
    Error,
};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    Extension, Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{
    decode, encode, get_current_timestamp as now, Algorithm, DecodingKey, EncodingKey, Header,
    Validation,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SIGN: &[&str] = &["media:read", "media:sign"];
const READ: &[&str] = &["media:read"];
const TYPE: &str = "octogram-media+jwt";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sign {
    kind: MediaKind,
    #[serde(default = "default_ttl")]
    expires_in: u64,
}

fn default_ttl() -> u64 {
    300
}

#[derive(Serialize, Deserialize, Clone)]
struct Claims {
    grant: i64,
    exp: u64,
    issuer_expires: u64,
    path: String,
    asset: String,
}

// Link identity must change when a post is edited to replace the file.
// The TDLib ID is process-local, as is the key used to sign these tickets.
fn identity(file: &Rendition, path: &str) -> String {
    let digest = Sha256::new()
        .chain_update(path)
        .chain_update(file.file_id.to_be_bytes())
        .chain_update(file.unique_id.as_deref().unwrap_or_default())
        .finalize();
    URL_SAFE_NO_PAD.encode(digest)
}

pub(crate) async fn sign(
    State(app): Service,
    Extension(grant): Access,
    Path((chat, mid)): Path<(i64, i64)>,
    Json(spec): Json<Sign>,
) -> Result<Json<Value>, Error> {
    grant.require(chat, SIGN)?;
    if !(1..=900).contains(&spec.expires_in) {
        return Err(Error::Invalid);
    }
    let file = resolve(&app, chat, mid, spec.kind).await?;
    app.store.active(grant.id).await?.require(chat, SIGN)?;
    let issued = now();
    if grant.expires <= issued {
        return Err(Error::Unauthorized);
    }
    let path = spec.kind.path(chat, mid);
    let claims = Claims {
        grant: grant.id,
        exp: grant.expires.min(issued + spec.expires_in),
        issuer_expires: grant.expires,
        asset: identity(&file, &path),
        path,
    };
    let mut header = Header::new(Algorithm::HS256);
    header.typ = Some(TYPE.into());
    let ticket = encode(
        &header,
        &claims,
        &EncodingKey::from_secret(&app.media_secret),
    )
    .map_err(|_| Error::Unavailable)?;
    Ok(Json(json!({
        "url":format!("{}?ticket={ticket}", claims.path),
        "expires_at":claims.exp
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    ticket: Option<String>,
}

pub(super) struct Permission {
    grant: i64,
    chat: i64,
    issuer_expires: u64,
    ticket: Option<Claims>,
}

impl Permission {
    /// This is the only place that accepts a ticket. Call before any TDLib
    /// lookup, including HEAD and range probes that won't return file bytes.
    pub(super) async fn authorize(
        app: &App,
        headers: &HeaderMap,
        query: Query,
        chat: i64,
        mid: i64,
        kind: MediaKind,
    ) -> Result<Self, Error> {
        let Some(ticket) = query.ticket else {
            let grant = app.verify(auth::bearer(headers)?).await?;
            grant.require(chat, READ)?;
            return Ok(Self {
                grant: grant.id,
                chat,
                issuer_expires: grant.expires,
                ticket: None,
            });
        };
        if ticket.len() > 1024 || headers.contains_key(header::AUTHORIZATION) {
            return Err(Error::Unauthorized);
        }
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        let data = decode::<Claims>(
            &ticket,
            &DecodingKey::from_secret(&app.media_secret),
            &validation,
        )
        .map_err(|_| Error::Unauthorized)?;
        let claims = data.claims;
        if data.header.typ.as_deref() != Some(TYPE) || claims.path != kind.path(chat, mid) {
            return Err(Error::Unauthorized);
        }
        let permission = Self {
            grant: claims.grant,
            chat,
            issuer_expires: claims.issuer_expires,
            ticket: Some(claims),
        };
        permission.check(app).await?;
        Ok(permission)
    }

    pub(super) fn verify_asset(&self, file: &Rendition) -> Result<(), Error> {
        if self
            .ticket
            .as_ref()
            .is_some_and(|c| c.asset != identity(file, &c.path))
        {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    pub(super) async fn check(&self, app: &App) -> Result<(), Error> {
        if self
            .ticket
            .as_ref()
            .is_some_and(|ticket| ticket.exp <= now())
        {
            return Err(Error::Unauthorized);
        }
        self.check_issuer(app).await
    }

    /// The URL authorizes starting a response, not its transfer speed. Keep
    /// checking the issuing grant and the original OAuth deadline mid-stream.
    pub(super) async fn check_issuer(&self, app: &App) -> Result<(), Error> {
        if self.issuer_expires <= now() {
            return Err(Error::Unauthorized);
        }
        let scopes = if self.ticket.is_some() { SIGN } else { READ };
        app.store
            .active(self.grant)
            .await?
            .require(self.chat, scopes)
    }
}
