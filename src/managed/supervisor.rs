//! Each profile has its own retry loop. The manager never opens a TDLib database.
use super::{
    gateway::{self, Gateway},
    names, registry, Profile, Registration,
};
use crate::storage;
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap, env, fs::File, net::SocketAddr, os::fd::OwnedFd,
    os::unix::net::UnixStream, path::Path, process::Stdio, time::Duration,
};
use tokio::{
    net::TcpListener,
    process::{Child, Command},
    signal::unix::{signal, SignalKind},
    sync::oneshot,
    task::JoinHandle,
    time::{interval, sleep, timeout, Instant},
};

struct Task {
    registration: Registration,
    stop: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

impl Task {
    fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

fn spawn(profile: &Profile, record: &Registration, oidc_only: bool) -> Result<(Child, UnixStream)> {
    let (local, remote) = UnixStream::pair()?;
    let mut cmd = Command::new(env::current_exe()?);
    // Ctrl+C must reach the manager first, so each worker can close TDLib.
    cmd.process_group(0)
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(remote)))
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .arg("--state-dir")
        .arg(profile.state()?)
        .arg("worker");
    // Never inject a shared account, bootstrap URL, Telegram credentials,
    // database key, bot secret or inherited listener into a child.
    let device = crate::applications::is_device(&profile.dir);
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "SSL_CERT_FILE",
        "OCTOGRAM_TDLIB",
        "OCTOGRAM_FIXTURE",
        "OCTOGRAM_OIDC_ISSUER",
        "OCTOGRAM_OIDC_AUDIENCE",
    ] {
        if device && key.starts_with("OCTOGRAM_OIDC_") {
            continue;
        }
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    if oidc_only {
        cmd.arg("--oidc-only");
    }
    cmd.args(["--", &profile.name, &record.generation]);
    Ok((cmd.spawn()?, local))
}

async fn shutdown(child: &mut Child) {
    if let Some(pid) = child.id() {
        // SAFETY: this task owns the unreaped Child. No external PID or PID
        // read from the local status file is ever used to send signals.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        if timeout(Duration::from_secs(40), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }
}

async fn connected(
    profile: &Profile,
    record: &Registration,
    gateway: &Gateway,
    child: &mut Child,
    socket: UnixStream,
    driver: &mut Option<tokio_util::task::AbortOnDropHandle<Result<(), hyper::Error>>>,
) -> Result<()> {
    let (tx, conn) = gateway::connect(socket).await?;
    // Abort the local connection on cancellation too, even if SSE streams
    // have retained sender handles.
    *driver = Some(tokio_util::task::AbortOnDropHandle::new(conn));
    timeout(Duration::from_secs(150), gateway::probe(&tx)).await??;
    ensure!(
        profile.registration()?.as_ref() == Some(record),
        "Account was changed"
    );
    gateway.route(
        &profile.name,
        Some((tx.clone(), crate::applications::is_device(&profile.dir))),
    );
    profile.runtime(record, "ready", child.id())?;
    loop {
        tokio::select! {
            _ = child.wait() => return Ok(()),
            _ = sleep(Duration::from_secs(5)) => {
                timeout(Duration::from_secs(10),gateway::probe(&tx)).await??;
            }
        }
    }
}

async fn supervise(
    profile: Profile,
    record: Registration,
    gateway: Gateway,
    oidc_only: bool,
    mut stop: oneshot::Receiver<()>,
) {
    let mut delay = 1;
    loop {
        if profile.dir.join("state").join(storage::SIGNED_OUT).exists() {
            let _ = profile.runtime(&record, "signed_out", None);
            let _ = stop.await;
            break;
        }
        let start = Instant::now();
        if let Ok((mut child, socket)) = spawn(&profile, &record, oidc_only) {
            let _ = profile.runtime(&record, "starting", child.id());
            // Keep the HTTP/2 driver alive during the worker's graceful drain.
            let mut driver = None;
            let stopping = tokio::select! {
                biased;
                _ = &mut stop => true,
                _ = connected(&profile,&record,&gateway,&mut child,socket,&mut driver) => false
            };
            if !stopping {
                gateway.route(&profile.name, None);
            }
            shutdown(&mut child).await;
            drop(driver);
            if stopping {
                break;
            }
        }
        if start.elapsed() > Duration::from_secs(60) {
            delay = 1;
        }
        let _ = profile.runtime(&record, "retrying", None);
        eprintln!(
            "Account {} unavailable. Retrying in {delay}s.",
            profile.name
        );
        tokio::select! {
            _ = &mut stop => break,
            _ = sleep(Duration::from_secs(delay)) => {}
        }
        delay = (delay * 2).min(60);
    }
    let _ = profile.runtime(&record, "stopped", None);
}

async fn reconcile(
    dir: &Path,
    gateway: &Gateway,
    tasks: &mut BTreeMap<String, Task>,
    oidc_only: bool,
) -> Result<()> {
    let directory = dir.to_owned();
    let applications = gateway.applications.clone();
    let (wanted, invalid) = tokio::task::spawn_blocking(move || {
        let dir = &directory;
        let mut wanted = BTreeMap::new();
        let mut invalid = 0;
        let devices = applications
            .as_ref()
            .map(|s| s.enabled_devices(dir))
            .transpose()
            .unwrap_or_else(|_| {
                // Fail closed for every device, but keep unrelated operator
                // profiles serving while the application registry recovers.
                invalid += 1;
                None
            })
            .unwrap_or_default();
        for name in names(dir)? {
            let is_device = crate::applications::is_device(&dir.join(&name));
            if is_device && !devices.contains_key(&name) {
                continue;
            }
            let result = Profile::open(dir, &name, false).and_then(|p| Ok((p.registration()?, p)));
            match result {
                Ok((Some(record), profile)) => {
                    if is_device && devices.get(&name) != Some(&record.account_id) {
                        invalid += 1;
                        continue;
                    }
                    wanted.insert(name, (profile, record));
                }
                Ok((None, _)) => {}
                Err(_) => invalid += 1,
            }
        }
        Ok::<_, anyhow::Error>((wanted, invalid))
    })
    .await??;
    gateway.expect_accounts(wanted.len() + invalid);
    tasks.retain(|name, task| {
        if task.handle.is_finished() {
            gateway.remove(name);
            return false;
        }
        if !wanted
            .get(name)
            .is_some_and(|(_, r)| *r == task.registration)
        {
            if wanted.contains_key(name) {
                gateway.route(name, None);
            } else {
                gateway.remove(name);
            }
            task.stop();
        }
        true
    });
    for (name, (profile, registration)) in wanted {
        tasks.entry(name.clone()).or_insert_with(|| {
            gateway.route(&name, None);
            let _ = profile.runtime(&registration, "starting", None);
            let (tx, rx) = oneshot::channel();
            let handle = tokio::spawn(supervise(
                profile,
                registration.clone(),
                gateway.clone(),
                oidc_only,
                rx,
            ));
            Task {
                registration,
                stop: Some(tx),
                handle,
            }
        });
    }
    Ok(())
}

pub async fn run(
    base: &Path,
    listen: SocketAddr,
    oidc_only: bool,
    default: Option<String>,
) -> Result<()> {
    let dir = registry(base)?;
    let _guard = File::open(&dir)?;
    _guard
        .try_lock()
        .context("A manager is already using this state directory")?;
    let service = crate::applications::Service::configured(base, oidc_only)?;
    let gateway = Gateway::new(default, service.clone())?;
    let app = gateway.router()?;
    let listener = TcpListener::bind(listen).await?;
    let _maintenance =
        service.map(|s| tokio_util::task::AbortOnDropHandle::new(tokio::spawn(s.maintenance())));
    let mut term = signal(SignalKind::terminate())?;
    let mut tasks = BTreeMap::new();
    reconcile(&dir, &gateway, &mut tasks, oidc_only).await?;
    eprintln!("OctoGram listening on {}", listener.local_addr()?);
    let mut changes = interval(Duration::from_millis(500));
    changes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    let result = tokio::select! {
        result = server => result.map_err(anyhow::Error::from),
        _ = term.recv() => Ok(()),
        result = tokio::signal::ctrl_c() => result.map_err(anyhow::Error::from),
        result = async {
            loop {
                changes.tick().await;
                if let Err(error) = reconcile(&dir,&gateway,&mut tasks,oidc_only).await {
                    break Err(error);
                }
            }
        } => result,
    };
    for task in tasks.values_mut() {
        task.stop();
    }
    for task in tasks.into_values() {
        let _ = task.handle.await;
    }
    result
}
