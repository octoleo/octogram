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
async fn pairing_requires_the_registered_client_and_explicit_provider_scope() -> Result<()> {
    let oidc = provider();
    let mut payload = claims();
    payload["scope"] = json!("openid applications:pair");
    let token = sign("at+jwt", "test", &payload);
    oidc.verify_pairing(&token, "terminal").await?;
    for client in ["other", "Terminal", "*"] {
        assert!(oidc.verify_pairing(&token, client).await.is_err());
    }

    for (field, value) in [
        ("scope", json!("messages:read")),
        ("scope", json!("*")),
        ("scope", json!("applications:*")),
        ("scope", json!("applications:pairing")),
        ("client_id", Value::Null),
        ("iss", json!("https://other.example")),
        ("aud", json!("other")),
        ("exp", json!(get_current_timestamp())),
        ("cnf", json!({"jkt":"bound"})),
    ] {
        let mut wrong = payload.clone();
        wrong[field] = value;
        let token = sign("at+jwt", "test", &wrong);
        assert!(
            oidc.verify_pairing(&token, "terminal").await.is_err(),
            "accepted {field}"
        );
    }
    let id_token = sign("JWT", "test", &payload);
    assert!(oidc.verify_pairing(&id_token, "terminal").await.is_err());
    Ok(())
}

#[tokio::test]
async fn application_pairing_and_chat_grants_are_independent() -> Result<()> {
    let oidc = provider();
    let dir = tempfile::tempdir()?;
    crate::config::pin_account(dir.path(), 7)?;
    let store = crate::access::Store::open(dir.path())?;
    assert!(grant_alice(&store, "applications:pair").is_err());
    grant_alice(&store, "messages:read")?;
    let ordinary = sign("at+jwt", "test", &claims());
    assert!(oidc.verify_pairing(&ordinary, "terminal").await.is_err());
    let mut payload = claims();
    payload["scope"] = json!("applications:pair");
    let token = sign("at+jwt", "test", &payload);
    oidc.verify_pairing(&token, "terminal").await?;
    let grant = crate::auth::authenticate(&store, Some(&oidc), &token, true)
        .await
        .ok()
        .context("missing existing grant")?;
    assert!(grant.scopes.is_empty());
    assert!(grant.require(-100123, &["messages:read"]).is_err());
    Ok(())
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

fn grant_alice(store: &crate::access::Store, scopes: &str) -> Result<()> {
    use crate::access::TokenCommand;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: TokenCommand,
    }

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
        scopes,
        "--expires",
        "1h",
    ])?;
    store.run(command.command)
}

#[tokio::test]
async fn effective_permissions_are_the_intersection_of_token_and_local_grant() -> Result<()> {
    use crate::{
        access::{Store, TokenCommand},
        auth::authenticate,
    };

    let dir = tempfile::tempdir()?;
    crate::config::pin_account(dir.path(), 7)?;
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

    grant_alice(&store, "messages:read,messages:send")?;
    let grant = authenticate(&store, Some(&oidc), &token, true)
        .await
        .ok()
        .context("grant rejected")?;
    assert_eq!(grant.chats, crate::access::Chats::Selected(vec![-100123]));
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
    // Even the broadest local policy must honor the bearer scope and expiry.
    use clap::Parser;
    let cli = crate::Cli::try_parse_from([
        "octogram",
        "token",
        "grant-oidc",
        "--issuer",
        ISSUER,
        "--sub",
        "alice",
        "--name",
        "feed",
        "--all-chats",
        "--all-scopes",
        "--expires",
        "1h",
    ])?;
    let crate::Command::Token { command } = cli.command else {
        unreachable!()
    };
    store.run(command)?;
    let all = authenticate(&store, Some(&oidc), &token, true)
        .await
        .ok()
        .context("all-chat grant rejected")?;
    assert_eq!(all.expires, grant.expires);
    assert!(all.require(-100456, &["messages:read"]).is_ok());
    assert!(all.require(123, &["media:read"]).is_ok());
    assert!(all.require(-100456, &["messages:send"]).is_err());
    assert!(store.active(grant.id).await.is_err());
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

#[tokio::test]
async fn tdlib_client_requires_explicit_local_and_provider_permission() -> Result<()> {
    use crate::{access::Store, auth::authenticate};
    use clap::Parser;
    let dir = tempfile::tempdir()?;
    crate::config::pin_account(dir.path(), 7)?;
    let store = Store::open(dir.path())?;
    let oidc = provider();
    let grant = |scopes: &[&str]| -> Result<()> {
        let args = [
            "octogram",
            "token",
            "grant-oidc",
            "--issuer",
            ISSUER,
            "--sub",
            "alice",
            "--name",
            "client",
            "--all-chats",
            "--expires",
            "1h",
        ];
        let cli = crate::Cli::try_parse_from(args.into_iter().chain(scopes.iter().copied()))?;
        let crate::Command::Token { command } = cli.command else {
            unreachable!()
        };
        store.run(command)
    };
    for (local, scope, allowed) in [
        (&["--all-scopes"][..], "tdlib:client", false),
        (&["--scope", "tdlib:client"], "*", false),
        (&["--scope", "tdlib:client"], "tdlib:*", false),
        (&["--scope", "tdlib:client"], "tdlib:client", true),
    ] {
        grant(local)?;
        let mut payload = claims();
        payload["scope"] = json!(scope);
        let token = sign("at+jwt", "test", &payload);
        let effective = authenticate(&store, Some(&oidc), &token, true)
            .await
            .ok()
            .context("grant rejected")?;
        assert_eq!(effective.account_id, 7);
        assert_eq!(effective.require_all(&["tdlib:client"]).is_ok(), allowed);
    }
    Ok(())
}

#[tokio::test]
async fn oidc_media_links_require_both_scopes_and_follow_the_issuing_grant() -> Result<()> {
    use crate::{
        access::Store,
        api::{router, App},
    };
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    struct Audio;
    #[async_trait::async_trait]
    impl crate::Telegram for Audio {
        async fn request(&self, req: Value) -> Result<Value> {
            assert_eq!(req["@type"], "getMessage");
            Ok(json!({
                "id":17, "chat_id":-100123, "can_be_saved":true,
                "content":{"@type":"messageAudio","audio":{
                    "mime_type":"audio/mpeg","audio":{"id":7,"size":1234}
                }}
            }))
        }
        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Value> {
            unreachable!()
        }
    }

    let dir = tempfile::tempdir()?;
    crate::config::pin_account(dir.path(), 7)?;
    let store = Store::open(dir.path())?;
    let app = router(App::new(
        std::sync::Arc::new(Audio),
        store.clone(),
        Some(provider()),
        true,
        dir.path().to_owned(),
    ));
    let base = claims();
    let issue = |scope: &str| {
        let mut payload = base.clone();
        payload["scope"] = json!(scope);
        let token = sign("at+jwt", "test", &payload);
        app.clone().oneshot(
            Request::post("/v1/chats/-100123/messages/17/media/sign")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"kind":"stream","expires_in":900}"#))
                .unwrap(),
        )
    };

    for scope in ["media:read", "media:sign"] {
        grant_alice(&store, scope)?;
        assert_eq!(issue("media:read media:sign").await?.status(), 403);
    }
    grant_alice(&store, "media:read,media:sign")?;
    for scope in ["media:read", "media:sign"] {
        assert_eq!(issue(scope).await?.status(), 403);
    }
    let response = issue("media:read media:sign").await?;
    assert_eq!(response.status(), 200);
    let signed: Value = serde_json::from_slice(&to_bytes(response.into_body(), 2048).await?)?;
    assert_eq!(signed["expires_at"], base["exp"]);
    let url = signed["url"].as_str().context("missing signed URL")?;
    let head = || {
        app.clone()
            .oneshot(Request::head(url).body(Body::empty()).unwrap())
    };
    assert_eq!(head().await?.status(), 200);

    // Replacing even an identical grant must invalidate earlier links.
    grant_alice(&store, "media:read,media:sign")?;
    assert_eq!(head().await?.status(), 401);
    Ok(())
}
