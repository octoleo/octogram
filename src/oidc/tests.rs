use super::*;
use jsonwebtoken::{encode, EncodingKey, Header};
use rsa::{pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts, RsaPrivateKey};
use serde_json::json;
use std::sync::OnceLock;

const ISSUER: &str = "https://issuer.example/realm";
const AUDIENCE: &str = "octogram";

fn pair() -> &'static (EncodingKey, Value) {
    static KEYS: OnceLock<(EncodingKey, Value)> = OnceLock::new();
    KEYS.get_or_init(|| {
        let key = RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
        (
            EncodingKey::from_rsa_der(key.to_pkcs1_der().unwrap().as_bytes()),
            json!({
                "kty":"RSA","kid":"test","use":"sig","alg":"RS256","key_ops":["verify"],
                "n":URL_SAFE_NO_PAD.encode(key.n().to_bytes_be()),
                "e":URL_SAFE_NO_PAD.encode(key.e().to_bytes_be()),
            }),
        )
    })
}

pub(super) fn provider() -> Oidc {
    let keys = signing_keys(json!({"keys":[pair().1]})).unwrap();
    Oidc {
        client: Client::builder().no_proxy().build().unwrap(),
        provider: Metadata {
            issuer: ISSUER.into(),
            // Refuse any network fetch even if a test forces a refresh.
            jwks_uri: "http://invalid.example".into(),
            device_authorization_endpoint: None,
            token_endpoint: None,
        },
        audience: AUDIENCE.into(),
        keys: Mutex::new(Cache {
            keys,
            loaded: Instant::now(),
            attempted: Instant::now(),
        }),
        refresh: Mutex::new(()),
    }
}

pub(super) fn claims() -> Value {
    let now = get_current_timestamp();
    json!({
        "iss":ISSUER, "aud":AUDIENCE, "sub":"alice", "iat":now, "nbf":now,
        "exp":now+300, "client_id":"terminal", "jti":"test1",
        "scope":"messages:read media:read"
    })
}

pub(super) fn sign(typ: &str, kid: &str, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some(typ.into());
    header.kid = Some(kid.into());
    encode(&header, claims, &pair().0).unwrap()
}

#[tokio::test]
async fn exact_issuer_and_https_only() {
    for url in [
        "http://example.org",
        "https://example.org/#frag",
        "https://admin:x@example.org",
        "https://example.org/?query=1",
    ] {
        assert!(Oidc::discover(url, AUDIENCE).await.is_err());
    }
    assert!(Oidc::discover(ISSUER, "").await.is_err());
}

#[test]
fn only_unambiguous_verification_keys() {
    let key = &pair().1;
    assert!(signing_keys(json!({"keys":[key,key]})).is_err());
    for (name, value) in [
        ("alg", json!("RS512")),
        ("use", json!("enc")),
        ("key_ops", json!(["sign"])),
        ("kid", json!("")),
        ("kty", json!("oct")),
        ("n", json!("AA")),
    ] {
        let mut other = key.clone();
        other[name] = value;
        assert!(signing_keys(json!({"keys":[other]})).is_err());
    }
}

#[tokio::test]
async fn verifies_real_signature_and_rejects_modified_tokens() {
    let oidc = provider();
    let mut payload = claims();
    let token = sign("at+jwt", "test", &payload);
    let verified = oidc.verify(&token).await.unwrap();
    assert_eq!(verified.issuer, ISSUER);
    assert_eq!(verified.sub, "alice");
    assert_eq!(verified.expires, payload["exp"].as_u64().unwrap());
    assert_eq!(verified.scopes, ["messages:read", "media:read"]);
    let mut parts: Vec<_> = token.split('.').collect();
    payload["scope"] = json!("messages:send");
    let changed = URL_SAFE_NO_PAD.encode(payload.to_string());
    parts[1] = &changed;
    assert!(oidc.verify(&parts.join(".")).await.is_err());
    for (typ, kid) in [("JWT", "test"), ("at+jwt", "untrusted"), ("at+jwt", "")] {
        assert!(oidc.verify(&sign(typ, kid, &payload)).await.is_err());
    }
}

#[tokio::test]
async fn rejects_wrong_claims_expiry_future_and_missing_scope() {
    let oidc = provider();
    let now = get_current_timestamp();
    for (field, value) in [
        ("iss", json!(format!("{ISSUER}/"))),
        ("aud", json!("other")),
        ("sub", json!("")),
        ("iat", json!(now + 300)),
        ("nbf", json!(now + 300)),
        ("exp", json!(now)),
        ("exp", json!(now - 1)),
        ("jti", Value::Null),
        ("client_id", Value::Null),
        ("scope", Value::Null),
        ("scope", json!("read\twrite")),
        ("cnf", json!({"jkt":"sender-constrained"})),
    ] {
        let mut payload = claims();
        payload[field] = value;
        assert!(
            oidc.verify(&sign("at+jwt", "test", &payload))
                .await
                .is_err(),
            "accepted {field}"
        );
    }
}

#[tokio::test]
async fn refresh_backoff_never_permits_an_expired_key_set() {
    let mut oidc = provider();
    let cache = oidc.keys.get_mut();
    let last = cache.attempted;
    assert!(oidc.key("unknown").await.is_err());
    assert_eq!(oidc.keys.get_mut().attempted, last);
    oidc.keys.get_mut().loaded -= KEY_TTL;
    oidc.keys.get_mut().attempted -= MIN_REFRESH;
    assert!(oidc.key("test").await.is_err());
    let refresh = oidc.keys.get_mut().attempted;
    assert!(refresh >= last);
    assert!(oidc.key("test").await.is_err());
    assert_eq!(oidc.keys.get_mut().attempted, refresh);
}

#[tokio::test]
async fn callers_share_an_in_progress_key_refresh() {
    let mut oidc = provider();
    oidc.keys.get_mut().loaded -= KEY_TTL;
    let refreshing = oidc.refresh.lock().await;
    let mut caller = std::pin::pin!(oidc.key("test"));
    assert!(futures_util::poll!(caller.as_mut()).is_pending());
    oidc.keys.lock().await.loaded = Instant::now();
    drop(refreshing);
    assert!(caller.await.is_ok());
}

#[tokio::test]
async fn effective_permissions_are_the_intersection_of_token_and_local_grant() -> Result<()> {
    use crate::{
        access::{Store, TokenCommand},
        auth::authenticate,
    };
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: TokenCommand,
    }

    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    let oidc = provider();
    let mut payload = claims();
    // Chat IDs from the bearer must never expand local access.
    payload["chats"] = json!([-100123, -100456]);
    let token = sign("at+jwt", "test", &payload);
    assert!(matches!(
        authenticate(&store, Some(&oidc), &token, true).await,
        Err(crate::Error::Forbidden)
    ));

    let command = Cli::try_parse_from([
        "token",
        "grant-oidc",
        "--issuer",
        ISSUER,
        "--sub",
        "alice",
        "--name",
        "feed",
        "--chat",
        "-100123",
        "--scope",
        "messages:read,messages:send",
        "--expires",
        "1h",
    ])?;
    store.run(command.command)?;
    let grant = authenticate(&store, Some(&oidc), &token, true)
        .await
        .ok()
        .context("grant rejected")?;
    assert_eq!(grant.chats, [-100123]);
    assert_eq!(grant.scopes, ["messages:read"]);
    assert_eq!(grant.expires, payload["exp"].as_u64().unwrap());
    assert!(grant.require(-100123, &["messages:read"]).is_ok());
    assert!(grant.require(-100456, &["messages:read"]).is_err());
    assert!(grant.require(-100123, &["messages:send"]).is_err());
    assert!(grant.require(-100123, &["media:read"]).is_err());

    let local = store.issue(
        "feed",
        vec![-100123],
        vec!["messages:read".into()],
        grant.expires,
    )?;
    assert!(matches!(
        authenticate(&store, Some(&oidc), &local, true).await,
        Err(crate::Error::Unauthorized)
    ));
    store.run(TokenCommand::RevokeOidc {
        issuer: ISSUER.into(),
        sub: "alice".into(),
    })?;
    assert!(matches!(
        authenticate(&store, Some(&oidc), &token, true).await,
        Err(crate::Error::Forbidden)
    ));
    Ok(())
}
