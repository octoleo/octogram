//! OAuth resource server. Trusted endpoints come exclusively from the configured
//! OpenID issuer. Local chat grants are evaluated separately on every request.

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{
    decode, decode_header, get_current_timestamp, Algorithm, DecodingKey, Validation,
};
use reqwest::{redirect::Policy, Client, Response, Url};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

mod device;
pub use device::login;
#[cfg(test)]
mod tests;

const KEY_TTL: Duration = Duration::from_secs(300);
const MIN_REFRESH: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 1_048_576;

pub struct Identity {
    pub issuer: String,
    pub sub: String,
    pub scopes: Vec<String>,
    pub expires: u64,
}

pub struct Oidc {
    client: Client,
    provider: Metadata,
    audience: String,
    keys: Mutex<Cache>,
    refresh: Mutex<()>,
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    jwks_uri: String,
    device_authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
}

struct Cache {
    keys: HashMap<String, DecodingKey>,
    loaded: Instant,
    attempted: Instant,
}

impl Cache {
    fn fresh(&self, kid: &str) -> Option<DecodingKey> {
        if self.loaded.elapsed() >= KEY_TTL {
            return None;
        }
        self.keys.get(kid).cloned()
    }
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: Value,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    client_id: Option<String>,
    jti: Option<String>,
    scope: Option<String>,
    cnf: Option<Value>,
    azp: Option<String>,
    at_hash: Option<String>,
}

fn https(uri: &str) -> Result<Url> {
    let url = Url::parse(uri)?;
    ensure!(
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "expected an HTTPS endpoint without credentials or fragment"
    );
    Ok(url)
}

async fn read_json<T: DeserializeOwned>(mut response: Response) -> Result<T> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= MAX_BODY,
            "oversized provider response"
        );
        body.extend_from_slice(&chunk);
    }
    // A provider response may contain credentials. Keep parse errors generic.
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("invalid provider response"))
}

async fn get<T: DeserializeOwned>(client: &Client, uri: &str) -> Result<T> {
    let response = client.get(https(uri)?).send().await?;
    ensure!(
        response.status().is_success(),
        "provider returned {}",
        response.status()
    );
    read_json(response).await
}

fn signing_keys(document: Value) -> Result<HashMap<String, DecodingKey>> {
    let mut keys = HashMap::new();
    for key in document["keys"].as_array().context("invalid JWKS")? {
        // Providers often publish encryption keys and other algorithm families too.
        if key["kty"] != "RSA"
            || key.get("alg").is_some_and(|v| v != "RS256")
            || key.get("use").is_some_and(|v| v != "sig")
            || key.get("key_ops").is_some_and(|v| {
                !v.as_array()
                    .is_some_and(|ops| ops.iter().any(|op| op == "verify"))
            })
        {
            continue;
        }
        let Some(kid) = key["kid"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let n = URL_SAFE_NO_PAD.decode(key["n"].as_str().context("missing modulus")?)?;
        let e = URL_SAFE_NO_PAD.decode(key["e"].as_str().context("missing exponent")?)?;
        ensure!(
            (256..=512).contains(&n.len()) && n[0] >= 128 && !e.is_empty(),
            "invalid RSA public key"
        );
        let key = DecodingKey::from_rsa_raw_components(&n, &e);
        ensure!(
            keys.insert(kid.to_owned(), key).is_none(),
            "ambiguous signing key ID"
        );
    }
    ensure!(
        !keys.is_empty(),
        "provider has no usable RS256 signing keys"
    );
    Ok(keys)
}

impl Oidc {
    pub(crate) fn validate_configuration(issuer: &str, audience: &str) -> Result<()> {
        ensure!(
            https(issuer)?.query().is_none(),
            "issuer cannot contain a query"
        );
        ensure!(!audience.trim().is_empty(), "missing API audience");
        Ok(())
    }

    pub async fn discover(issuer: &str, audience: &str) -> Result<Self> {
        Self::validate_configuration(issuer, audience)?;
        let client = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?;
        let uri = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let provider: Metadata = get(&client, &uri).await?;
        ensure!(provider.issuer == issuer, "provider issuer mismatch");
        let keys = signing_keys(get(&client, &provider.jwks_uri).await?)?;
        Ok(Self {
            client,
            provider,
            audience: audience.to_owned(),
            keys: Mutex::new(Cache {
                keys,
                loaded: Instant::now(),
                attempted: Instant::now(),
            }),
            refresh: Mutex::new(()),
        })
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey> {
        if let Some(key) = self.keys.lock().await.fresh(kid) {
            return Ok(key);
        }
        // Concurrent callers needing a refreshed key wait for the first fetch.
        // Callers with a still-valid key never wait for provider I/O.
        let _refresh = self.refresh.lock().await;
        let mut cache = self.keys.lock().await;
        if let Some(key) = cache.fresh(kid) {
            return Ok(key);
        }
        // Throttle unfamiliar IDs even if a refresh fails or gets cancelled.
        ensure!(
            cache.attempted.elapsed() >= MIN_REFRESH,
            "unknown or expired signing key"
        );
        cache.attempted = Instant::now();
        drop(cache);
        let keys = signing_keys(get(&self.client, &self.provider.jwks_uri).await?)?;
        let mut cache = self.keys.lock().await;
        cache.keys = keys;
        cache.loaded = Instant::now();
        cache.keys.get(kid).cloned().context("unknown signing key")
    }

    async fn claims(&self, token: &str, id_client: Option<&str>) -> Result<Claims> {
        ensure!(token.len() <= 16384, "oversized JWT");
        let header = decode_header(token)?;
        ensure!(
            header.alg == Algorithm::RS256
                && header.crit.is_none()
                && header.jku.is_none()
                && header.jwk.is_none()
                && header.x5u.is_none(),
            "unsupported JWT header"
        );
        let typ = header.typ.as_deref().unwrap_or_default();
        if id_client.is_some() {
            ensure!(
                typ.is_empty() || typ.eq_ignore_ascii_case("JWT"),
                "expected an ID token"
            );
        } else {
            ensure!(
                typ.eq_ignore_ascii_case("at+jwt")
                    || typ.eq_ignore_ascii_case("application/at+jwt"),
                "expected a JWT access token"
            );
        }
        let kid = header
            .kid
            .filter(|id| !id.is_empty())
            .context("missing key ID")?;
        let key = self.key(&kid).await?;
        let mut rules = Validation::new(Algorithm::RS256);
        rules.set_issuer(&[&self.provider.issuer]);
        rules.set_audience(&[id_client.unwrap_or(&self.audience)]);
        rules.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        rules.leeway = 0;
        rules.validate_nbf = true;
        let claims = decode::<Claims>(token, &key, &rules)?.claims;
        let now = get_current_timestamp();
        ensure!(
            !claims.sub.trim().is_empty()
                && !claims.sub.chars().any(char::is_control)
                && claims.iat <= now
                && claims.exp > now
                && claims.nbf.is_none_or(|nbf| nbf <= now),
            "invalid subject or token lifetime"
        );
        if let Some(client) = id_client {
            ensure!(
                (claims.aud == client
                    || claims
                        .aud
                        .as_array()
                        .is_some_and(|a| a.len() == 1 && a[0] == client))
                    && claims.azp.as_deref().is_none_or(|azp| azp == client),
                "unexpected ID token recipient"
            );
        } else {
            ensure!(
                claims.client_id.as_ref().is_some_and(|id| !id.is_empty())
                    && claims.jti.as_ref().is_some_and(|id| !id.is_empty())
                    && claims.cnf.is_none(),
                "expected an RFC 9068 bearer token"
            );
            let scope = claims
                .scope
                .as_deref()
                .context("missing access token scope")?;
            // RFC 6749 section 3.3 permits printable ASCII scope tokens
            // excluding quotes and backslashes, separated by one space.
            ensure!(
                scope.split(' ').all(|name| !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))),
                "invalid access token scope"
            );
        }
        Ok(claims)
    }

    /// Authorize starting a Telegram login for one registered OAuth client.
    /// Pairing creates no OIDC chat grant and yields no resource identity.
    pub(crate) async fn verify_pairing(&self, token: &str, client_id: &str) -> Result<()> {
        let claims = self.claims(token, None).await?;
        ensure!(
            claims.client_id.as_deref() == Some(client_id)
                && claims.scope.as_deref().is_some_and(|scopes| {
                    scopes.split(' ').any(|scope| scope == "applications:pair")
                }),
            "access token does not authorize application pairing"
        );
        Ok(())
    }

    pub async fn verify(&self, bearer: &str) -> Result<Identity> {
        let claims = self.claims(bearer, None).await?;
        Ok(Identity {
            issuer: claims.iss,
            sub: claims.sub,
            scopes: claims
                .scope
                .unwrap_or_default()
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect(),
            expires: claims.exp,
        })
    }
}
