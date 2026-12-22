//! Only message media routes accept a signed URL. The issuer, message and
//! selected file are checked again for every seek, even if the file is cached.
use super::{range, resolve, ticket, transfer, MediaKind};
use crate::{api::Service, Error};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
    Extension,
};
use std::io;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

const BINARY: &str = "application/octet-stream";

// Never reflect sender-supplied MIME parameters, filenames or active content.
fn content_type(kind: MediaKind, hint: Option<&str>) -> &'static str {
    if kind == MediaKind::Download {
        return BINARY;
    }
    let mime = hint
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => "audio/mpeg",
        "audio/ogg" | "application/ogg" | "audio/opus" => "audio/ogg",
        "audio/mp4" | "audio/x-m4a" => "audio/mp4",
        "audio/wav" | "audio/x-wav" => "audio/wav",
        "audio/aac" => "audio/aac",
        "audio/flac" | "audio/x-flac" => "audio/flac",
        "audio/webm" => "audio/webm",
        "video/mp4" => "video/mp4",
        "video/webm" => "video/webm",
        "video/ogg" => "video/ogg",
        "video/quicktime" => "video/quicktime",
        "image/jpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        _ => BINARY,
    }
}

pub(crate) async fn deliver(
    State(app): Service,
    Extension(kind): Extension<MediaKind>,
    Path((chat, mid)): Path<(i64, i64)>,
    Query(query): Query<ticket::Query>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let permission = ticket::Permission::authorize(&app, &headers, query, chat, mid, kind).await?;
    if !app.td.is_ready() {
        return Err(Error::Unavailable);
    }
    let permit = app
        .transfers
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::Busy)?;
    let file = resolve(&app, chat, mid, kind).await?;
    permission.verify_asset(&file)?;
    let mime = content_type(kind, file.mime.as_deref());
    // An estimated Telegram size must never become a Content-Length.
    let (mut local, size) = match file.size {
        Some(n) => (None, n),
        None => {
            let (input, size) = transfer::complete(&app, file.file_id).await?;
            (Some(input), size)
        }
    };
    let selected = match range::parse(&method, &headers, size) {
        Ok(value) => value,
        Err(()) => {
            permission.check(&app).await?;
            return Ok(range::unsatisfiable(size));
        }
    };
    let mut response = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, mime)
        .header(
            header::CONTENT_DISPOSITION,
            if mime == BINARY {
                "attachment"
            } else {
                "inline"
            },
        )
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        )
        .header(header::REFERRER_POLICY, "no-referrer");
    if let Some(span) = &selected {
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{size}", span.start, span.end - 1),
        );
    }
    let span = selected.unwrap_or(0..size);
    let length = span.end - span.start;
    response = response.header(header::CONTENT_LENGTH, length);

    let body = if method == Method::HEAD || length == 0 {
        permission.check(&app).await?;
        Body::empty()
    } else {
        // Do the first read before committing headers. Later chunks are
        // requested only as the HTTP consumer drains the body. Dropping the
        // response also releases the transfer permit and stops further reads.
        let mut offset = span.start;
        if let Some(input) = &mut local {
            input
                .seek(SeekFrom::Start(offset))
                .await
                .map_err(|_| Error::Upstream)?;
        }
        let first = read(&app, &mut local, file.file_id, offset, length).await?;
        permission.check(&app).await?;
        let stream = async_stream::stream! {
            let _permit = permit;
            offset += first.len() as u64;
            yield Ok(first);
            while offset < span.end {
                let Ok(chunk) = read(&app, &mut local, file.file_id, offset, span.end - offset).await else {
                        yield Err(io::Error::other("media transfer failed"));
                    break;
                };
                if permission.check(&app).await.is_err() {
                        yield Err(io::Error::other("media access ended"));
                    break;
                };
                offset += chunk.len() as u64;
                yield Ok(chunk);
            }
        };
        Body::from_stream(stream)
    };
    response.body(body).map_err(|_| Error::Unavailable)
}

async fn read(
    app: &crate::api::App,
    local: &mut Option<tokio::fs::File>,
    file_id: i64,
    offset: u64,
    remaining: u64,
) -> Result<axum::body::Bytes, Error> {
    let len = remaining.min(transfer::CHUNK_SIZE);
    if let Some(input) = local {
        let mut data = vec![0u8; len as usize];
        input
            .read_exact(&mut data)
            .await
            .map_err(|_| Error::Upstream)?;
        Ok(data.into())
    } else {
        transfer::chunk(app, file_id, offset, len).await
    }
}
