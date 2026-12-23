//! TDLib makes one user download request active per file. A different offset
//! cancels a pending request, so serialize only the cache operation, never the
//! lifetime of the HTTP response. The lock table has a fixed memory cost.
use crate::{api::App, call, Error};
use axum::body::Bytes;
use serde_json::json;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};

pub(super) const CHUNK_SIZE: u64 = 512 * 1024;

fn file_lock(app: &App, file_id: i64) -> &tokio::sync::Mutex<()> {
    &app.file_locks[file_id as usize % app.file_locks.len()]
}

/// Sponsored media and files without a known size require a
/// complete local copy. In TDLib a zero limit means download the entire file.
pub(super) async fn complete(app: &App, file_id: i64) -> Result<(File, u64), Error> {
    let _guard = file_lock(app, file_id).lock().await;
    download(app, file_id, 0, 0).await
}

/// Fetch exactly the requested interval and leave subsequent reads to the
/// caller. In particular, seeking near EOF must not fetch the preceding bytes.
pub(super) async fn chunk(
    app: &App,
    file_id: i64,
    offset: u64,
    length: u64,
) -> Result<Bytes, Error> {
    if !(1..=CHUNK_SIZE).contains(&length) || offset >= (1 << 53) - length {
        return Err(Error::Invalid);
    }
    let _guard = file_lock(app, file_id).lock().await;
    let (mut input, _) = download(app, file_id, offset, length).await?;
    input
        .seek(SeekFrom::Start(offset))
        .await
        .map_err(|_| Error::Upstream)?;
    let mut bytes = vec![0; length as usize];
    input
        .read_exact(&mut bytes)
        .await
        .map_err(|_| Error::Upstream)?;
    Ok(bytes.into())
}

async fn download(app: &App, file_id: i64, offset: u64, limit: u64) -> Result<(File, u64), Error> {
    let result = call(
        app.td.as_ref(),
        json!({
            "@type":"downloadFile", "file_id":file_id, "priority":16,
            "offset":offset, "limit":limit, "synchronous":true
        }),
    )
    .await?;
    let local = &result["local"];
    if result["id"] != file_id {
        return Err(Error::Upstream);
    }
    let complete = local["is_downloading_completed"]
        .as_bool()
        .ok_or(Error::Upstream)?;
    let end = offset + limit;
    if !complete {
        // The cache can be sparse. Neither the on-disk length nor TDLib's
        // downloaded_size says which bytes can safely be served.
        let start = local["download_offset"].as_u64().ok_or(Error::Upstream)?;
        let prefix = local["downloaded_prefix_size"]
            .as_u64()
            .ok_or(Error::Upstream)?;
        if limit == 0 || start > offset || prefix < end - start {
            return Err(Error::Upstream);
        }
    }
    let path = fs::canonicalize(local["path"].as_str().ok_or(Error::Upstream)?)
        .await
        .map_err(|_| Error::Upstream)?;
    // TDLib classifies thumbnails as secure files. By default it stores
    // those in the database directory's dedicated thumbnail and temp caches.
    let thumbnail_cache = app
        .root
        .join(if complete { "db/thumbnails" } else { "db/temp" });
    if !path.starts_with(app.root.join("files")) && path.parent() != Some(&thumbnail_cache) {
        return Err(Error::Forbidden);
    }
    let input = File::open(path).await.map_err(|_| Error::Upstream)?;
    let meta = input.metadata().await.map_err(|_| Error::Upstream)?;
    let size = result["size"].as_u64().unwrap_or_default();
    if !meta.is_file()
        || meta.len() < end
        || (size > 0 && (end > size || (complete && size != meta.len())))
    {
        return Err(Error::Upstream);
    }
    Ok((input, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::Store, Telegram};
    use serde_json::Value;
    use std::sync::Arc;
    use tokio::sync::broadcast;

    struct Cache {
        reply: Value,
        offset: u64,
        limit: u64,
    }

    #[async_trait::async_trait]
    impl Telegram for Cache {
        async fn request(&self, request: Value) -> anyhow::Result<Value> {
            assert_eq!(request["@type"], "downloadFile");
            assert_eq!(request["file_id"], 7);
            assert_eq!(request["synchronous"], true);
            assert_eq!(request["offset"], self.offset);
            assert_eq!(request["limit"], self.limit);
            Ok(self.reply.clone())
        }

        fn subscribe(&self) -> broadcast::Receiver<Value> {
            unreachable!()
        }
    }

    fn fixture(root: &std::path::Path, reply: Value, offset: u64, limit: u64) -> Arc<App> {
        crate::config::pin_account(root, 7).unwrap();
        App::new(
            Arc::new(Cache {
                reply,
                offset,
                limit,
            }),
            Store::open(root).unwrap(),
            None,
            false,
            root.to_owned(),
        )
    }

    #[tokio::test]
    async fn only_reads_the_verified_window_of_a_sparse_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("files/temp/7");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"....ABCD....").unwrap();
        let mut reply = json!({"id":7,"size":1000000,"local":{
            "path":path,"is_downloading_completed":false,
            "download_offset":4,"downloaded_prefix_size":4,"downloaded_size":900000
        }});
        let app = fixture(dir.path(), reply.clone(), 5, 3);
        assert_eq!(&chunk(&app, 7, 5, 3).await.unwrap()[..], b"BCD");
        for (offset, length) in [(3, 2), (5, 4)] {
            let app = fixture(dir.path(), reply.clone(), offset, length);
            assert_eq!(chunk(&app, 7, offset, length).await, Err(Error::Upstream));
        }
        let app = fixture(dir.path(), reply.clone(), 0, 0);
        assert_eq!(complete(&app, 7).await.unwrap_err(), Error::Upstream);
        let app = fixture(dir.path(), reply.clone(), 5, 3);
        std::fs::write(&path, b"....ABC").unwrap();
        assert_eq!(chunk(&app, 7, 5, 3).await, Err(Error::Upstream));
        std::fs::write(&path, b"....ABCD").unwrap();
        reply["id"] = json!(8);
        let app = fixture(dir.path(), reply, 5, 3);
        assert_eq!(chunk(&app, 7, 5, 3).await, Err(Error::Upstream));
    }

    #[tokio::test]
    async fn cached_thumbnail_uses_only_the_dedicated_cache_and_bounded_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db/thumbnails/7");
        let temp = dir.path().join("db/temp/7");
        std::fs::create_dir_all(temp.parent().unwrap()).unwrap();
        std::fs::write(&temp, b"preview").unwrap();
        let partial = json!({"id":7,"size":7,"local":{
            "path":temp,"is_downloading_completed":false,
            "download_offset":0,"downloaded_prefix_size":3
        }});
        let app = fixture(dir.path(), partial, 0, 3);
        assert_eq!(&chunk(&app, 7, 0, 3).await.unwrap()[..], b"pre");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::rename(temp, &path).unwrap();
        let reply = json!({"id":7,"size":7,"local":{"path":path,"is_downloading_completed":true}});
        let app = fixture(dir.path(), reply, 4, 3);
        assert_eq!(&chunk(&app, 7, 4, 3).await.unwrap()[..], b"iew");
        for (offset, length) in [(0, 0), (0, CHUNK_SIZE + 1), (u64::MAX, 5)] {
            assert_eq!(chunk(&app, 7, offset, length).await, Err(Error::Invalid));
        }
        std::fs::rename(&path, dir.path().join("db/private")).unwrap();
        std::os::unix::fs::symlink("../private", &path).unwrap();
        assert_eq!(chunk(&app, 7, 4, 3).await, Err(Error::Forbidden));
    }
}
