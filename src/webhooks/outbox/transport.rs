//! Every attempt resolves afresh and connects only to the validated addresses.
//! Never log the URL, credentials, reqwest errors, request or response bodies.
use super::{Hook, Job, Queue, Telegram};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use reqwest::{header, redirect, Client, RequestBuilder, StatusCode, Url};
use sha2::Sha256;
use std::{
    net::IpAddr,
    os::unix::fs::FileTypeExt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    Delivered,
    Retry(u64),
    Failed,
    Suppress,
    Paused,
}

// Conservatively exclude special-purpose networks in the IANA registries.
// Restrict IPv6 to ordinary global unicast, excluding transition mechanisms.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !matches!(
            v4.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

fn host(url: &Url) -> Result<&str> {
    let name = url.host_str().context("Missing webhook host")?;
    Ok(name.trim_matches(['[', ']']))
}

const LOCAL_PREFIX: &str = "http+unix://localhost/";

pub(in crate::webhooks) fn validate_url(value: &str, signed: bool) -> Result<()> {
    if let Some(label) = value.strip_prefix(LOCAL_PREFIX) {
        ensure!(signed, "Local webhook receivers require a signing secret");
        ensure!(
            (1..=64).contains(&label.len())
                && !matches!(label, "." | "..")
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "Invalid local webhook name"
        );
        return Ok(());
    }
    ensure!(
        value.len() <= 4096 && !value.chars().any(char::is_control),
        "Invalid webhook URL"
    );
    let url = Url::parse(value).context("Invalid webhook URL")?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0),
        "Expected HTTPS webhook without userinfo or fragment"
    );
    let name = host(&url)?.trim_end_matches('.');
    let remote = match name.parse() {
        Ok(ip) => public(ip),
        Err(_) => name.contains('.') && !name.ends_with(".localhost") && !name.ends_with(".local"),
    };
    ensure!(remote, "Webhook must use a public address");
    Ok(())
}

fn request(
    client: &Client,
    url: Url,
    hook: &Hook,
    job: &Job,
    timestamp: u64,
) -> Result<RequestBuilder> {
    let mut req = client
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Octogram-Delivery", &job.delivery)
        .header("X-Octogram-Timestamp", timestamp.to_string());
    if let Some(bearer) = &hook.bearer {
        req = req.bearer_auth(bearer);
    }
    if let Some(secret) = &hook.secret {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .map_err(|_| anyhow::anyhow!("Invalid signing secret"))?;
        mac.update(format!("{timestamp}.{}.", job.delivery).as_bytes());
        mac.update(&job.body);
        let signature = format!("sha256={:x}", mac.finalize().into_bytes());
        req = req.header("X-Octogram-Signature", signature);
    }
    Ok(req.body(job.body.clone()))
}

fn classify(status: StatusCode, retry_after: Option<&header::HeaderValue>) -> Outcome {
    if status.is_success() {
        Outcome::Delivered
    } else if status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429) {
        let seconds = retry_after
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Outcome::Retry(seconds)
    } else {
        Outcome::Failed
    }
}

async fn attempt(hook: &Hook, job: &Job, queue: &Queue, td: &dyn Telegram) -> Result<Outcome> {
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5));
    let (client, url) = if let Some(label) = hook.url.strip_prefix(LOCAL_PREFIX) {
        // This URL can only choose a route. Neither the filesystem path nor
        // the TCP transport is configurable for a local receiver.
        validate_url(&hook.url, hook.secret.is_some())?;
        let file = tokio::fs::symlink_metadata(&queue.socket).await?;
        ensure!(
            file.file_type().is_socket(),
            "Expected private receiver socket"
        );
        (
            client.unix_socket(queue.socket.clone()).build()?,
            Url::parse(&format!("http://localhost/{label}"))?,
        )
    } else {
        let url = Url::parse(&hook.url)?;
        let name = host(&url)?;
        let port = url.port_or_known_default().context("Missing port")?;
        let addresses: Vec<_> = tokio::net::lookup_host((name, port)).await?.collect();
        if addresses.is_empty() || !addresses.iter().all(|addr| public(addr.ip())) {
            return Ok(Outcome::Failed);
        }
        (
            client
                .https_only(true)
                .resolve_to_addrs(name, &addresses)
                .build()?,
            url,
        )
    };
    // The source message may have been removed or the account signed out
    // while DNS was resolving. No HTTP request has started yet.
    if !queue.pending(&job.delivery).await? || !td.is_ready() {
        return Ok(Outcome::Paused);
    }
    post(&client, url, hook, job).await
}

async fn post(client: &Client, url: Url, hook: &Hook, job: &Job) -> Result<Outcome> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let response = request(client, url, hook, job, now)?.send().await?;
    Ok(classify(
        response.status(),
        response.headers().get(header::RETRY_AFTER),
    ))
}

pub(super) async fn send(hook: &Hook, job: &Job, queue: &Queue, td: &dyn Telegram) -> Outcome {
    // Limit the whole operation, including DNS. Discard any error details.
    match tokio::time::timeout(Duration::from_secs(10), attempt(hook, job, queue, td)).await {
        Ok(Ok(outcome)) => outcome,
        _ => Outcome::Retry(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webhooks::test_hook;

    #[test]
    fn only_public_https_targets() {
        for value in [
            "http://example.com",
            "https://admin@example.com",
            "https://example.com/path#fragment",
            "https://localhost",
            "https://api.localhost.",
            "https://10.0.0.1",
            "https://127.1",
            "https://169.254.169.254/",
            "https://100.64.1.2",
            "https://[::1]",
            "https://[::ffff:127.0.0.1]",
            "https://[64:ff9b::a00:1]",
            "https://[2002:7f00:1::]",
            "https://[fd00::1]",
            "https://[fe80::1]",
        ] {
            assert!(validate_url(value, true).is_err(), "{value}");
        }
        assert!(validate_url("https://example.org/events", false).is_ok());
        assert!(public("2606:4700:4700::1111".parse().unwrap()));
        assert!(public("1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn delivery_headers_authenticate_exact_bytes_and_delivery_identity() -> Result<()> {
        let mut hook = test_hook();
        hook.bearer = Some("receiver-token".to_owned());
        hook.secret = Some("0123456789abcdef0123456789abcdef".to_owned());
        let job = Job {
            delivery: "0123456789abcdef0123456789abcdef".to_owned(),
            body: br#"{"type":"new"}"#.to_vec(),
            attempts: 0,
            wait: 0,
            message: None,
        };
        let client = Client::new();
        let url = Url::parse("https://example.org/events")?;
        let req = request(&client, url.clone(), &hook, &job, 1700000000)?.build()?;
        assert_eq!(
            req.headers()[header::AUTHORIZATION],
            "Bearer receiver-token"
        );
        assert_eq!(req.headers()["X-Octogram-Delivery"], job.delivery);
        assert_eq!(req.headers()["X-Octogram-Timestamp"], "1700000000");
        assert_eq!(
            req.headers()["X-Octogram-Signature"],
            "sha256=5f8be5de050a317921bc64fec5ba3eb92ec4aeee15ba69dd445e8cd94fb21f11"
        );
        assert_eq!(req.body().unwrap().as_bytes().unwrap(), job.body);
        hook.bearer = None;
        hook.secret = None;
        let req = request(&client, url, &hook, &job, 1700000000)?.build()?;
        assert!(!req.headers().contains_key(header::AUTHORIZATION));
        assert!(!req.headers().contains_key("X-Octogram-Signature"));
        Ok(())
    }

    #[test]
    fn redirects_and_permanent_errors_are_separate_from_transient_failures() {
        assert_eq!(classify(StatusCode::ACCEPTED, None), Outcome::Delivered);
        for code in [301, 307, 400, 401, 403, 404, 410] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(classify(status, None), Outcome::Failed);
        }
        let delay = header::HeaderValue::from_static("120");
        for code in [408, 425, 429, 500, 503] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(classify(status, Some(&delay)), Outcome::Retry(120));
        }
    }

    #[tokio::test]
    async fn receiver_can_deduplicate_after_a_retry() -> Result<()> {
        use crate::webhooks::outbox::{finish, next, open, status, tests::insert};
        use axum::{body::Bytes, routing, Router};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        // Only the fixture supplies an HTTP client. Configured destinations
        // go through attempt(), which enforces HTTPS and public addresses.
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()?;
        let (sent, mut received) = tokio::sync::mpsc::channel(2);
        let first = Arc::new(AtomicBool::new(true));
        let receiver = routing::post(move |headers: header::HeaderMap, body: Bytes| {
            let sent = sent.clone();
            let retry = first.swap(false, Ordering::Relaxed);
            async move {
                sent.send((headers, body)).await.unwrap();
                if retry {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::NO_CONTENT
                }
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", receiver))
                .await
                .unwrap();
        });
        let dir = tempfile::tempdir()?;
        crate::config::pin_account(dir.path(), 7)?;
        let mut db = open(dir.path())?;
        let mut hook = test_hook();
        hook.bearer = Some("receiver-only".into());
        let body = br#"{"type":"new"}"#;
        insert(&mut db, "a", body)?;
        let first = next(&mut db, "a")?.unwrap();
        let result = post(&client, url.clone(), &hook, &first).await?;
        assert_eq!(result, Outcome::Retry(0));
        finish(&mut db, &first, result)?;
        db.execute("UPDATE jobs SET due=0", [])?;
        let retry = next(&mut db, "a")?.unwrap();
        let result = post(&client, url, &hook, &retry).await?;
        assert_eq!(result, Outcome::Delivered);
        finish(&mut db, &retry, result)?;
        server.abort();
        for _ in 0..2 {
            let (headers, bytes) = received.try_recv()?;
            assert_eq!(headers[header::AUTHORIZATION], "Bearer receiver-only");
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
            assert_eq!(headers["X-Octogram-Delivery"], first.delivery);
            assert_eq!(bytes.as_ref(), body);
        }
        let info = status(dir.path())?;
        assert_eq!(info["delivered"], 1);
        assert_eq!(info["pending"], 0);
        Ok(())
    }
}
