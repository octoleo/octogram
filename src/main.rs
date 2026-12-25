//! One TDLib process per signed-in user, with an optional shared HTTP listener.
mod access;
mod api;
mod applications;
mod auth;
mod bot;
mod bridge;
mod catalog;
mod config;
mod error;
mod events;
mod managed;
mod media;
mod oidc;
mod read;
mod session;
mod sponsor;
mod storage;
mod td;
mod webhooks;
mod write;

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use error::{call, Error};
use serde_json::{json, Value};
use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::sync::broadcast;

#[async_trait::async_trait]
pub trait Telegram: Send + Sync {
    async fn request(&self, request: Value) -> Result<Value>;
    fn subscribe(&self) -> broadcast::Receiver<Value>;
    fn is_ready(&self) -> bool {
        true
    }
}

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Private account directory. Defaults to $XDG_STATE_HOME/octogram or ~/.local/state/octogram.
    #[arg(long, env = "OCTOGRAM_STATE_DIR", global = true)]
    state_dir: Option<PathBuf>,
    /// Select an isolated encrypted account, using a short local name.
    #[arg(long, env = "OCTOGRAM_ACCOUNT", global = true)]
    account: Option<String>,
    /// Run a local CLI operation on one registered account.
    #[arg(long, global = true, conflicts_with = "account")]
    managed_account: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the pinned TDLib signatures and reviewed policies as JSON.
    Capabilities,
    /// Save Telegram credentials, generate a private key and sign in interactively.
    Setup,
    /// Sign in again using the existing configuration.
    Login,
    /// Verify that TDLib loads and responds, without accessing any account.
    Doctor,
    /// Probe the local HTTP service without loading TDLib or opening account state.
    Healthcheck {
        #[arg(long, env = "OCTOGRAM_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
    },
    /// List the account's main and archived chat IDs as JSON. Stop the server first.
    Chats {
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10000))]
        limit: u32,
    },
    /// Manage scoped bearer tokens and OIDC grants without restarting the server.
    Token {
        #[command(subcommand)]
        command: access::TokenCommand,
    },
    /// Manage outbound chat notifications without opening Telegram.
    Webhook {
        #[command(subcommand)]
        command: webhooks::Command,
    },
    /// Obtain a short-lived bearer token via the provider's OAuth device flow.
    OidcLogin {
        #[arg(long, default_value = "messages:read")]
        scope: String,
    },
    /// Register and supervise accounts on a shared listener.
    Account {
        #[command(subcommand)]
        command: managed::Command,
    },
    /// Register applications and manage devices on the shared listener.
    Application {
        #[command(subcommand)]
        command: applications::Command,
    },
    #[command(hide = true)]
    PairWorker {
        device: String,
        #[arg(long)]
        qr: bool,
        #[arg(long)]
        logout: bool,
    },
    // Workers have only a private full-duplex channel inherited from the manager.
    #[command(hide = true)]
    Worker {
        name: String,
        generation: String,
        #[arg(long)]
        oidc_only: bool,
    },
    /// Run the HTTP service. Put a TLS reverse proxy in front of remote access.
    Serve {
        #[arg(long, env = "OCTOGRAM_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// Reject locally issued tokens, even if an unexpired grant exists.
        #[arg(long, env = "OCTOGRAM_OIDC_ONLY")]
        oidc_only: bool,
        /// Serve registered accounts in separate processes on this listener.
        #[arg(long, env = "OCTOGRAM_MANAGED")]
        managed: bool,
        /// Also route /v1/... to this managed account. No implicit default.
        #[arg(long, env = "OCTOGRAM_DEFAULT_ACCOUNT", requires = "managed")]
        default_account: Option<String>,
        #[command(flatten)]
        session: session::Import,
    },
}

fn main() -> Result<()> {
    // Replace the container shell's private umask and empty-setting handling.
    // SAFETY: startup is single threaded, before Tokio and native libraries.
    unsafe { libc::umask(0o077) };
    for key in [
        "TELEGRAM_API_ID",
        "TELEGRAM_API_HASH",
        "OCTOGRAM_DB_KEY",
        "OCTOGRAM_TDLIB",
        "OCTOGRAM_OIDC_ISSUER",
        "OCTOGRAM_OIDC_AUDIENCE",
        "OCTOGRAM_OIDC_CLIENT_ID",
        "OCTOGRAM_SESSION_FILE",
        "OCTOGRAM_SESSION_URL",
        "OCTOGRAM_SESSION_KEY_FILE",
        "OCTOGRAM_SESSION_PROFILE",
        "OCTOGRAM_MANAGED",
        "OCTOGRAM_DEFAULT_ACCOUNT",
    ] {
        if env::var_os(key).is_some_and(|s| s.is_empty()) {
            env::remove_var(key);
        }
    }
    let cli = Cli::parse();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if matches!(
        cli.command,
        Command::Worker { .. } | Command::PairWorker { .. }
    ) {
        // Avoid creating a full host-sized thread pool per account.
        builder.worker_threads(2);
    }
    let runtime = builder.enable_all().build()?;
    if let Command::Healthcheck { listen } = cli.command {
        return runtime.block_on(healthcheck(listen));
    }
    if matches!(
        cli.command,
        Command::Capabilities | Command::Doctor | Command::OidcLogin { .. }
    ) {
        return runtime.block_on(execute(cli.command, None));
    }
    let mut base = config::private_dir(cli.state_dir)?;
    let mut _lease = None;
    if let Some(name) = cli.managed_account.as_deref() {
        let profile = managed::Profile::existing(&base, name)?;
        ensure!(
            !applications::is_device(&base.join("managed").join(name)),
            "Use application commands for a paired device"
        );
        match cli.command {
            Command::Token { .. } | Command::Webhook { .. } => profile.verify_identity()?,
            Command::Setup | Command::Login | Command::Chats { .. } => {
                _lease = Some(profile.lease()?);
                ensure!(
                    !profile.enabled()?,
                    "Remove this account from service before opening Telegram locally"
                );
            }
            _ => anyhow::bail!("Use --managed-account with a local account operation"),
        }
        base = profile.state()?;
    }
    match cli.command {
        Command::Application { command } => {
            ensure!(
                cli.account.is_none(),
                "Applications require the managed state directory"
            );
            return applications::manage(&base, command);
        }
        Command::PairWorker { device, qr, logout } => {
            ensure!(cli.account.is_none(), "Unexpected profile selector");
            return runtime.block_on(applications::worker(&base, &device, qr, logout));
        }
        Command::Account { command } => {
            ensure!(
                cli.account.is_none(),
                "Use the account name after the subcommand"
            );
            return runtime.block_on(managed::manage(&base, command));
        }
        Command::Serve {
            managed: true,
            listen,
            oidc_only,
            default_account,
            ref session,
        } => {
            ensure!(
                cli.account.is_none() && !session.enabled(),
                "Use account add to register each session before serving in managed mode"
            );
            return runtime.block_on(managed::run(&base, listen, oidc_only, default_account));
        }
        Command::Worker {
            ref name,
            ref generation,
            ..
        } => {
            ensure!(cli.account.is_none(), "Unexpected profile selector");
            _lease = Some(managed::prepare_worker(&base, name, generation)?);
        }
        _ => {}
    }
    let mode = match &cli.command {
        Command::Setup | Command::Login => storage::OpenMode::Interactive,
        Command::Serve { session, .. } if session.enabled() => storage::OpenMode::Import,
        _ => storage::OpenMode::Existing,
    };
    let state = storage::Storage::open(base, cli.account.as_deref(), mode)?;
    let signed_in = matches!(cli.command, Command::Setup | Command::Login);
    let result = runtime.block_on(execute(cli.command, Some(&state)));
    // Drop connections and join blocking SQLite work before unmount or purge.
    drop(runtime);
    state.finish()?;
    if signed_in && result.is_ok() {
        if let Some(name) = cli.managed_account {
            println!("Signed in. Run 'octogram account add {name}' to resume service.");
        } else {
            println!("Signed in. Run 'octogram chats' to find chat IDs, then 'octogram serve'.");
        }
    }
    result
}

async fn healthcheck(listen: SocketAddr) -> Result<()> {
    let host = if listen.is_ipv4() {
        "127.0.0.1"
    } else {
        "[::1]"
    };
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(3))
        .build()?
        .get(format!("http://{host}:{}/healthz", listen.port()))
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::OK
            && response.json::<Value>().await?["status"] == "ready",
        "OctoGram is not ready"
    );
    Ok(())
}

async fn execute(command: Command, state: Option<&storage::Storage>) -> Result<()> {
    let issuer = env::var("OCTOGRAM_OIDC_ISSUER").ok();
    let audience = env::var("OCTOGRAM_OIDC_AUDIENCE").ok();
    let mut provider = None;
    match &command {
        Command::Capabilities => return catalog::print(),
        Command::Doctor => {
            println!("TDLib {} ready", td::doctor().await?);
            return Ok(());
        }
        Command::OidcLogin { scope } => {
            return oidc::login(
                &issuer.context("Set OCTOGRAM_OIDC_ISSUER")?,
                &audience.context("Set OCTOGRAM_OIDC_AUDIENCE")?,
                &env::var("OCTOGRAM_OIDC_CLIENT_ID").context("Set OCTOGRAM_OIDC_CLIENT_ID")?,
                &scope.replace(',', " "),
            )
            .await;
        }
        Command::Serve { oidc_only, .. } | Command::Worker { oidc_only, .. }
            if *oidc_only || issuer.is_some() || audience.is_some() =>
        {
            provider = Some(
                oidc::Oidc::discover(
                    &issuer.context("Set OCTOGRAM_OIDC_ISSUER")?,
                    &audience.context("Set OCTOGRAM_OIDC_AUDIENCE")?,
                )
                .await?,
            );
        }
        _ => {}
    }

    let state = state.context("Missing account state")?;
    if let Command::Serve { session, .. } = &command {
        session.install(state).await?;
    }
    let root = state.account_root()?;
    if let Command::Token { command } = command {
        return access::manage(&root, command);
    }
    if let Command::Webhook { command } = command {
        return webhooks::manage(&root, command);
    }
    let interactive = matches!(command, Command::Setup | Command::Login);
    ensure!(
        interactive || !state.signed_out()?,
        "Telegram signed out. Run octogram setup to authorize this profile again."
    );
    let credentials = match &command {
        Command::Worker { .. } => applications::worker_credentials(&root)?,
        _ => None,
    };
    let credentials = match credentials {
        Some(c) => c,
        None => config::credentials(&root, matches!(command, Command::Setup))?,
    };
    let td =
        Arc::new(td::Td::connect(&root, credentials, interactive, state.revoke.clone()).await?);
    let result = tokio::select! {
        biased;
        _=td.lost_authorization()=> Err(anyhow::anyhow!("Telegram authorization lost")),
        result=run_connected(td.clone(), root, command, provider)=>result,
    };
    td.close().await;
    result
}

async fn run_connected(
    td: Arc<td::Td>,
    root: PathBuf,
    cmd: Command,
    provider: Option<oidc::Oidc>,
) -> Result<()> {
    config::pin_account(&root, td.verified_user().await?)?;
    match cmd {
        Command::Setup | Command::Login => {}
        Command::Chats { limit } => list_chats(td.as_ref(), limit).await?,
        Command::Serve { oidc_only, .. } | Command::Worker { oidc_only, .. } => {
            // TDLib can satisfy getMe from disk. Before opening the listener or
            // draining old jobs, wait for an authenticated server round trip
            // through TDLib. Only its logout update authorizes erasure.
            td.confirm_session().await?;
            let store = access::Store::open(&root)?;
            let app = api::App::configured(td.clone(), store, provider, oidc_only, root.clone())?;
            let hooks = webhooks::Monitor::start(&root, td.clone()).await?;
            let service = async {
                if let Command::Serve { listen, .. } = cmd {
                    serve(td, api::router(app), listen).await
                } else {
                    managed::serve_worker(td, api::router(app)).await
                }
            };
            tokio::select! {
                result = service => result?,
                result = hooks.run() => result?,
            }
        }
        _ => unreachable!("only Telegram commands start TDLib"),
    }
    Ok(())
}

async fn serve(td: Arc<td::Td>, app: axum::Router, listen: SocketAddr) -> Result<()> {
    use tokio::{
        signal::unix::{signal, SignalKind},
        time::{sleep, Duration},
    };
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("OctoGram listening on {}", listener.local_addr()?);
    let mut term = signal(SignalKind::terminate())?;
    let monitor = td.clone();
    let (stopping, draining) = tokio::sync::oneshot::channel();
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
            _ = async {
                while monitor.is_ready() {
                    sleep(Duration::from_secs(1)).await;
                }
            } => {},
        }
        let _ = stopping.send(());
    };
    // Allow short operations to finish without letting an open SSE stream
    // postpone the native database flush indefinitely.
    tokio::select! {
        result = axum::serve(listener,app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(shutdown) => result?,
        _ = async {
            let _ = draining.await;
            sleep(Duration::from_secs(10)).await;
        } => {}
    }
    ensure!(
        td.is_ready(),
        "Telegram session closed. Run octogram login."
    );
    Ok(())
}

async fn list_chats(t: &dyn Telegram, limit: u32) -> Result<()> {
    let mut all = Vec::new();
    for list in ["chatListMain", "chatListArchive"] {
        let reply = call(
            t,
            json!({"@type":"getChats","chat_list":{"@type":list},"limit":limit}),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Could not load Telegram chat list"))?;
        for id in reply["chat_ids"]
            .as_array()
            .context("Missing chat list")?
            .iter()
            .filter_map(Value::as_i64)
        {
            if !access::valid_chat(id) {
                continue;
            }
            let mut chat = read::chat(t, id)
                .await
                .map_err(|_| anyhow::anyhow!("Could not read chat {id}"))?;
            chat["archived"] = json!(list == "chatListArchive");
            all.push(chat);
        }
    }
    println!("{}", serde_json::to_string_pretty(&all)?);
    Ok(())
}
