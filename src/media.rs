//! Files are resolved from an authorized chat and message, never from a
//! client-supplied TDLib file ID, server path, URL or forwarded reference.
use crate::{
    api::{Access, App, Service},
    auth, read, sponsor, write, Error,
};
use axum::{
    body::Body,
    extract::{Multipart, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::Value;
use tokio::{fs, io::AsyncWriteExt};
use tokio_util::io::ReaderStream;

mod delivery;
mod range;
mod ticket;
mod transfer;
pub(crate) use delivery::deliver;
pub(crate) use ticket::sign;

#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MediaKind {
    Download,
    Stream,
    Thumbnail,
}

impl MediaKind {
    pub(crate) fn path(self, id: i64, mid: i64) -> String {
        let suffix = match self {
            Self::Download => "media",
            Self::Stream => "stream",
            Self::Thumbnail => "thumbnail",
        };
        match crate::managed::worker_name() {
            Some(account) => format!("/v1/accounts/{account}/chats/{id}/messages/{mid}/{suffix}"),
            None => format!("/v1/chats/{id}/messages/{mid}/{suffix}"),
        }
    }
}

pub const MAX_UPLOAD: usize = 50 * 1024 * 1024;

async fn resolve(
    app: &App,
    chat: i64,
    mid: i64,
    kind: MediaKind,
) -> Result<read::Rendition, Error> {
    let raw = read::raw_message(app.td.as_ref(), chat, mid).await?;
    if read::restricted(&raw) {
        return Err(Error::Forbidden);
    }
    read::rendition(&raw, kind).ok_or(Error::NotFound)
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
    let (input, size) = transfer::complete(&app, file).await?;
    app.verify(auth::bearer(&headers)?)
        .await?
        .require(id, &["media:read"])?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_DISPOSITION, "attachment".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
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
    app: Service,
    grant: Access,
    path: Path<i64>,
    headers: HeaderMap,
    form: Multipart,
) -> Result<(StatusCode, Json<Value>), Error> {
    publish_files(app, grant, path, headers, form, false).await
}

pub async fn album(
    app: Service,
    grant: Access,
    path: Path<i64>,
    headers: HeaderMap,
    form: Multipart,
) -> Result<(StatusCode, Json<Value>), Error> {
    publish_files(app, grant, path, headers, form, true).await
}

async fn publish_files(
    State(app): Service,
    Extension(grant): Access,
    Path(id): Path<i64>,
    headers: HeaderMap,
    mut form: Multipart,
    album: bool,
) -> Result<(StatusCode, Json<Value>), Error> {
    let scopes = ["messages:send", "media:send"];
    grant.require(id, &scopes)?;
    let _permit = app.transfers.try_acquire().map_err(|_| Error::Busy)?;
    let tmp = tempfile::Builder::new()
        .prefix("upload-")
        .tempdir_in(&app.root)
        .map_err(|_| Error::Unavailable)?;
    let mut paths = Vec::new();
    let mut total = 0;
    let max_files = if album { 10 } else { 1 };
    let mut upload = write::Upload::default();
    while let Some(mut field) = form.next_field().await.map_err(multipart_error)? {
        match field.name() {
            Some("file") if paths.len() < max_files => {
                let name = field.file_name().unwrap_or("attachment.bin");
                if name.is_empty()
                    || name.len() > 200
                    || matches!(name, "." | "..")
                    || name.contains(['/', '\\'])
                    || name.chars().any(char::is_control)
                {
                    return Err(Error::Invalid);
                }
                // Preserve the original filename even for duplicate names in an album.
                let folder = tmp.path().join(paths.len().to_string());
                fs::create_dir(&folder)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let out = folder.join(name);
                let mut dest = fs::File::create_new(&out)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let mut size = 0;
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    size += chunk.len();
                    total += chunk.len();
                    if total > MAX_UPLOAD {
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
                paths.push(out);
            }
            Some("kind" | "caption" | "reply_to" | "topic_id" | "options") => {
                let key = field.name().unwrap_or_default().to_owned();
                let limit = if album && key == "options" {
                    48 * 1024
                } else {
                    4096
                };
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    if bytes.len() + chunk.len() > limit {
                        return Err(Error::Invalid);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let value = String::from_utf8(bytes).map_err(|_| Error::Invalid)?;
                let slot = match key.as_str() {
                    "kind" if !album => &mut upload.kind,
                    "caption" if !album => &mut upload.caption,
                    "reply_to" => &mut upload.reply_to,
                    "topic_id" => &mut upload.topic_id,
                    "options" => &mut upload.options,
                    _ => return Err(Error::Invalid),
                };
                if slot.replace(value).is_some() {
                    return Err(Error::Invalid);
                }
            }
            _ => return Err(Error::Invalid),
        }
    }
    app.verify(auth::bearer(&headers)?)
        .await?
        .require(id, &scopes)?;
    let response = if album {
        write::album(app.td.as_ref(), id, &paths, upload).await?
    } else {
        write::upload(
            app.td.as_ref(),
            id,
            paths.first().ok_or(Error::Invalid)?,
            upload,
        )
        .await?
    };
    Ok((StatusCode::CREATED, Json(response)))
}
