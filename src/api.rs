use crate::{
    access::{valid_chat, Chats, Grant, Store},
    auth, call, events, media,
    oidc::Oidc,
    read, sponsor, write, Error, Telegram,
};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Extension, Json, Router,
};
use futures_util::{stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashSet, net::IpAddr, path::PathBuf, sync::Arc};

mod limits;

pub struct App {
    pub td: Arc<dyn Telegram>,
    pub bot: Option<crate::bot::Bot>,
    trusted_proxy: Option<IpAddr>,
    pub store: Store,
    pub oidc: Option<Oidc>,
    pub oidc_only: bool,
    pub root: PathBuf,
    pub transfers: Arc<tokio::sync::Semaphore>,
    pub file_locks: [tokio::sync::Mutex<()>; 32],
    pub media_secret: [u8; 32],
}

impl App {
    pub fn configured(
        td: Arc<dyn Telegram>,
        store: Store,
        oidc: Option<Oidc>,
        oidc_only: bool,
        root: PathBuf,
    ) -> anyhow::Result<Arc<Self>> {
        let bot = crate::bot::Bot::configured(&root)?;
        Ok(Self::build(
            td,
            store,
            oidc,
            oidc_only,
            root,
            bot,
            limits::trusted_proxy()?,
        ))
    }

    #[cfg(test)]
    pub fn new(
        td: Arc<dyn Telegram>,
        store: Store,
        oidc: Option<Oidc>,
        oidc_only: bool,
        root: PathBuf,
    ) -> Arc<Self> {
        Self::build(td, store, oidc, oidc_only, root, None, None)
    }

    fn build(
        td: Arc<dyn Telegram>,
        store: Store,
        oidc: Option<Oidc>,
        oidc_only: bool,
        root: PathBuf,
        bot: Option<crate::bot::Bot>,
        trusted_proxy: Option<IpAddr>,
    ) -> Arc<Self> {
        Arc::new(Self {
            td,
            bot,
            trusted_proxy,
            store,
            oidc,
            oidc_only,
            root,
            transfers: Arc::new(tokio::sync::Semaphore::new(8)),
            file_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            media_secret: rand::random(),
        })
    }
    pub async fn verify(&self, bearer: &str) -> Result<Grant, Error> {
        auth::authenticate(&self.store, self.oidc.as_ref(), bearer, self.oidc_only).await
    }
}

pub type Service = State<Arc<App>>;
pub type Access = Extension<Grant>;
type Data = Result<Json<Value>, Error>;

pub fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/tdlib/{method}", post(crate::bridge::invoke))
        .route("/chats", get(chats))
        .route("/chats/{id}", get(chat).patch(settings))
        .route("/chats/{id}/members/{user}", patch(member))
        .route("/chats/{id}/messages", get(history).post(send))
        .route("/chats/{id}/viewed", post(viewed))
        .route("/chats/{id}/bot-messages", post(crate::bot::send))
        .route("/chats/{id}/forwards", post(write::forward::send))
        .route(
            "/chats/{id}/albums",
            post(media::album).layer(DefaultBodyLimit::max(media::MAX_UPLOAD + 64 * 1024)),
        )
        .route(
            "/chats/{id}/messages/{mid}",
            get(message).patch(edit).delete(delete),
        )
        .route("/chats/{id}/messages/{mid}/media/sign", post(media::sign))
        .route(
            "/chats/{id}/media",
            post(media::upload).layer(DefaultBodyLimit::max(media::MAX_UPLOAD + 64 * 1024)),
        )
        .route("/chats/{id}/events", get(events::subscribe))
        .route("/chats/{id}/sponsors", get(sponsors))
        .route("/chats/{id}/sponsors/{mid}", post(report))
        .route(
            "/chats/{id}/sponsors/{mid}/media",
            get(media::sponsor_media),
        )
        .route(
            "/chats/{id}/sponsors/{mid}/photo",
            get(media::sponsor_photo),
        )
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    // Only these three GET/HEAD handlers accept an alternative to bearer
    // authentication. Never install a ticket as a general-purpose Grant.
    let media_route = |kind: media::MediaKind| get(media::deliver).layer(Extension(kind));
    let api = api
        .route(
            "/chats/{id}/messages/{mid}/media",
            media_route(media::MediaKind::Download),
        )
        .route(
            "/chats/{id}/messages/{mid}/stream",
            media_route(media::MediaKind::Stream),
        )
        .route(
            "/chats/{id}/messages/{mid}/thumbnail",
            media_route(media::MediaKind::Thumbnail),
        );
    let proxy = app.trusted_proxy;
    let router = Router::new()
        .nest("/v1", api)
        .route("/healthz", get(health))
        .fallback(|| async { Error::NotFound })
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(app);
    if crate::managed::worker_name().is_some() {
        // The shared listener already applied limits to the actual client IP.
        router
    } else {
        boundary(router, proxy)
    }
}

pub fn gateway(router: Router) -> anyhow::Result<Router> {
    Ok(boundary(router, limits::trusted_proxy()?))
}

fn boundary(router: Router, proxy: Option<IpAddr>) -> Router {
    router
        .layer(middleware::from_fn_with_state(
            Arc::new(limits::Guard::new(proxy)),
            limits::admit,
        ))
        .layer(middleware::from_fn(response_headers))
}

async fn authorize(State(app): Service, mut req: Request, next: Next) -> Result<Response, Error> {
    let token = auth::bearer(req.headers())?;
    let grant = app.verify(token).await?;
    if !app.td.is_ready() {
        return Err(Error::Unavailable);
    }
    req.extensions_mut().insert(grant);
    Ok(next.run(req).await)
}

/// Axum's default extractor rejections include user-provided field names and
/// strings. Return consistent errors even when a handler never ran.
async fn response_headers(req: Request, next: Next) -> Response {
    let device_request = req.headers().contains_key("dpop")
        || req.uri().path().starts_with("/v1/applications/")
        || req.headers().get(header::AUTHORIZATION).is_some_and(|v| {
            v.as_bytes()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"dpop "))
        });
    let mut res = next.run(req).await;
    let status = res.status();
    if status.is_client_error()
        && !res
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|h| h == "application/json")
    {
        let mut body = Json(json!({"error":{"code":match status {
            StatusCode::METHOD_NOT_ALLOWED=>"method_not_allowed",
            StatusCode::PAYLOAD_TOO_LARGE=>"payload_too_large",
            StatusCode::UNSUPPORTED_MEDIA_TYPE=>"unsupported_media_type",
            _=>"invalid_request",
        }}}))
        .into_response();
        *body.status_mut() = status;
        if let Some(allow) = res.headers().get(header::ALLOW) {
            body.headers_mut().insert(header::ALLOW, allow.clone());
        }
        res = body;
    }
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if status == StatusCode::UNAUTHORIZED && device_request {
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("DPoP algs=\"ES256\""),
        );
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        res.headers_mut()
            .entry(header::RETRY_AFTER)
            .or_insert(HeaderValue::from_static("1"));
    }
    res
}

async fn health(State(app): Service) -> Data {
    if !app.td.is_ready() {
        return Err(Error::Unavailable);
    }
    Ok(Json(json!({"status":"ready"})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatPage {
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Discovery is a snapshot, never the source of authority. Only an explicit
/// all-chats grant with chats:read may enumerate Telegram's chat lists.
async fn cloud_chats(t: &dyn Telegram) -> Result<Vec<i64>, Error> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for list in ["chatListMain", "chatListArchive"] {
        let result = call(
            t,
            json!({"@type":"getChats","chat_list":{"@type":list},"limit":10000}),
        )
        .await?;
        for raw in result["chat_ids"].as_array().ok_or(Error::Upstream)? {
            let id = raw.as_i64().ok_or(Error::Upstream)?;
            if valid_chat(id) && seen.insert(id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

async fn chats(State(app): Service, Extension(g): Access, Query(page): Query<ChatPage>) -> Data {
    if !g.has(&["chats:read"]) {
        return Err(Error::Forbidden);
    }
    let offset = page.offset.unwrap_or_default();
    let limit = page.limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        return Err(Error::Invalid);
    }
    let paged = page.limit.is_some() || page.offset.is_some() || matches!(g.chats, Chats::All);
    let ids = match g.chats {
        Chats::Selected(ids) => ids,
        Chats::All => cloud_chats(app.td.as_ref()).await?,
    };
    let limit = if paged { limit } else { ids.len() };
    let end = offset.saturating_add(limit);
    let next = (end < ids.len()).then_some(end);
    let rows = stream::iter(ids.into_iter().skip(offset).take(limit))
        .map(|id| read::chat(app.td.as_ref(), id))
        .buffered(8)
        .collect::<Vec<_>>()
        .await;
    let mut data = Vec::new();
    for row in rows {
        match row {
            Ok(value) => data.push(value),
            Err(Error::NotFound | Error::Forbidden | Error::Invalid) => continue,
            Err(e) => return Err(e),
        }
    }
    let mut result = json!({"data":data});
    if paged {
        result["next_offset"] = json!(next);
    }
    Ok(Json(result))
}

async fn chat(State(app): Service, Extension(g): Access, Path(id): Path<i64>) -> Data {
    g.require(id, &["chats:read"])?;
    Ok(Json(read::chat(app.td.as_ref(), id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    before: Option<i64>,
    limit: Option<usize>,
    q: Option<String>,
    kind: Option<String>,
}

async fn history(
    State(app): Service,
    Extension(g): Access,
    Path(id): Path<i64>,
    Query(page): Query<Page>,
) -> Data {
    g.require(id, &["messages:read"])?;
    Ok(Json(
        read::history(
            app.td.as_ref(),
            id,
            page.before,
            page.limit.unwrap_or(30),
            page.q,
            page.kind,
        )
        .await?,
    ))
}

async fn message(
    State(app): Service,
    Extension(g): Access,
    Path((id, mid)): Path<(i64, i64)>,
) -> Data {
    g.require(id, &["messages:read"])?;
    Ok(Json(read::message(app.td.as_ref(), id, mid).await?))
}

async fn send(
    State(app): Service,
    Extension(g): Access,
    Path(id): Path<i64>,
    Json(body): Json<write::Send>,
) -> Result<(StatusCode, Json<Value>), Error> {
    g.require(id, &["messages:send"])?;
    Ok((
        StatusCode::CREATED,
        Json(write::send(app.td.as_ref(), id, body).await?),
    ))
}

async fn edit(
    State(app): Service,
    Extension(g): Access,
    Path((id, mid)): Path<(i64, i64)>,
    Json(body): Json<write::Edit>,
) -> Data {
    g.require(id, &["messages:edit"])?;
    Ok(Json(write::edit(app.td.as_ref(), id, mid, body).await?))
}

async fn delete(
    State(app): Service,
    Extension(g): Access,
    Path((id, mid)): Path<(i64, i64)>,
) -> Result<StatusCode, Error> {
    g.require(id, &["messages:delete"])?;
    write::delete(app.td.as_ref(), id, mid).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn settings(
    State(app): Service,
    Extension(g): Access,
    Path(id): Path<i64>,
    Json(body): Json<write::Settings>,
) -> Result<StatusCode, Error> {
    g.require(id, &["chats:manage"])?;
    write::settings(app.td.as_ref(), id, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn member(
    State(app): Service,
    Extension(g): Access,
    Path((id, user)): Path<(i64, i64)>,
    Json(body): Json<write::Member>,
) -> Result<StatusCode, Error> {
    g.require(id, &["members:manage"])?;
    if body.is_ban() {
        g.require(id, &["messages:delete"])?;
    }
    write::member(app.td.as_ref(), id, user, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sponsors(State(app): Service, Extension(g): Access, Path(id): Path<i64>) -> Data {
    g.require(id, &["messages:read"])?;
    Ok(Json(sponsor::list(app.td.as_ref(), id).await?))
}

async fn report(
    State(app): Service,
    Extension(g): Access,
    Path((id, mid)): Path<(i64, i64)>,
    Json(body): Json<sponsor::Action>,
) -> Result<StatusCode, Error> {
    g.require(id, &["sponsors:report"])?;
    sponsor::report(app.td.as_ref(), id, mid, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Viewed {
    message_ids: Vec<String>,
}

/// A history fetch can be a prefetch. Only a client reporting a visible
/// history item should change Telegram's read position or view count.
async fn viewed(
    State(app): Service,
    Extension(grant): Access,
    Path(chat): Path<i64>,
    Json(view): Json<Viewed>,
) -> Result<StatusCode, Error> {
    grant.require(chat, &["messages:read", "messages:view"])?;
    if !(1..=100).contains(&view.message_ids.len()) {
        return Err(Error::Invalid);
    }
    let ids = view
        .message_ids
        .iter()
        .map(|v| write::decimal(v))
        .collect::<Result<Vec<_>, _>>()?;
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(Error::Invalid);
    }
    let reply = call(
        app.td.as_ref(),
        json!({
            "@type":"viewMessages","chat_id":chat,"message_ids":ids,
            "source":{"@type":"messageSourceChatHistory"},"force_read":true
        }),
    )
    .await?;
    if reply["@type"] != "ok" {
        return Err(Error::Upstream);
    }
    Ok(StatusCode::NO_CONTENT)
}
