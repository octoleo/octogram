//! Files are resolved from an authorized chat and message, never from a
//! client-supplied TDLib file ID, server path, URL or forwarded reference.
use crate::{
    api::{Access, App, Service},
    auth, call, read, sponsor, write, Error,
};
use axum::{
    body::Body,
    extract::{Multipart, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};
use tokio::{fs, io::AsyncWriteExt};
use tokio_util::io::ReaderStream;

pub const MAX_UPLOAD: usize = 50 * 1024 * 1024;

pub async fn download(
    State(app): Service,
    Extension(grant): Access,
    Path((id, mid)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    grant.require(id, &["media:read"])?;
    let _permit = app.transfers.try_acquire().map_err(|_| Error::Busy)?;
    let raw = read::raw_message(app.td.as_ref(), id, mid).await?;
    if read::restricted(&raw) {
        return Err(Error::Forbidden);
    }
    let file = read::media_file(&raw).ok_or(Error::NotFound)?;
    stream(&app, id, file, &headers).await
}

pub async fn sponsor_media(
    app: Service,
    grant: Access,
    path: Path<(i64, i64)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    sponsored(app, grant, path, headers, false).await
}
pub async fn sponsor_photo(
    app: Service,
    grant: Access,
    path: Path<(i64, i64)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    sponsored(app, grant, path, headers, true).await
}
async fn sponsored(
    State(app): Service,
    Extension(grant): Access,
    Path((id, mid)): Path<(i64, i64)>,
    headers: HeaderMap,
    photo: bool,
) -> Result<Response, Error> {
    grant.require(id, &["media:read"])?;
    let _permit = app.transfers.try_acquire().map_err(|_| Error::Busy)?;
    let file = sponsor::media(app.td.as_ref(), id, mid, photo).await?;
    stream(&app, id, file, &headers).await
}

async fn stream(app: &App, id: i64, file: i64, headers: &HeaderMap) -> Result<Response, Error> {
    let result=call(app.td.as_ref(),json!({
        "@type":"downloadFile","file_id":file,"priority":16,"offset":0,"limit":0,"synchronous":true
    })).await?;
    let local = &result["local"];
    if result["id"] != file || local["is_downloading_completed"] != true {
        return Err(Error::Upstream);
    }
    let path = fs::canonicalize(local["path"].as_str().ok_or(Error::Upstream)?)
        .await
        .map_err(|_| Error::Upstream)?;
    if !path.starts_with(app.root.join("files")) {
        return Err(Error::Forbidden);
    }
    let input = fs::File::open(path).await.map_err(|_| Error::Upstream)?;
    let meta = input.metadata().await.map_err(|_| Error::Upstream)?;
    if !meta.is_file() {
        return Err(Error::Upstream);
    }
    app.verify(auth::bearer(headers)?)
        .await?
        .require(id, &["media:read"])?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_DISPOSITION, "attachment".to_owned()),
            (header::CONTENT_LENGTH, meta.len().to_string()),
        ],
        Body::from_stream(ReaderStream::new(input)),
    )
        .into_response())
}

fn multipart_error(err: axum::extract::multipart::MultipartError) -> Error {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Error::TooLarge
    } else {
        Error::Invalid
    }
}

pub async fn upload(
    State(app): Service,
    Extension(grant): Access,
    Path(id): Path<i64>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Result<(StatusCode, Json<Value>), Error> {
    let scopes = ["messages:send", "media:send"];
    grant.require(id, &scopes)?;
    let _permit = app.transfers.try_acquire().map_err(|_| Error::Busy)?;
    let tmp = tempfile::Builder::new()
        .prefix("upload-")
        .tempdir_in(&app.root)
        .map_err(|_| Error::Unavailable)?;
    let mut path = None;
    let mut kind = None;
    let mut caption = None;
    let mut reply = None;
    while let Some(mut field) = form.next_field().await.map_err(multipart_error)? {
        match field.name() {
            Some("file") if path.is_none() => {
                let name = field.file_name().unwrap_or("attachment.bin");
                if name.is_empty()
                    || name.len() > 200
                    || matches!(name, "." | "..")
                    || name.contains(['/', '\\'])
                    || name.chars().any(char::is_control)
                {
                    return Err(Error::Invalid);
                }
                let out = tmp.path().join(name);
                let mut dest = fs::File::create_new(&out)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let mut size = 0;
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    size += chunk.len();
                    if size > MAX_UPLOAD {
                        return Err(Error::TooLarge);
                    }
                    dest.write_all(&chunk)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                }
                if size == 0 {
                    return Err(Error::Invalid);
                }
                dest.flush().await.map_err(|_| Error::Unavailable)?;
                path = Some(out);
            }
            Some("kind" | "caption" | "reply_to") => {
                let key = field.name().unwrap_or_default().to_owned();
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    if bytes.len() + chunk.len() > 4096 {
                        return Err(Error::Invalid);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let value = String::from_utf8(bytes).map_err(|_| Error::Invalid)?;
                match key.as_str() {
                    "kind" if kind.is_none() => kind = Some(value),
                    "caption" if caption.is_none() => caption = Some(value),
                    "reply_to" if reply.is_none() => {
                        reply = Some(value.parse().map_err(|_| Error::Invalid)?)
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            _ => return Err(Error::Invalid),
        }
    }
    app.verify(auth::bearer(&headers)?)
        .await?
        .require(id, &scopes)?;
    let response = write::upload(
        app.td.as_ref(),
        id,
        &path.ok_or(Error::Invalid)?,
        kind.as_deref().unwrap_or("document"),
        caption.as_deref().unwrap_or_default(),
        reply,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}
