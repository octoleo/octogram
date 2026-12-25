//! Private child protocol. Only the manager handles HTTP or issues grants.
//! The TDLib session stays in a fresh directory until the manager commits it.
use super::{login_field, login_request, parameters, Td, CLOSED, DEADLINE, READY};
use crate::config::{self, Credentials};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, io, os::fd::AsFd, path::Path, sync::atomic::Ordering, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::unix::pipe::{Receiver, Sender},
    time::{sleep, timeout},
};

const LIFETIME: Duration = Duration::from_secs(600);
const MAX_LINE: usize = 8192;
const MAX_FAILURES: u8 = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    state: String,
    value: Option<String>,
}

async fn receive(input: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Result<Answer> {
    // read_until preserves a partial line if a QR refresh wins the select.
    input
        .take((MAX_LINE - line.len()) as u64)
        .read_until(b'\n', line)
        .await?;
    ensure!(line.last() == Some(&b'\n'), "Pairing cancelled");
    let answer =
        serde_json::from_slice(line).map_err(|_| anyhow::anyhow!("Invalid pairing input"))?;
    line.clear();
    Ok(answer)
}

async fn publish(output: &mut Sender, state: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(state)?;
    line.push(b'\n');
    output.write_all(&line).await?;
    output.flush().await?;
    Ok(())
}

/// Never forward TDLib state wholesale. It may contain a phone number, a
/// password hint, a recovery email, or other account-specific information.
fn challenge(state: &Value) -> Result<Value> {
    let kind = state["@type"].as_str().context("Missing login state")?;
    if kind == "authorizationStateWaitOtherDeviceConfirmation" {
        let link = state["link"].as_str().context("Missing Telegram QR URL")?;
        let token = link
            .strip_prefix("tg://login?token=")
            .context("Unexpected Telegram QR URL")?;
        let raw = token.trim_end_matches('=');
        ensure!(
            !raw.is_empty()
                && token.len() <= 1024
                && token.len() - raw.len() <= 2
                && raw
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "Invalid Telegram QR token"
        );
        return Ok(json!({"state":"qr","qr_url":link}));
    }
    let (field, _) = login_field(kind)?;
    let mut public = json!({"state":field});
    let info = &state["code_info"];
    let delivery = &info["type"];
    if field == "code" {
        public["delivery"] = json!(match delivery["@type"].as_str() {
            Some("authenticationCodeTypeTelegramMessage") => "telegram",
            Some(
                "authenticationCodeTypeSms"
                | "authenticationCodeTypeSmsWord"
                | "authenticationCodeTypeSmsPhrase",
            ) => "sms",
            Some("authenticationCodeTypeCall" | "authenticationCodeTypeMissedCall") => "call",
            _ => "other",
        });
    }
    let length = match field {
        "code" => &delivery["length"],
        "email_code" => &info["length"],
        _ => &Value::Null,
    };
    if let Some(n @ 1..=256) = length.as_u64() {
        public["length"] = json!(n);
    }
    Ok(public)
}

impl Td {
    async fn pair_session(
        &self,
        root: &Path,
        params: Value,
        qr: bool,
        mut input: BufReader<Receiver>,
        mut output: Sender,
    ) -> Result<()> {
        let mut auth = self.dispatch.auth.subscribe();
        let mut params = Some(params);
        let mut prompt = Value::Null;
        let mut failures = 0;
        let mut line = Vec::new();
        let mut requested_qr = false;
        self.native
            .send(&json!({"@type":"getOption","name":"version"}))?;
        loop {
            let request = tokio::select! {
                biased;
                changed = auth.changed() => {
                    changed?;
                    let state = auth.borrow_and_update().clone();
                    prompt = Value::Null;
                    match state["@type"].as_str().unwrap_or_default() {
                        "authorizationStateWaitTdlibParameters" => params.take().context("TDLib restarted")?,
                        "authorizationStateWaitPhoneNumber" if qr => {
                            ensure!(!requested_qr, "Telegram QR login interrupted");
                            requested_qr = true;
                            json!({"@type":"requestQrCodeAuthentication","other_user_ids":[]})
                        }
                        READY => {
                            config::pin_account(root, self.verified_user().await?)?;
                            tokio::select! {
                                result = self.confirm_session() => result?,
                                _ = receive(&mut input, &mut line) => bail!("Pairing cancelled"),
                            }
                            publish(&mut output, &json!({"state":"ready"})).await?;
                            return tokio::select! {
                                _ = auth.changed() => bail!("Telegram session changed"),
                                answer = receive(&mut input, &mut line) => {
                                    let answer = answer?;
                                    ensure!(answer.state == "commit" && answer.value.is_none() && self.is_ready(), "Pairing cancelled");
                                    Ok(())
                                }
                            };
                        }
                        _ => {
                            let challenge = challenge(&state)?;
                            publish(&mut output, &challenge).await?;
                            if challenge["state"] != "qr" {
                                prompt = challenge;
                            }
                            continue;
                        }
                    }
                }
                answer = receive(&mut input, &mut line) => {
                    let answer = answer?;
                    ensure!(prompt["state"] == answer.state, "Unexpected pairing input");
                    login_request(&answer.state, answer.value.context("Missing pairing input")?)?
                }
                _ = sleep(DEADLINE), if prompt.is_null() => bail!("Telegram authorization timed out"),
            };
            let reply = self.call(request).await?;
            if reply["@type"] == "ok" {
                prompt = Value::Null;
                continue;
            }
            // No automatic retries, including for flood limits or transient
            // service errors. Only a human can correct an invalid answer.
            failures += 1;
            ensure!(
                !prompt.is_null()
                    && failures < MAX_FAILURES
                    && reply["@type"] == "error"
                    && matches!(reply["code"].as_i64(), Some(400 | 401)),
                "Telegram authorization failed"
            );
            prompt["error"] = json!("invalid_answer");
            publish(&mut output, &prompt).await?;
        }
    }

    async fn log_out(&self) -> Result<()> {
        let mut auth = self.dispatch.auth.subscribe();
        // TDLib can enter LoggingOut before replying, which cancels all
        // pending requests. Wait for Closed to confirm completion.
        self.native.send(&json!({"@type":"logOut"}))?;
        timeout(
            Duration::from_secs(30),
            auth.wait_for(|s| s["@type"] == CLOSED),
        )
        .await
        .context("Telegram logout timed out")??;
        Ok(())
    }

    fn logged_out(&self) -> bool {
        self.dispatch.logged_out.load(Ordering::Acquire)
    }

    fn closed(&self) -> bool {
        self.dispatch.auth.borrow()["@type"] == CLOSED
    }
}

// The manager retries revocation for a retired profile while its pin exists.
// Never retire it on an offline, timed-out or otherwise uncertain result.
fn retire_pin(root: &Path) -> Result<()> {
    let pin = root.join("account");
    if pin.try_exists()? {
        fs::remove_file(pin)?;
        fs::File::open(root)?.sync_all()?;
    }
    Ok(())
}

pub async fn pair(root: &Path, credentials: Credentials, qr: bool) -> Result<()> {
    ensure!(
        !root.join("account").try_exists()? && !root.join("db").try_exists()?,
        "Pairing requires a new account directory"
    );
    // Async pipes let cancellation, QR replacement and expiry interrupt a
    // pending read without leaving a blocking stdin task at runtime shutdown.
    let input = Receiver::from_owned_fd(io::stdin().as_fd().try_clone_to_owned()?)?;
    let output = Sender::from_owned_fd(io::stdout().as_fd().try_clone_to_owned()?)?;
    let params = parameters(root, credentials)?;
    let td = Td::open()?;
    let result = timeout(
        LIFETIME,
        td.pair_session(root, params, qr, BufReader::new(input), output),
    )
    .await
    .context("Pairing expired")
    .and_then(|outcome| outcome);
    let revoked = if result.is_err() && td.is_ready() {
        // A scanned QR can already have created a Telegram session before
        // consent, an input failure, or the manager going away.
        td.log_out().await.is_ok()
    } else {
        td.logged_out()
    };
    td.close().await;
    if revoked && td.closed() {
        retire_pin(root)?;
    }
    result?;
    ensure!(!td.logged_out() && td.closed(), "Unclean Telegram shutdown");
    Ok(())
}

/// Revoke the Telegram session only for the verified profile selected by the manager.
pub async fn logout(root: &Path, credentials: Credentials) -> Result<()> {
    let id = config::account_id(root)?;
    let params = parameters(root, credentials)?;
    let td = Td::open()?;
    let verified = async {
        td.login(td.dispatch.auth.subscribe(), params, false)
            .await?;
        ensure!(td.verified_user().await? == id, "Telegram account mismatch");
        td.confirm_session().await
    }
    .await;
    let result = match verified {
        Ok(()) => td.log_out().await,
        // A remote logout can arrive before getMe completes. A previous
        // attempt can also finish logout but exit before retiring the pin.
        Err(_)
            if td.logged_out()
                || td.dispatch.auth.borrow()["@type"] == "authorizationStateWaitPhoneNumber" =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    };
    td.close().await;
    result?;
    ensure!(td.closed(), "Unclean Telegram shutdown");
    retire_pin(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_disclose_only_the_expected_input() -> Result<()> {
        let code = challenge(&json!({
            "@type":"authorizationStateWaitCode",
            "code_info":{"phone_number":"private", "type":{
                "@type":"authenticationCodeTypeTelegramMessage","length":5
            }}
        }))?;
        assert_eq!(
            code,
            json!({"state":"code","delivery":"telegram","length":5})
        );
        let email = challenge(&json!({
            "@type":"authorizationStateWaitEmailCode",
            "code_info":{"email_address_pattern":"private","length":6}
        }))?;
        assert_eq!(email, json!({"state":"email_code","length":6}));
        let password = challenge(&json!({
            "@type":"authorizationStateWaitPassword",
            "password_hint":"private","recovery_email_address_pattern":"private"
        }))?;
        assert_eq!(password, json!({"state":"password"}));
        for state in [
            "authorizationStateWaitRegistration",
            "authorizationStateWaitPremiumPurchase",
            "authorizationStateClosed",
            "unknown",
        ] {
            assert!(challenge(&json!({"@type":state})).is_err());
        }
        Ok(())
    }

    #[test]
    fn qr_links_must_be_telegram_login_tokens() -> Result<()> {
        let link = |s: &str| {
            challenge(&json!({
                "@type":"authorizationStateWaitOtherDeviceConfirmation","link":s
            }))
        };
        let valid = "tg://login?token=Ab_9-c==";
        assert_eq!(link(valid)?, json!({"state":"qr","qr_url":valid}));
        for invalid in [
            "https://example.org",
            "tg://login?token=",
            "tg://login?token=xyz&next=other",
            "tg://login?token=xyz\n",
        ] {
            assert!(link(invalid).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn pipe_input_is_bounded_and_never_echoed() -> Result<()> {
        let mut line = Vec::new();
        let mut valid =
            &b"{\"state\":\"password\",\"value\":\"  pass  \"}\n{\"state\":\"commit\"}\n"[..];
        let answer = receive(&mut valid, &mut line).await?;
        let request = login_request(&answer.state, answer.value.unwrap())?;
        assert_eq!(
            request,
            json!({"@type":"checkAuthenticationPassword","password":"  pass  "})
        );
        let commit = receive(&mut valid, &mut line).await?;
        assert_eq!(commit.state, "commit");
        assert!(commit.value.is_none());
        for invalid in [
            String::new(),
            "{\"state\":\"commit\"}".to_owned(),
            "{\"state\":\"commit\",\"private\":true}\n".to_owned(),
            format!("{}\n", "x".repeat(MAX_LINE)),
        ] {
            let err = receive(&mut invalid.as_bytes(), &mut Vec::new())
                .await
                .err()
                .unwrap();
            assert!(!format!("{err:#}").contains("private"));
        }
        Ok(())
    }
}
