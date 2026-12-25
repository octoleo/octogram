//! The only public socket belongs to the manager. Workers receive HTTP/2
//! streams over inherited socket pairs, with no ports or filesystem sockets.
//! The trusted route table selects the transport, never the client's Host.
use crate::{api, applications::Service, storage, td, Error};
use anyhow::{ensure, Result};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, Uri, Version},
    response::Response,
    routing::get,
    Json, Router,
};
use futures_util::StreamExt;
use hyper::client::conn::http2::SendRequest;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    os::fd::{AsFd, OwnedFd},
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio::{
    signal::unix::{signal, SignalKind},
    time::{sleep, timeout},
};
use tower::ServiceExt;

pub(super) type Sender = SendRequest<Body>;

#[derive(Clone)]
struct Route {
    device: bool,
    sender: Sender,
    capacity: Arc<Semaphore>,
}

#[derive(Clone)]
pub(super) struct Gateway {
    routes: Arc<RwLock<HashMap<String, Option<Route>>>>,
    desired: Arc<AtomicUsize>,
    default: Option<String>,
    pub(super) applications: Option<Service>,
}

impl Gateway {
    pub(super) fn new(default: Option<String>, applications: Option<Service>) -> Result<Self> {
        ensure!(
            default.as_deref().is_none_or(storage::valid_name),
            "Invalid default account"
        );
        Ok(Self {
            routes: Default::default(),
            desired: Default::default(),
            default,
            applications,
        })
    }

    pub(super) fn expect_accounts(&self, count: usize) {
        self.desired.store(count, Ordering::Relaxed);
    }

    pub(super) fn route(&self, name: &str, sender: Option<(Sender, bool)>) {
        let route = sender.map(|(sender, device)| Route {
            device,
            sender,
            // Reserve room for supervisor probes and other accounts' work.
            capacity: Arc::new(Semaphore::new(64)),
        });
        self.routes.write().unwrap().insert(name.into(), route);
    }

    pub(super) fn remove(&self, name: &str) {
        self.routes.write().unwrap().remove(name);
    }

    pub(super) fn router(&self) -> Result<Router> {
        let mut app = Router::new()
            .route("/healthz", get(health))
            .fallback(forward)
            .with_state(self.clone());
        if let Some(service) = &self.applications {
            app = app.merge(service.router());
        }
        api::gateway(app)
    }
}

// No account names or provider metadata on the unauthenticated health endpoint.
async fn health(State(gateway): State<Gateway>) -> Result<Json<Value>, Error> {
    let routes = gateway.routes.read().map_err(|_| Error::Unavailable)?;
    if gateway.desired.load(Ordering::Relaxed) > 0
        && !routes.values().flatten().any(|r| !r.sender.is_closed())
    {
        return Err(Error::Unavailable);
    }
    Ok(Json(json!({"status":"ready"})))
}

// Match the literal segments before decoding anything. A malformed, absent or
// unavailable explicit account must never fall through to the default.
fn target<'a>(uri: &'a Uri, default: Option<&'a str>) -> Result<(&'a str, Uri), Error> {
    let path = uri.path().strip_prefix("/v1/").ok_or(Error::NotFound)?;
    let (name, rest) = match path.split_once('/') {
        Some(("accounts", tail)) => tail.split_once('/').ok_or(Error::NotFound)?,
        _ if path != "accounts" => (default.ok_or(Error::NotFound)?, path),
        _ => return Err(Error::NotFound),
    };
    if !storage::valid_name(name) || rest.is_empty() || rest.starts_with('/') {
        return Err(Error::NotFound);
    }
    let mut dest = format!("http://worker/v1/{rest}");
    if let Some(query) = uri.query() {
        dest.push('?');
        dest.push_str(query);
    }
    Ok((name, dest.parse().map_err(|_| Error::Invalid)?))
}

async fn forward(State(gateway): State<Gateway>, mut req: Request) -> Result<Response, Error> {
    let (name, uri) = target(req.uri(), gateway.default.as_deref())?;
    let name = name.to_owned();
    let device = if req.headers().contains_key("dpop")
        || req.headers().get(header::AUTHORIZATION).is_some_and(|v| {
            v.as_bytes()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"dpop "))
        }) {
        let service = gateway.applications.as_ref().ok_or(Error::Unauthorized)?;
        Some((service.clone(), service.authorize(&name, &mut req).await?))
    } else {
        None
    };
    let worker = gateway
        .routes
        .read()
        .map_err(|_| Error::Unavailable)?
        .get(&name)
        .ok_or(if device.is_some() {
            Error::Unavailable
        } else {
            Error::NotFound
        })?
        .clone()
        .ok_or(Error::Unavailable)?;
    if worker.device != device.is_some() {
        return Err(Error::Unauthorized);
    }
    // Rebuild headers rather than forwarding hop-by-hop fields, proxy
    // assertions or cookies. Keep duplicates for the worker's strict checks.
    let permit = worker
        .capacity
        .try_acquire_owned()
        .map_err(|_| Error::Busy)?;
    let mut worker = worker.sender;
    let (parts, body) = req.into_parts();
    let mut outgoing = Request::new(body);
    *outgoing.method_mut() = parts.method;
    *outgoing.uri_mut() = uri;
    *outgoing.version_mut() = Version::HTTP_2;
    for key in [
        header::AUTHORIZATION,
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::RANGE,
        header::IF_RANGE,
    ] {
        for value in parts.headers.get_all(&key) {
            outgoing.headers_mut().append(key.clone(), value.clone());
        }
    }
    // No replay, even if a worker dies before returning headers. Response
    // streams (including media and SSE) stay open without buffering.
    let mut response = timeout(Duration::from_secs(360), worker.send_request(outgoing))
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)?
        .map(Body::new);
    *response.version_mut() = parts.version;
    if let Some((service, access)) = device {
        response = response.map(|b| service.guard_body(access, b));
    }
    Ok(response.map(|body| {
        Body::from_stream(body.into_data_stream().map(move |data| {
            // Hold the slot until the stream completes or the client disconnects.
            let _ = &permit;
            data
        }))
    }))
}

pub(super) async fn probe(tx: &Sender) -> Result<()> {
    let req = axum::http::Request::get("http://worker/healthz")
        .version(Version::HTTP_2)
        .body(Body::empty())?;
    let response = tx.clone().send_request(req).await?;
    ensure!(response.status().is_success(), "Worker not ready");
    axum::body::to_bytes(Body::new(response.into_body()), 256).await?;
    Ok(())
}

pub(super) async fn connect(
    socket: UnixStream,
) -> Result<(Sender, tokio::task::JoinHandle<Result<(), hyper::Error>>)> {
    socket.set_nonblocking(true)?;
    let io = TokioIo::new(tokio::net::UnixStream::from_std(socket)?);
    let (tx, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io).await?;
    Ok((tx, tokio::spawn(conn)))
}

pub async fn serve_worker(td: Arc<td::Td>, app: Router) -> Result<()> {
    let fd: OwnedFd = std::io::stdin().as_fd().try_clone_to_owned()?;
    let socket = UnixStream::from(fd);
    socket.set_nonblocking(true)?;
    let io = TokioIo::new(tokio::net::UnixStream::from_std(socket)?);
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        app.clone().oneshot(req.map(Body::new))
    });
    let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .max_concurrent_streams(128)
        .serve_connection(io, service);
    tokio::pin!(conn);
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        result = &mut conn => result?,
        _ = term.recv() => {
            conn.as_mut().graceful_shutdown();
            let _ = timeout(Duration::from_secs(5), &mut conn).await;
        },
        _ = async {while td.is_ready() {sleep(Duration::from_secs(1)).await;}} => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::target;
    #[test]
    fn prefix_and_query_are_preserved_without_account_fallback() {
        let uri = "/v1/accounts/work/chats/-42/messages?before=9&limit=1"
            .parse()
            .unwrap();
        let (account, forward) = target(&uri, Some("main")).unwrap();
        assert_eq!(account, "work");
        assert_eq!(
            forward.path_and_query().unwrap().as_str(),
            "/v1/chats/-42/messages?before=9&limit=1"
        );
        for path in [
            "/v1/accounts",
            "/v1/accounts/",
            "/v1/accounts/../chats",
            "/v1/accounts/a%2Fb/chats",
            "/v1/accounts//chats",
            "/v1/accounts/a//chats",
        ] {
            assert!(target(&path.parse().unwrap(), Some("main")).is_err());
        }
        let uri = "/v1/chats".parse().unwrap();
        assert!(target(&uri, None).is_err());
        assert_eq!(target(&uri, Some("main")).unwrap().0, "main");
    }
}
