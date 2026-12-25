//! Shared limits run before bearer verification, signed media ticket decoding,
//! multipart extraction and TDLib. No tokens, paths or request bodies are stored.
use crate::Error;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const PEER_CAP: usize = 4096;
const IDLE: Duration = Duration::from_secs(60);
const MAX_IN_FLIGHT: usize = 128;
const GLOBAL_BURST: f64 = 512.0;
const GLOBAL_RATE: f64 = 256.0;
const PEER_BURST: f64 = 128.0;
const PEER_RATE: f64 = 64.0;
const FAILURE_BURST: f64 = 24.0;
const FAILURE_RATE: f64 = 1.0;

struct Peer {
    requests: f64,
    failures: f64,
    updated: Instant,
}

impl Peer {
    fn new(now: Instant) -> Self {
        Self {
            requests: PEER_BURST,
            failures: FAILURE_BURST,
            updated: now,
        }
    }

    fn refresh(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.updated).as_secs_f64();
        self.requests = (self.requests + elapsed * PEER_RATE).min(PEER_BURST);
        self.failures = (self.failures + elapsed * FAILURE_RATE).min(FAILURE_BURST);
        self.updated = now;
    }
}

struct Rates {
    available: f64,
    updated: Instant,
    swept: Instant,
    peers: HashMap<IpAddr, Peer>,
    overflow: Peer,
}

impl Rates {
    fn new(now: Instant) -> Self {
        Self {
            available: GLOBAL_BURST,
            updated: now,
            swept: now,
            peers: HashMap::new(),
            overflow: Peer::new(now),
        }
    }

    fn peer(&mut self, ip: IpAddr, now: Instant) -> &mut Peer {
        if now.duration_since(self.swept) >= IDLE {
            self.peers
                .retain(|_, p| now.duration_since(p.updated) < IDLE);
            self.swept = now;
        }
        // Never let address churn evict a throttled peer or grow memory without bound.
        let peer = if self.peers.len() >= PEER_CAP && !self.peers.contains_key(&ip) {
            &mut self.overflow
        } else {
            self.peers.entry(ip).or_insert_with(|| Peer::new(now))
        };
        peer.refresh(now);
        peer
    }

    fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        let elapsed = now.duration_since(self.updated).as_secs_f64();
        self.available = (self.available + elapsed * GLOBAL_RATE).min(GLOBAL_BURST);
        self.updated = now;
        if self.available < 1.0 {
            return false;
        }
        let peer = self.peer(ip, now);
        if peer.requests < 1.0 || peer.failures < 1.0 {
            return false;
        }
        peer.requests -= 1.0;
        self.available -= 1.0;
        true
    }

    fn denied(&mut self, ip: IpAddr, now: Instant) {
        let peer = self.peer(ip, now);
        peer.failures = (peer.failures - 1.0).max(0.0);
    }
}

pub(super) struct Guard {
    rates: Mutex<Rates>,
    requests: Semaphore,
    trusted_proxy: Option<IpAddr>,
}

impl Guard {
    pub(super) fn new(trusted_proxy: Option<IpAddr>) -> Self {
        Self {
            rates: Mutex::new(Rates::new(Instant::now())),
            requests: Semaphore::new(MAX_IN_FLIGHT),
            trusted_proxy,
        }
    }

    fn client_ip(&self, req: &Request) -> IpAddr {
        let Some(info) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
            return Ipv4Addr::UNSPECIFIED.into();
        };
        let peer = info.0.ip().to_canonical();
        if Some(peer) != self.trusted_proxy {
            return peer;
        }
        // Only a single IP overwritten by the explicitly trusted last hop.
        // Missing, duplicate or invalid values share the proxy's own budget.
        let mut values = req.headers().get_all("x-real-ip").iter();
        let client = values
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<IpAddr>().ok());
        match (client, values.next()) {
            (Some(ip), None) => ip.to_canonical(),
            _ => peer,
        }
    }
}

pub(super) fn trusted_proxy() -> anyhow::Result<Option<IpAddr>> {
    let value = match env::var("OCTOGRAM_TRUSTED_PROXY") {
        Ok(s) if !s.is_empty() => s,
        Ok(_) | Err(env::VarError::NotPresent) => return Ok(None),
        Err(_) => anyhow::bail!("Invalid OCTOGRAM_TRUSTED_PROXY"),
    };
    let ip = value
        .parse::<IpAddr>()
        .map_err(|_| anyhow::anyhow!("Expected a single IP in OCTOGRAM_TRUSTED_PROXY"))?
        .to_canonical();
    anyhow::ensure!(
        !ip.is_unspecified() && !ip.is_multicast(),
        "OCTOGRAM_TRUSTED_PROXY must identify a single proxy"
    );
    Ok(Some(ip))
}

pub(super) async fn admit(
    State(guard): State<Arc<Guard>>,
    mut req: Request,
    next: Next,
) -> Result<Response, Error> {
    if req.uri().path() == "/healthz" {
        return Ok(next.run(req).await);
    }
    let ip = guard.client_ip(&req);
    req.extensions_mut().insert(ip);
    let _permit = guard.requests.try_acquire().map_err(|_| Error::Busy)?;
    if !guard
        .rates
        .lock()
        .map_err(|_| Error::Unavailable)?
        .allow(ip, Instant::now())
    {
        return Err(Error::Busy);
    }
    let res = next.run(req).await;
    if matches!(
        res.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        guard
            .rates
            .lock()
            .map_err(|_| Error::Unavailable)?
            .denied(ip, Instant::now());
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_configured_proxy_can_supply_one_client_address() {
        use axum::body::Body;
        let peer = SocketAddr::from(([192, 0, 2, 1], 1234));
        let client = IpAddr::from([192, 0, 2, 2]);
        let proxy = Guard::new(Some(peer.ip()));
        let request = |values: &[&str]| {
            let mut req = Request::builder()
                .extension(ConnectInfo(peer))
                .header("x-forwarded-for", "192.0.2.3");
            for value in values {
                req = req.header("x-real-ip", *value);
            }
            req.body(Body::empty()).unwrap()
        };
        let req = request(&["::ffff:192.0.2.2"]);
        assert_eq!(Guard::new(None).client_ip(&req), peer.ip());
        assert_eq!(Guard::new(Some(client)).client_ip(&req), peer.ip());
        assert_eq!(proxy.client_ip(&req), client);
        for invalid in [
            &[][..],
            &["bad"],
            &["192.0.2.2, 192.0.2.3"],
            &["192.0.2.2", "192.0.2.3"],
        ] {
            assert_eq!(proxy.client_ip(&request(invalid)), peer.ip());
        }
    }

    #[test]
    fn throttle_is_per_ip_and_recovers_gradually() {
        let now = Instant::now();
        let mut rates = Rates::new(now);
        let ip = Ipv4Addr::LOCALHOST.into();
        for _ in 0..FAILURE_BURST as usize {
            assert!(rates.allow(ip, now));
            rates.denied(ip, now);
        }
        assert!(!rates.allow(ip, now));
        assert!(rates.allow(Ipv4Addr::UNSPECIFIED.into(), now));
        assert!(!rates.allow(ip, now + Duration::from_millis(999)));
        let later = now + Duration::from_secs(1);
        assert!(rates.allow(ip, later));
        rates.denied(ip, later);
        assert!(!rates.allow(ip, later));
    }

    #[test]
    fn admission_budgets_and_tracking_memory_are_bounded() {
        let now = Instant::now();
        let mut rates = Rates::new(now);
        let ip = Ipv4Addr::LOCALHOST.into();
        for _ in 0..PEER_BURST as usize {
            assert!(rates.allow(ip, now));
        }
        assert!(!rates.allow(ip, now));
        for n in 0..(GLOBAL_BURST - PEER_BURST) as u32 {
            assert!(rates.allow(Ipv4Addr::from(n).into(), now));
        }
        assert!(!rates.allow(Ipv4Addr::BROADCAST.into(), now));
        for n in 0..(PEER_CAP as u32 + 10) {
            rates.denied(Ipv4Addr::from(n).into(), now);
        }
        assert_eq!(rates.peers.len(), PEER_CAP);
        assert!(rates.allow(ip, now + IDLE));
        assert_eq!(rates.peers.len(), 1);
    }
}
