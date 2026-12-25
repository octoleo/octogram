//! One TDLib client per process. Only the receiver thread calls td_receive.
//! No Telegram credentials or raw protocol errors are written to the log.
mod pairing;
pub use pairing::{logout, pair};

use anyhow::{bail, ensure, Context, Result};
use libloading::Library;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    ffi::{c_char, c_int, CStr, CString},
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, oneshot, watch},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(60);
const MAX_PENDING: usize = 128;
const READY: &str = "authorizationStateReady";
const CLOSED: &str = "authorizationStateClosed";

// The modern TDLib JSON ABI has a process-wide receive queue. Keep the
// library loaded for the process lifetime (including its native workers).
static LIBRARY: OnceLock<Library> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
struct ReceiverSlot;

impl ReceiverSlot {
    fn acquire() -> Result<Self> {
        ensure!(
            !ACTIVE.swap(true, Ordering::AcqRel),
            "TDLib is already running"
        );
        Ok(Self)
    }
}

impl Drop for ReceiverSlot {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

struct Native {
    id: c_int,
    send: unsafe extern "C" fn(c_int, *const c_char),
    receive: unsafe extern "C" fn(f64) -> *const c_char,
}

fn library_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("OCTOGRAM_TDLIB") {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute(),
            "OCTOGRAM_TDLIB must be an absolute path"
        );
        return Ok(path);
    }
    let executable = env::current_exe()?;
    let bin = executable
        .parent()
        .context("missing executable directory")?;
    ensure!(bin.is_absolute(), "expected an absolute executable path");
    // Only the installed bin/ layout should look outside the executable's
    // own directory. An unpacked archive may live under a shared parent.
    if bin.ends_with("bin") {
        let installed = bin.join("../lib/octogram/libtdjson.so");
        if installed.is_file() {
            return Ok(installed);
        }
    }
    let bundled = bin.join("lib/libtdjson.so");
    if bundled.is_file() {
        return Ok(bundled);
    }
    Ok("libtdjson.so".into())
}

impl Native {
    fn open(_slot: &ReceiverSlot) -> Result<Self> {
        type Create = unsafe extern "C" fn() -> c_int;
        type Execute = unsafe extern "C" fn(*const c_char) -> *const c_char;

        // SAFETY: the operator supplies a trusted libtdjson with the ABI
        // defined in td/telegram/td_json_client.h. ReceiverSlot ensures
        // td_execute cannot invalidate data currently used by td_receive.
        unsafe {
            if LIBRARY.get().is_none() {
                let lib = Library::new(library_path()?).context("cannot load libtdjson")?;
                let _ = LIBRARY.set(lib);
            }
            let lib = LIBRARY.get().context("TDLib unavailable")?;
            let create = lib.get::<Create>(b"td_create_client_id\0")?;
            let execute = lib.get::<Execute>(b"td_execute\0")?;
            let send = *lib.get(b"td_send\0")?;
            let receive = *lib.get(b"td_receive\0")?;
            for setting in [
                r#"{"@type":"setLogVerbosityLevel","new_verbosity_level":0}"#,
                r#"{"@type":"setLogStream","log_stream":{"@type":"logStreamEmpty"}}"#,
            ] {
                let quiet = CString::new(setting)?;
                let reply = execute(quiet.as_ptr());
                ensure!(
                    !reply.is_null()
                        && serde_json::from_slice::<Value>(CStr::from_ptr(reply).to_bytes())?
                            ["@type"]
                            == "ok",
                    "could not disable TDLib logging"
                );
            }
            Ok(Self {
                id: create(),
                send,
                receive,
            })
        }
    }

    fn send(&self, request: &Value) -> Result<()> {
        let data = CString::new(serde_json::to_vec(request)?)?;
        // SAFETY: td_send accepts calls from any thread, copying the
        // NUL-terminated request before returning.
        unsafe { (self.send)(self.id, data.as_ptr()) };
        Ok(())
    }

    fn run(&self, dispatch: &Dispatch, slot: ReceiverSlot) {
        loop {
            // SAFETY: this thread owns the only receive slot and parses
            // each borrowed result before making another TDLib call.
            let result = unsafe { (self.receive)(1.0) };
            if result.is_null() {
                continue;
            }
            let bytes = unsafe { CStr::from_ptr(result) }.to_bytes();
            if let Ok(event) = serde_json::from_slice::<Value>(bytes) {
                if event["@client_id"].as_i64() == Some(i64::from(self.id)) && dispatch.route(event)
                {
                    break;
                }
            }
        }
        drop(slot);
        dispatch.auth.send_replace(json!({"@type":CLOSED}));
    }
}

struct Dispatch {
    logout: OnceLock<Arc<crate::storage::Revocation>>,
    // A watch receiver can miss LoggingOut when Closed follows immediately.
    logged_out: AtomicBool,
    // Keep the latest state, including replacement QR links. A state can
    // arrive before the reply to the request that triggered it.
    auth: watch::Sender<Value>,
    updates: broadcast::Sender<Value>,
    closing: AtomicBool,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
}

impl Dispatch {
    fn new() -> Self {
        Self {
            logout: OnceLock::new(),
            logged_out: AtomicBool::new(false),
            auth: watch::channel(Value::Null).0,
            updates: broadcast::channel(256).0,
            closing: AtomicBool::new(false),
            next: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self) -> Result<(Ticket<'_>, oneshot::Receiver<Value>)> {
        let mut pending = self.pending.lock().unwrap();
        ensure!(!self.closing.load(Ordering::Acquire), "TDLib is closing");
        ensure!(
            pending.len() < MAX_PENDING,
            "too many pending Telegram requests"
        );
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        pending.insert(id, sender);
        Ok((Ticket { dispatch: self, id }, receiver))
    }

    /// Return true on the final update, after all earlier responses.
    fn route(&self, mut event: Value) -> bool {
        if let Some(extra) = event.get("@extra") {
            if let Some(id) = extra.as_u64() {
                if let Some(sender) = self.pending.lock().unwrap().remove(&id) {
                    if let Some(fields) = event.as_object_mut() {
                        fields.remove("@extra");
                        fields.remove("@client_id");
                    }
                    let _ = sender.send(event);
                }
            }
            // Includes late replies. They must never become updates.
            return false;
        }

        let kind = event["@type"].as_str().unwrap_or_default();
        if !kind.starts_with("update") {
            return false;
        }
        let mut closed = false;
        if kind == "updateAuthorizationState" {
            let state = event["authorization_state"]["@type"]
                .as_str()
                .unwrap_or_default();
            closed = state == CLOSED;
            if state == "authorizationStateLoggingOut" {
                self.logged_out.store(true, Ordering::Release);
                self.closing.store(true, Ordering::Release);
                if let Some(logout) = self.logout.get() {
                    logout.record();
                }
            }
            if matches!(
                state,
                "authorizationStateLoggingOut" | "authorizationStateClosing" | CLOSED
            ) {
                self.closing.store(true, Ordering::Release);
                self.pending.lock().unwrap().clear();
            }
            // Publish Closed only after releasing the global receive slot.
            if !closed {
                self.auth.send_replace(event["authorization_state"].clone());
            }
        }
        let _ = self.updates.send(event);
        closed
    }
}

// Remove the waiter on timeout, transport failure or HTTP cancellation.
// Responses are matched by monotonically increasing ID, never by FIFO.
struct Ticket<'a> {
    dispatch: &'a Dispatch,
    id: u64,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.dispatch.pending.lock().unwrap().remove(&self.id);
    }
}

pub struct Td {
    native: Arc<Native>,
    dispatch: Arc<Dispatch>,
}

/// Exercise the native ABI and clean shutdown without initializing a
/// database, connecting a Telegram account or requiring credentials.
pub async fn doctor() -> Result<String> {
    let td = Td::open()?;
    let reply = td.call(json!({"@type":"getOption","name":"version"})).await;
    td.close().await;
    ensure!(
        td.dispatch.auth.borrow()["@type"] == CLOSED,
        "TDLib did not shut down cleanly"
    );
    let reply = reply?;
    ensure!(
        reply["@type"] == "optionValueString",
        "TDLib version request failed"
    );
    let version = reply["value"].as_str().context("missing TDLib version")?;
    ensure!(!version.is_empty(), "empty TDLib version");
    Ok(version.to_owned())
}

impl Td {
    fn open() -> Result<Self> {
        let slot = ReceiverSlot::acquire()?;
        let native = Arc::new(Native::open(&slot)?);
        let dispatch = Arc::new(Dispatch::new());
        let td = Self {
            native: native.clone(),
            dispatch: dispatch.clone(),
        };
        std::thread::Builder::new()
            .name("tdlib-receive".into())
            .spawn(move || native.run(&dispatch, slot))?;
        Ok(td)
    }

    pub async fn connect(
        dir: &Path,
        credentials: crate::config::Credentials,
        interactive: bool,
        logout: Arc<crate::storage::Revocation>,
    ) -> Result<Self> {
        let parameters = parameters(dir, credentials)?;
        let td = Self::open()?;
        let _ = td.dispatch.logout.set(logout);
        let states = td.dispatch.auth.subscribe();
        if let Err(error) = td.login(states, parameters, interactive).await {
            td.close().await;
            return Err(error);
        }
        Ok(td)
    }

    async fn login(
        &self,
        mut states: watch::Receiver<Value>,
        parameters: Value,
        interactive: bool,
    ) -> Result<()> {
        // TDLib only starts emitting updates after its first request.
        self.native
            .send(&json!({"@type":"getOption","name":"version"}))?;
        let mut parameters = Some(parameters);
        loop {
            timeout(DEADLINE, states.changed())
                .await
                .context("Telegram authorization timed out")??;
            let state = states.borrow_and_update().clone();
            let state = state["@type"].as_str().unwrap_or_default();
            let request = match state {
                READY => return Ok(()),
                "authorizationStateWaitTdlibParameters" => parameters
                    .take()
                    .context("TDLib initialization restarted")?,
                CLOSED | "authorizationStateClosing" | "authorizationStateLoggingOut" => {
                    bail!("Telegram session closed")
                }
                _ if !interactive => {
                    bail!("Telegram login required. Run the interactive login command first")
                }
                _ => prompt(state).await?,
            };
            let reply = self.call(request).await?;
            if reply["@type"] != "ok" {
                // Native errors may contain phone numbers or key material.
                let code = reply["code"].as_i64().unwrap_or_default();
                if state == "authorizationStateWaitTdlibParameters" {
                    bail!("TDLib initialization failed (code {code}). Check database key, directory lock and API credentials");
                }
                bail!("Telegram login failed (code {code}). Check the supplied credentials and try again");
            }
        }
    }

    async fn call(&self, mut request: Value) -> Result<Value> {
        let (ticket, response) = self.dispatch.register()?;
        let deadline = if request["@type"] == "downloadFile" {
            Duration::from_secs(300)
        } else {
            DEADLINE
        };
        let fields = request.as_object_mut().context("invalid TDLib request")?;
        fields.insert("@extra".to_owned(), Value::from(ticket.id));
        self.native.send(&request)?;
        timeout(deadline, response)
            .await
            .context("Telegram request timed out")?
            .context("Telegram session closed")
    }

    pub fn is_ready(&self) -> bool {
        !self.dispatch.closing.load(Ordering::Acquire)
            && self.dispatch.auth.borrow()["@type"] == READY
    }

    pub async fn verified_user(&self) -> Result<i64> {
        let me = crate::error::call(self, json!({"@type":"getMe"}))
            .await
            .map_err(|_| anyhow::anyhow!("Could not verify Telegram account"))?;
        ensure!(
            me["type"]["@type"] == "userTypeRegular",
            "A regular Telegram user account is required"
        );
        me["id"].as_i64().context("Missing Telegram user ID")
    }

    pub async fn confirm_session(&self) -> Result<()> {
        let reply = self.call(json!({"@type":"getActiveSessions"})).await?;
        ensure!(
            self.is_ready()
                && reply["@type"] == "sessions"
                && reply["sessions"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|session| session["is_current"] == true)),
            "TDLib could not confirm the current session. API and deliveries remain stopped"
        );
        Ok(())
    }

    pub async fn lost_authorization(&self) {
        let mut auth = self.dispatch.auth.subscribe();
        let _ = auth
            .wait_for(|_| {
                self.dispatch
                    .logout
                    .get()
                    .is_some_and(|logout| logout.lost())
            })
            .await;
    }

    fn begin_close(&self) {
        if !self.dispatch.closing.swap(true, Ordering::AcqRel) {
            // close flushes the encrypted database. logOut would destroy it.
            let _ = self.native.send(&json!({"@type":"close"}));
        }
    }

    pub async fn close(&self) {
        let mut states = self.dispatch.auth.subscribe();
        self.begin_close();
        if timeout(
            Duration::from_secs(30),
            states.wait_for(|s| s["@type"] == CLOSED),
        )
        .await
        .is_err()
        {
            eprintln!("Timed out waiting for TDLib to close the session database");
        }
    }
}

impl Drop for Td {
    fn drop(&mut self) {
        self.begin_close();
    }
}

#[async_trait::async_trait]
impl crate::Telegram for Td {
    async fn request(&self, request: Value) -> Result<Value> {
        ensure!(self.is_ready(), "Telegram login required");
        self.call(request).await
    }

    fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.dispatch.updates.subscribe()
    }

    fn is_ready(&self) -> bool {
        Td::is_ready(self)
    }
}

fn parameters(dir: &Path, credentials: crate::config::Credentials) -> Result<Value> {
    let crate::config::Credentials { api_id, hash, key } = credentials;
    for path in [dir.to_owned(), dir.join("db"), dir.join("files")] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
            "TDLib state requires private directories (0700), without symlinks"
        );
    }
    let root = dir.canonicalize()?;
    ensure!(root.to_str().is_some(), "TDLib requires a UTF-8 state path");
    Ok(json!({
        "@type": "setTdlibParameters",
        "use_test_dc": false,
        "database_directory": root.join("db"),
        "files_directory": root.join("files"),
        "database_encryption_key": key,
        "use_file_database": true,
        "use_chat_info_database": true,
        "use_message_database": true,
        "use_secret_chats": false,
        "api_id": api_id,
        "api_hash": hash,
        "system_language_code": "en",
        "device_model": "OctoGram",
        "system_version": env::consts::OS,
        "application_version": env!("CARGO_PKG_VERSION")
    }))
}

fn login_field(state: &str) -> Result<(&'static str, &'static str)> {
    Ok(match state {
        "authorizationStateWaitPhoneNumber" => {
            ("phone", "Phone number including country code (hidden): ")
        }
        "authorizationStateWaitCode" => ("code", "Telegram login code (hidden): "),
        "authorizationStateWaitPassword" => (
            "password",
            "Telegram two-step verification password (hidden): ",
        ),
        "authorizationStateWaitEmailAddress" => {
            ("email_address", "Telegram email address (hidden): ")
        }
        "authorizationStateWaitEmailCode" => ("email_code", "Email verification code (hidden): "),
        "authorizationStateWaitRegistration" => bail!("An existing Telegram account is required"),
        "authorizationStateWaitPremiumPurchase" => {
            bail!("Telegram requires an in-app purchase for this login")
        }
        _ => bail!("This Telegram authorization method is unsupported"),
    })
}

async fn prompt(state: &str) -> Result<Value> {
    let (field, label) = login_field(state)?;
    let input = tokio::task::spawn_blocking(move || rpassword::prompt_password(label)).await??;
    login_request(field, input)
}

fn login_request(field: &str, input: String) -> Result<Value> {
    ensure!(!input.is_empty(), "login cancelled");
    Ok(match field {
        "phone" => {
            json!({"@type":"setAuthenticationPhoneNumber","phone_number":input,"settings":null})
        }
        "code" => json!({"@type":"checkAuthenticationCode","code":input}),
        "password" => {
            json!({"@type":"checkAuthenticationPassword","password":input})
        }
        "email_address" => {
            json!({"@type":"setAuthenticationEmailAddress","email_address":input})
        }
        "email_code" => {
            json!({"@type":"checkAuthenticationEmailCode","code":{"@type":"emailAddressAuthenticationCode","code":input}})
        }
        _ => bail!("Unexpected login field"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // No credentials or Telegram network access required.
    #[tokio::test]
    #[ignore = "requires a native libtdjson"]
    async fn native_tdlib() -> Result<()> {
        let version = doctor().await?;
        assert_eq!(version, doctor().await?);
        if let Ok(expected) = env::var("OCTOGRAM_EXPECT_TDLIB_VERSION") {
            assert_eq!(version, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn replies_are_correlated_and_never_broadcast() {
        let d = Dispatch::new();
        let mut updates = d.updates.subscribe();
        let (first, a) = d.register().unwrap();
        let (second, b) = d.register().unwrap();
        let (expired, _) = d.register().unwrap();
        let old_id = expired.id;
        drop(expired);
        assert_eq!(d.pending.lock().unwrap().len(), 2);
        d.route(json!({"@type":"error","code":429,"message":"retry","@extra":second.id}));
        d.route(json!({"@type":"updateNewMessage","message":{"id":7}}));
        d.route(json!({"@type":"ok","@extra":old_id}));
        d.route(json!({"@type":"ok","@extra":first.id}));
        assert_eq!(a.await.unwrap(), json!({"@type":"ok"}));
        assert_eq!(
            b.await.unwrap(),
            json!({"@type":"error","code":429,"message":"retry"})
        );
        assert_eq!(updates.try_recv().unwrap()["message"]["id"], 7);
        assert!(updates.try_recv().is_err());
        assert!(d.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn bounded_pending_and_logout_cancel_waiters() {
        let d = Dispatch::new();
        let mut pending: Vec<_> = (0..MAX_PENDING).map(|_| d.register().unwrap()).collect();
        assert!(d.register().is_err());
        pending.pop();
        assert!(d.register().is_ok());
        d.route(json!({"@type":"updateAuthorizationState","authorization_state":{"@type":READY}}));
        assert_eq!(d.auth.borrow()["@type"], READY);
        assert!(!d.logged_out.load(Ordering::Acquire));
        d.route(json!({"@type":"updateAuthorizationState","authorization_state":{"@type":"authorizationStateLoggingOut"}}));
        assert_ne!(d.auth.borrow()["@type"], READY);
        assert!(d.register().is_err());
        assert!(d.pending.lock().unwrap().is_empty());
        assert!(matches!(
            pending[0].1.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(d.route(
            json!({"@type":"updateAuthorizationState","authorization_state":{"@type":CLOSED}})
        ));
        assert!(d.logged_out.load(Ordering::Acquire));
    }
}
