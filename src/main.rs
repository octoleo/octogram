//! OctoGram serves exactly one signed-in Telegram user per process.
mod access;
mod api;
mod auth;
mod config;
mod error;
mod events;
mod media;
mod oidc;
mod read;
mod sponsor;
mod td;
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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save Telegram credentials, generate a private key and sign in interactively.
    Setup,
    /// Sign in again using the existing configuration.
    Login,
    /// Verify that TDLib loads and responds, without accessing any account.
    Doctor,
    /// List the account's main and archived chat IDs as JSON. Stop the server first.
    Chats {
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u32).range(1..=10000))]
        limit: u32,
    },
    /// Manage scoped bearer tokens and OIDC grants without restarting the server.
    Token {
        #[command(subcommand)]
        command: access::TokenCommand,
    },
    /// Obtain a short-lived bearer token via the provider's OAuth device flow.
    OidcLogin {
        #[arg(long, default_value = "messages:read")]
        scope: String,
    },
    /// Run the HTTP service. Put a TLS reverse proxy in front of remote access.
    Serve {
        #[arg(long, env = "OCTOGRAM_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// Reject locally issued tokens, even if an unexpired grant exists.
        #[arg(long, env = "OCTOGRAM_OIDC_ONLY")]
        oidc_only: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Configuration is loaded before creating any worker threads.
    let root = match cli.command {
        Command::Doctor | Command::OidcLogin { .. } => PathBuf::new(),
        _ => config::private_dir(cli.state_dir)?,
    };
    if let Command::Token { command } = cli.command {
        return access::Store::open(&root)?.run(command);
    }
    if !root.as_os_str().is_empty() {
        config::credentials(&root, matches!(cli.command, Command::Setup))?;
    }
    tokio::runtime::Runtime::new()?.block_on(run(root, cli.command))
}

async fn run(root: PathBuf, cmd: Command) -> Result<()> {
    let issuer = env::var("OCTOGRAM_OIDC_ISSUER").ok();
    let audience = env::var("OCTOGRAM_OIDC_AUDIENCE").ok();
    let mut provider = None;
    match &cmd {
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
            .await
        }
        Command::Serve { oidc_only, .. }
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
    let interactive = matches!(cmd, Command::Setup | Command::Login);
    let td = Arc::new(td::Td::connect(&root, interactive).await?);
    let result=async {
        let me = call(td.as_ref(),json!({"@type":"getMe"})).await
            .map_err(|_|anyhow::anyhow!("Could not verify Telegram account"))?;
        ensure!(me["type"]["@type"]=="userTypeRegular","A regular Telegram user account is required");
        config::pin_account(&root,me["id"].as_i64().context("Missing Telegram user ID")?)?;
        match cmd {
            Command::Setup|Command::Login => println!("Signed in. Run 'octogram chats' to find chat IDs, then 'octogram serve'."),
            Command::Chats{limit} => list_chats(td.as_ref(),limit).await?,
            Command::Serve{listen,oidc_only}=>{
                let app=api::router(api::App::new(td.clone(),access::Store::open(&root)?,provider,oidc_only,root));
                let listener=tokio::net::TcpListener::bind(listen).await?;
                eprintln!("OctoGram listening on {}",listener.local_addr()?);
                let (stop_tx,stop_rx)=tokio::sync::watch::channel(false);
                let monitor=td.clone();
                let shutdown=async move {
                    let mut term=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM registration");
                    tokio::select! {
                        _=tokio::signal::ctrl_c()=>{},
                        _=term.recv()=>{},
                        _=async { while monitor.is_ready() {tokio::time::sleep(std::time::Duration::from_secs(1)).await;} }=>{},
                    }
                    stop_tx.send_replace(true);
                };
                let mut stopping = stop_rx;
                tokio::select! {
                    res=axum::serve(listener,app).with_graceful_shutdown(shutdown)=> res?,
                    _=async {let _=stopping.changed().await; tokio::time::sleep(std::time::Duration::from_secs(10)).await;}=>{}
                }
                ensure!(td.is_ready(),"Telegram session closed. Run octogram login.");
            }
            _=>unreachable!(),
        }
        Ok(())
    }.await;
    td.close().await;
    result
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
