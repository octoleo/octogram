use super::{
    devices::Access,
    pairing::{Answer, Sessions},
    proof, Registry,
};
use crate::Error;
use anyhow::{ensure, Result};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, OriginalUri, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    routing::{get, post},
    Extension, Json, Router,
};
use futures_util::StreamExt;
use jsonwebtoken::get_current_timestamp as now;
use serde::Deserialize;
use serde_json::Value;
use std::{env, net::IpAddr, path::Path as FsPath, sync::Arc, time::Duration};

#[derive(Clone)]
pub(crate) struct Service {
    origin: String,
    registry: Registry,
    sessions: Arc<Sessions>,
}

fn origin(text: &str) -> Result<String> {
    let url = reqwest::Url::parse(text)?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && text.trim_end_matches('/') == url.origin().ascii_serialization(),
        "OCTOGRAM_APPLICATIONS_ORIGIN must be a canonical public HTTPS origin without a path"
    );
    Ok(url.origin().ascii_serialization())
}

type Output = Result<Json<Value>, Error>;

impl Service {
    pub fn configured(base: &FsPath, oidc_only: bool) -> Result<Option<Self>> {
        let value = match env::var("OCTOGRAM_APPLICATIONS_ORIGIN") {
            Ok(s) if !s.is_empty() => s,
            Err(env::VarError::NotUnicode(_)) => anyhow::bail!("Invalid Applications origin"),
            _ => return Ok(None),
        };
        ensure!(
            !oidc_only,
            "Application device credentials are incompatible with --oidc-only"
        );
        let origin = origin(&value)?;
        let registry = Registry::open(base)?;
        let sessions = Sessions::new(registry.clone())?;
        Ok(Some(Self {
            origin,
            registry,
            sessions,
        }))
    }

    pub async fn maintenance(self) {
        loop {
            if self.sessions.sweep().await.is_err() {
                eprintln!("Device cleanup pending. Will retry.");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/applications/{client}", get(metadata))
            .route("/v1/applications/{client}/pair", post(pair))
            .route("/v1/applications/{client}/next", post(next))
            .route("/v1/applications/{client}/cancel", post(cancel))
            .route("/v1/applications/{client}/refresh", post(refresh))
            .route("/v1/applications/{client}/revoke", post(revoke))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(self.clone())
    }

    fn proof<'a>(
        &self,
        headers: &'a HeaderMap,
        method: &Method,
        path: &str,
        prefix: Option<&str>,
    ) -> Result<(String, &'a str), Error> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let token = match (prefix, values.next()) {
            (None, None) => None,
            (Some(pre), Some(v)) => {
                let (scheme, t) = v
                    .to_str()
                    .ok()
                    .and_then(|s| s.split_once(' '))
                    .ok_or(Error::Unauthorized)?;
                if !scheme.eq_ignore_ascii_case("dpop")
                    || t.len() != 46
                    || !t.starts_with(pre)
                    || values.next().is_some()
                {
                    return Err(Error::Unauthorized);
                }
                Some(t)
            }
            _ => return Err(Error::Unauthorized),
        };
        let jkt = proof::verify(headers, method, &format!("{}{path}", self.origin), token)
            .map_err(|_| Error::Unauthorized)?;
        Ok((jkt, token.unwrap_or_default()))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Registry) -> Result<T> + Send + 'static,
    ) -> Result<T, Error> {
        let reg = self.registry.clone();
        tokio::task::spawn_blocking(move || f(&reg))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)
    }

    async fn authenticate(
        &self,
        headers: &HeaderMap,
        method: &Method,
        path: &str,
    ) -> Result<Access, Error> {
        let (key, token) = self.proof(headers, method, path, Some("oa_"))?;
        let token = token.to_owned();
        self.blocking(move |r| r.lookup(&token, &key))
            .await?
            .ok_or(Error::Unauthorized)
    }

    /// Authenticate the original public URI before routing. Workers see
    /// precisely the same scoped checks as they do for a CLI-created token.
    pub async fn authorize(&self, device: &str, req: &mut Request) -> Result<Access, Error> {
        if !req.uri().path().starts_with("/v1/accounts/") {
            return Err(Error::Unauthorized);
        }
        let a = self
            .authenticate(req.headers(), req.method(), req.uri().path())
            .await?;
        if device != a.device {
            return Err(Error::Forbidden);
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {}", a.bearer))
            .map_err(|_| Error::Unavailable)?;
        value.set_sensitive(true);
        req.headers_mut().insert(header::AUTHORIZATION, value);
        Ok(a)
    }

    /// Existing worker grants are private to the gateway. Bound the response
    /// too, including idle SSE and long-running downloads after rotation.
    pub fn guard_body(&self, a: Access, body: Body) -> Body {
        let service = self.clone();
        let a = Arc::new(a);
        let mut body = body.into_data_stream();
        Body::from_stream(async_stream::stream! {
            let mut check=tokio::time::interval(Duration::from_secs(2));
            let deadline=tokio::time::sleep(Duration::from_secs(a.until.saturating_sub(now())));
            tokio::pin!(deadline);
            loop{
                tokio::select!{
                    biased;
                    _=&mut deadline=>break,
                    _=check.tick()=>{
                        let access=a.clone();
                        if !service.blocking(move|r|r.active(&access)).await.unwrap_or(false){break}
                    }
                    data=body.next()=>match data{Some(chunk)=>yield chunk,None=>break}
                }
            }
        })
    }
}

async fn metadata(State(s): State<Service>, Path(id): Path<String>) -> Output {
    let (p, open) = s
        .blocking(move |r| r.policy(&id))
        .await?
        .ok_or(Error::NotFound)?;
    Ok(Json(p.metadata(open)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    method: String,
    revision: String,
}

async fn pair(
    State(s): State<Service>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
    Extension(ip): Extension<IpAddr>,
    Json(start): Json<Start>,
) -> Output {
    let (key, _) = s.proof(&headers, &Method::POST, uri.0.path(), None)?;
    let (p, open) = s
        .blocking(move |r| r.policy(&id))
        .await?
        .ok_or(Error::NotFound)?;
    if !open || p.revision != start.revision || !(p.keys.is_empty() || p.keys.contains(&key)) {
        return Err(Error::Forbidden);
    }
    let qr = match start.method.as_str() {
        "qr" => true,
        "phone" if !p.qr_only => false,
        _ => return Err(Error::Invalid),
    };
    Ok(Json(s.sessions.begin(ip, p, key, qr)?))
}

async fn next(
    State(s): State<Service>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
    Json(answer): Json<Answer>,
) -> Output {
    let (key, token) = s.proof(&headers, &Method::POST, uri.0.path(), Some("op_"))?;
    s.sessions
        .next(&id, &key, token, answer, false)
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn cancel(
    State(s): State<Service>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
    Json(_): Json<Empty>,
) -> Result<StatusCode, Error> {
    let (key, token) = s.proof(&headers, &Method::POST, uri.0.path(), Some("op_"))?;
    s.sessions
        .next(&id, &key, token, Answer::default(), true)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refresh {
    refresh_token: String,
}

async fn refresh(
    State(s): State<Service>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
    Json(input): Json<Refresh>,
) -> Output {
    let (key, _) = s.proof(&headers, &Method::POST, uri.0.path(), None)?;
    if !input.refresh_token.starts_with("or_") || input.refresh_token.len() != 46 {
        return Err(Error::Unauthorized);
    }
    s.blocking(move |r| r.refresh(&id, &key, &input.refresh_token))
        .await?
        .map(Json)
        .ok_or(Error::Unauthorized)
}

async fn revoke(
    State(s): State<Service>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
    Json(_): Json<Empty>,
) -> Result<StatusCode, Error> {
    let a = s
        .authenticate(&headers, &Method::POST, uri.0.path())
        .await?;
    let changed = s
        .blocking(move |r| {
            Ok(r.db()?.execute(
                "UPDATE devices SET revoked=1 WHERE device=?1 AND client=?2 AND access=?3",
                rusqlite::params![a.device, id, a.hash],
            )?)
        })
        .await?;
    if changed != 1 {
        return Err(Error::Unauthorized);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_a_trusted_https_origin() {
        assert_eq!(
            origin("https://api.example.org:8443/").unwrap(),
            "https://api.example.org:8443"
        );
        for bad in [
            "http://api.example.org",
            "https://a:pass@api.example.org",
            "https://api.example.org/x",
            "https://example.org/?host=fake",
            "https://example.org#fake",
        ] {
            assert!(origin(bad).is_err());
        }
    }
}
