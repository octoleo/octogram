use super::*;

const SIGN: &str = "/-7/messages/18/media/sign";
const STREAM: &str = "/v1/chats/-7/messages/18/stream";

fn recording(data: &[u8]) -> Fixture {
    let f = Fixture::new("messages:read,media:read,media:sign");
    std::fs::create_dir(f.dir.path().join("files")).unwrap();
    std::fs::write(&f.mock.file, data).unwrap();
    std::fs::write(f.mock.file.with_file_name("cover"), b"cover").unwrap();
    *f.mock.message.lock().unwrap() = Some(json!({
        "id":18,"chat_id":-7,"can_be_saved":true,
        "content":{"@type":"messageAudio","audio":{
            "mime_type":"audio/mpeg",
            "audio":{"id":32,"size":data.len(),"remote":{"unique_id":"private-id"}},
            "album_cover_thumbnail":{"format":{"@type":"thumbnailFormatJpeg"},"file":{"id":33,"size":5}}
        }}
    }));
    f
}

impl Fixture {
    async fn media(&self, method: &str, url: &str, bearer: bool, range: Option<&str>) -> Response {
        let mut req = Request::builder().method(method).uri(url);
        if bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        }
        if let Some(r) = range {
            req = req.header(header::RANGE, r);
        }
        self.app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn link(&self, kind: &str) -> String {
        let response = self
            .send("POST", SIGN, &json!({"kind": kind}).to_string())
            .await;
        assert_eq!(response.status(), 200);
        let value = body(response).await;
        let url = value["url"].as_str().unwrap();
        assert!(!url.contains(&self.token));
        assert!(
            value["expires_at"].as_u64().unwrap() <= jsonwebtoken::get_current_timestamp() + 300
        );
        url.into()
    }

    fn downloads(&self) -> Vec<(i64, u64, u64)> {
        self.mock
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["@type"] == "downloadFile")
            .map(|v| {
                (
                    v["file_id"].as_i64().unwrap(),
                    v["offset"].as_u64().unwrap(),
                    v["limit"].as_u64().unwrap(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn signed_seeks_and_head_use_the_requested_bytes_only() {
    let f = recording(b"abcdefgh");
    let url = f.link("stream").await;
    assert!(url.starts_with(&format!("{STREAM}?ticket=")));
    let head = f.media("HEAD", &url, false, Some("bytes=2-3")).await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "8");
    assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
    assert!(to_bytes(head.into_body(), 0).await.unwrap().is_empty());
    for r in ["bytes=8-", "bytes=0-1,2-3"] {
        let bad = f.media("GET", &url, false, Some(r)).await;
        assert_eq!(bad.status(), 416);
        assert_eq!(bad.headers()[header::CONTENT_RANGE], "bytes */8");
        assert_eq!(body(bad).await["error"]["code"], "range_not_satisfiable");
    }
    assert!(f.downloads().is_empty());
    for (range, expected, value) in [
        ("bytes=2-4", "bytes 2-4/8", "cde"),
        ("bytes=-2", "bytes 6-7/8", "gh"),
        ("bytes=4-", "bytes 4-7/8", "efgh"),
    ] {
        let r = f.media("GET", &url, false, Some(range)).await;
        assert_eq!(r.status(), 206);
        assert_eq!(r.headers()[header::CONTENT_RANGE], expected);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "audio/mpeg");
        assert_eq!(r.headers()[header::CONTENT_DISPOSITION], "inline");
        assert_eq!(r.headers()[header::CACHE_CONTROL], "private, no-store");
        assert_eq!(to_bytes(r.into_body(), 8).await.unwrap(), value);
    }
    assert_eq!(f.downloads(), [(32, 2, 3), (32, 6, 2), (32, 4, 4)]);
}

#[tokio::test]
async fn ticket_cannot_switch_route_file_or_authority() {
    let f = recording(b"song");
    let url = f.link("thumbnail").await;
    let r = f.media("GET", &url, false, None).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(to_bytes(r.into_body(), 5).await.unwrap(), "cover");
    assert_eq!(f.downloads(), [(33, 0, 5)]);
    f.mock.calls.lock().unwrap().clear();
    for invalid in [
        url.replace("/thumbnail", "/stream"),
        url.replace("/thumbnail", "/media"),
        url.replace("/thumbnail", ""),
        url.replace("/18/", "/20/"),
        url.replace("/-7/", "/-8/"),
        format!("{url}x"),
    ] {
        assert_eq!(f.media("GET", &invalid, false, None).await.status(), 401);
    }
    assert_eq!(f.media("GET", &url, true, None).await.status(), 401);
    assert_eq!(
        f.media("GET", &format!("{url}&ticket=x"), false, None)
            .await
            .status(),
        400
    );
    assert_eq!(f.media("GET", STREAM, false, None).await.status(), 401);
    assert!(f.mock.calls.lock().unwrap().is_empty());
    f.revoke();
    assert_eq!(f.media("HEAD", &url, false, None).await.status(), 401);
    assert!(f.mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn signed_access_fails_after_replacement_restriction_or_restart() {
    let f = recording(b"original");
    let url = f.link("stream").await;
    let restart = router(App::new(
        f.mock.clone(),
        Store::open(f.dir.path()).unwrap(),
        None,
        false,
        f.dir.path().to_owned(),
    ));
    let req = Request::builder().uri(&url).body(Body::empty()).unwrap();
    assert_eq!(restart.oneshot(req).await.unwrap().status(), 401);
    f.mock.message.lock().unwrap().as_mut().unwrap()["content"]["audio"]["audio"]["remote"]
        ["unique_id"] = json!("replacement");
    assert_eq!(f.media("GET", &url, false, None).await.status(), 401);
    f.mock.message.lock().unwrap().as_mut().unwrap()["can_be_saved"] = json!(false);
    assert_eq!(f.media("GET", &url, false, None).await.status(), 403);
    assert_eq!(
        f.send("POST", SIGN, r#"{"kind":"stream"}"#).await.status(),
        403
    );
    assert!(f.downloads().is_empty());
}

#[tokio::test]
async fn signing_requires_both_scopes_and_a_bounded_expiry() {
    for scopes in ["media:read", "media:sign", "messages:read"] {
        let f = Fixture::new(scopes);
        assert_eq!(
            f.send("POST", SIGN, r#"{"kind":"stream"}"#).await.status(),
            403
        );
        assert!(f.mock.calls.lock().unwrap().is_empty());
    }
    let f = recording(b"audio");
    for ttl in [0, 901] {
        let spec = json!({"kind":"stream","expires_in":ttl});
        assert_eq!(f.send("POST", SIGN, &spec.to_string()).await.status(), 400);
    }
    assert_eq!(
        f.send(
            "POST",
            "/-8/messages/18/media/sign",
            r#"{"kind":"download"}"#
        )
        .await
        .status(),
        403
    );
    assert!(f.mock.calls.lock().unwrap().is_empty());
    let link = f.link("download").await;
    let r = f.media("GET", &link, false, None).await;
    assert_eq!(r.headers()[header::CONTENT_DISPOSITION], "attachment");
    assert_eq!(to_bytes(r.into_body(), 5).await.unwrap(), "audio");
}

#[tokio::test]
async fn unknown_size_and_unsafe_type_use_safe_fallbacks() {
    let f = recording(b"file");
    {
        let mut msg = f.mock.message.lock().unwrap();
        let audio = &mut msg.as_mut().unwrap()["content"]["audio"];
        audio["audio"]["size"] = json!(0);
        audio["audio"]["expected_size"] = json!(1);
        audio["mime_type"] = json!("text/html");
        audio["album_cover_thumbnail"] = Value::Null;
    }
    let r = f.media("GET", STREAM, true, Some("bytes=2-")).await;
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert_eq!(r.headers()[header::CONTENT_DISPOSITION], "attachment");
    assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 2-3/4");
    assert_eq!(to_bytes(r.into_body(), 2).await.unwrap(), "le");
    assert_eq!(f.downloads(), [(32, 0, 0)]);
    assert_eq!(
        f.send("GET", "/-7/messages/18/thumbnail", "")
            .await
            .status(),
        404
    );
    assert_eq!(
        f.send("POST", SIGN, r#"{"kind":"thumbnail"}"#)
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn multi_chunk_stream_obeys_backpressure_and_revocation() {
    let n = 512 * 1024;
    let f = recording(&vec![1; n + 2]);
    let r = f.media("GET", STREAM, true, None).await;
    assert_eq!(r.status(), 200);
    assert_eq!(f.downloads(), [(32, 0, n as u64)]);
    assert_eq!(to_bytes(r.into_body(), n + 2).await.unwrap().len(), n + 2);
    assert_eq!(f.downloads(), [(32, 0, n as u64), (32, n as u64, 2)]);
    let mut stream = f
        .media("GET", STREAM, true, None)
        .await
        .into_body()
        .into_data_stream();
    assert_eq!(stream.next().await.unwrap().unwrap().len(), n);
    f.revoke();
    assert!(stream.next().await.unwrap().is_err());
}

#[tokio::test]
async fn an_expired_url_cannot_start_another_request_or_interrupt_an_open_read() {
    let size = 512 * 1024 + 1;
    let f = recording(&vec![7; size]);
    let response = f
        .send("POST", SIGN, r#"{"kind":"stream","expires_in":3}"#)
        .await;
    let link = body(response).await;
    let url = link["url"].as_str().unwrap();
    let r = f.media("GET", url, false, None).await;
    assert_eq!(r.status(), 200);
    let mut chunks = r.into_body().into_data_stream();
    assert_eq!(chunks.next().await.unwrap().unwrap().len(), size - 1);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(chunks.next().await.unwrap().unwrap()[..], [7]);
    assert_eq!(
        f.media("GET", url, false, Some("bytes=0-1")).await.status(),
        401
    );
    assert_eq!(f.downloads().len(), 2);
}
