//! Public-client device authorization (RFC 8628). Device codes are exchanged
//! directly with the discovered provider. Only the access token goes to stdout.

use super::{https, read_json, Oidc};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::{sleep, timeout};

#[derive(Deserialize)]
struct Device {
    verification_uri: String,
    user_code: String,
    device_code: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    token_type: String,
    id_token: String,
}

#[derive(Deserialize)]
struct Failure {
    error: String,
}

pub async fn login(issuer: &str, audience: &str, client_id: &str, scope: &str) -> Result<()> {
    ensure!(!client_id.trim().is_empty(), "missing public client ID");
    let oidc = Oidc::discover(issuer, audience).await?;
    let device_uri = https(
        oidc.provider
            .device_authorization_endpoint
            .as_deref()
            .context("provider does not advertise device authorization")?,
    )?;
    let token_uri = https(
        oidc.provider
            .token_endpoint
            .as_deref()
            .context("provider does not advertise a token endpoint")?,
    )?;
    let mut scopes: Vec<_> = scope.split_ascii_whitespace().collect();
    if !scopes.contains(&"openid") {
        scopes.push("openid");
    }
    let response = oidc
        .client
        .post(device_uri)
        .form(&[("client_id", client_id), ("scope", &scopes.join(" "))])
        .send()
        .await?;
    ensure!(
        response.status().is_success(),
        "device request rejected ({})",
        response.status()
    );
    let device: Device = read_json(response).await?;
    let link = https(&device.verification_uri)?;
    ensure!(
        !device.user_code.is_empty()
            && device.user_code.bytes().all(|b| b.is_ascii_graphic())
            && !device.device_code.is_empty(),
        "invalid provider device code"
    );
    eprintln!(
        "Open {link} and enter the code {} to authorize OctoGram.",
        device.user_code
    );
    let duration = Duration::from_secs(device.expires_in.min(3600));
    let tokens = timeout(duration, poll(&oidc, token_uri, client_id, device))
        .await
        .context("device login expired")??;
    let subject = validate_tokens(&oidc, client_id, &tokens).await?;
    eprintln!("Verified OIDC subject {subject:?}");
    println!("{}", tokens.access_token);
    Ok(())
}

async fn poll(oidc: &Oidc, url: Url, client_id: &str, device: Device) -> Result<Tokens> {
    let mut interval = device.interval.unwrap_or(5).clamp(1, 3600);
    loop {
        sleep(Duration::from_secs(interval)).await;
        let response = oidc
            .client
            .post(url.clone())
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id),
                ("device_code", &device.device_code),
            ])
            .send()
            .await;
        let response = match response {
            Err(err) if err.is_timeout() => {
                interval = (interval * 2).min(3600);
                continue;
            }
            result => result?,
        };
        if response.status().is_success() {
            return read_json(response).await;
        }
        ensure!(
            response.status() == StatusCode::BAD_REQUEST,
            "token endpoint returned {}",
            response.status()
        );
        let failure: Failure = read_json(response).await?;
        match failure.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += 5,
            "access_denied" => bail!("device login denied"),
            "expired_token" => bail!("device login expired"),
            _ => bail!("device login failed"),
        }
    }
}

async fn validate_tokens(oidc: &Oidc, client: &str, tokens: &Tokens) -> Result<String> {
    ensure!(
        tokens.token_type.eq_ignore_ascii_case("Bearer"),
        "expected bearer token"
    );
    // RFC 8628 has no front-channel token or nonce exchange. Validate both
    // signed responses and the optional OIDC access-token hash instead.
    let id = oidc.claims(&tokens.id_token, Some(client)).await?;
    let access = oidc.claims(&tokens.access_token, None).await?;
    ensure!(
        access.client_id.as_deref() == Some(client) && id.sub == access.sub,
        "access token does not match the authorized identity"
    );
    if let Some(expected) = id.at_hash {
        let hash = Sha256::digest(tokens.access_token.as_bytes());
        ensure!(
            URL_SAFE_NO_PAD.encode(&hash[..16]) == expected,
            "access token hash mismatch"
        );
    }
    Ok(id.sub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc::tests::{claims, provider, sign};
    use serde_json::json;

    #[tokio::test]
    async fn device_poll_resumes_after_pending() -> Result<()> {
        use axum::{routing::post, Form, Json, Router};
        use std::collections::HashMap;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let pending = Arc::new(AtomicBool::new(true));
        let app = Router::new().route(
            "/token",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let first = pending.swap(false, Ordering::SeqCst);
                async move {
                    assert_eq!(
                        form["grant_type"],
                        "urn:ietf:params:oauth:grant-type:device_code"
                    );
                    assert_eq!(form["client_id"], "terminal");
                    assert_eq!(form["device_code"], "code");
                    if first {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error":"authorization_pending"})),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token":"access", "id_token":"id", "token_type":"Bearer"
                            })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let uri = Url::parse(&format!("http://{}/token", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let device = Device {
            verification_uri: "https://issuer.example/verify".into(),
            user_code: "human-code".into(),
            device_code: "code".into(),
            expires_in: 120,
            interval: Some(1),
        };
        let oidc = provider();
        let tokens = timeout(
            Duration::from_secs(15),
            poll(&oidc, uri, "terminal", device),
        )
        .await??;
        server.abort();
        assert_eq!(tokens.access_token, "access");
        Ok(())
    }

    #[tokio::test]
    async fn checks_id_token_recipient_identity_and_access_token_hash() -> Result<()> {
        let oidc = provider();
        let access_token = sign("at+jwt", "test", &claims());
        let mut id = claims();
        id["aud"] = json!("terminal");
        id["at_hash"] =
            json!(URL_SAFE_NO_PAD.encode(&Sha256::digest(access_token.as_bytes())[..16]));
        let mut tokens = Tokens {
            id_token: sign("JWT", "test", &id),
            token_type: "Bearer".into(),
            access_token,
        };
        assert_eq!(validate_tokens(&oidc, "terminal", &tokens).await?, "alice");
        for field in ["azp", "sub", "aud", "at_hash"] {
            let mut wrong = id.clone();
            wrong[field] = json!("unrelated");
            tokens.id_token = sign("JWT", "test", &wrong);
            assert!(
                validate_tokens(&oidc, "terminal", &tokens).await.is_err(),
                "accepted wrong {field}"
            );
        }
        Ok(())
    }
}
