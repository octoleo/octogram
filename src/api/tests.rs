use super::*;
use crate::access::TokenCommand;
use axum::{
    body::{to_bytes, Body},
    http::Method,
};
use std::{
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;
use tower::ServiceExt;

mod playback;

struct Mock {
    calls: Mutex<Vec<Value>>,
    updates: broadcast::Sender<Value>,
    file: PathBuf,
    message: Mutex<Option<Value>>,
}

#[async_trait::async_trait]
impl Telegram for Mock {
    async fn request(&self, req: Value) -> anyhow::Result<Value> {
        self.calls.lock().unwrap().push(req.clone());
        let chat = req["chat_id"].as_i64().unwrap_or_default();
        let result = match req["@type"].as_str().unwrap() {
            "getChat" => {
                json!({"id":chat,"title":"Feed","type":{"@type":"chatTypeSupergroup","is_channel":true},"last_message":"private"})
            }
            "getChatHistory" => {
                json!({"messages":[{"id":27,"chat_id":chat,"can_be_saved":true,"content":{"@type":"messageText","text":{"text":"hello"}}}]})
            }
            "getMessage" => {
                if let Some(message) = self.message.lock().unwrap().clone() {
                    return Ok(message);
                }
                json!({"id":req["message_id"],"chat_id":chat,"can_be_saved":req["message_id"]!=19,"content":{"@type":"messageAudio","audio":{"audio":{"id":32}}}})
            }
            "getMessageProperties" => {
                json!({"can_be_replied":true,"can_be_copied":true,"can_be_forwarded":true,"can_be_deleted_for_all_users":true,"can_be_edited":true})
            }
            "downloadFile" => {
                let path = if req["file_id"] == 33 {
                    self.file.with_file_name("cover")
                } else {
                    self.file.clone()
                };
                json!({"id":req["file_id"],"local":{"is_downloading_completed":true,"path":path}})
            }
            "sendMessageAlbum" => json!({"@type":"messages","messages":[
                {"@type":"message","id":28,"chat_id":chat},
                {"@type":"message","id":29,"chat_id":chat}
            ]}),
            "sendMessage" | "editMessageText" => json!({"@type":"message","id":27,"chat_id":chat}),
            "viewMessages" | "openChat" | "closeChat" | "deleteMessages" | "setChatTitle"
            | "banChatMember" => {
                json!({"@type":"ok"})
            }
            _ => json!({"@type":"error","code":400,"message":"privileged details"}),
        };
        Ok(result)
    }
    fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.updates.subscribe()
    }
}

struct Fixture {
    app: Router,
    mock: Arc<Mock>,
    token: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(scopes: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        crate::config::pin_account(dir.path(), 7).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let token = store
            .issue(
                "feed",
                vec![-7],
                scopes.split(',').map(str::to_owned).collect(),
                expires,
            )
            .unwrap();
        let file = dir.path().join("files/test");
        let mock = Arc::new(Mock {
            calls: Mutex::new(Vec::new()),
            updates: broadcast::channel(16).0,
            file,
            message: Mutex::new(None),
        });
        let app = router(App::new(
            mock.clone(),
            store,
            None,
            false,
            dir.path().to_owned(),
        ));
        Self {
            app,
            mock,
            token,
            dir,
        }
    }

    fn revoke(&self) {
        Store::open(self.dir.path())
            .unwrap()
            .run(TokenCommand::Revoke { id: 1 })
            .unwrap();
    }

    async fn send(&self, method: &str, path: &str, body: &str) -> Response {
        let req = Request::builder()
            .method(method.parse::<Method>().unwrap())
            .uri(format!("/v1/chats{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(
                header::CONTENT_TYPE,
                if body.starts_with("--test") {
                    "multipart/form-data; boundary=test"
                } else {
                    "application/json"
                },
            )
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }
}

async fn body(r: Response) -> Value {
    assert_eq!(r.headers()[header::CACHE_CONTROL], "private, no-store");
    serde_json::from_slice(&to_bytes(r.into_body(), 65536).await.unwrap()).unwrap()
}

#[tokio::test]
async fn cross_chat_and_read_only_denials_do_not_reach_telegram() {
    let f = Fixture::new("messages:read,media:read");
    for (method, path, payload) in [
        ("GET", "", ""),
        ("GET", "/-8/messages", ""),
        ("GET", "/-8/messages/27", ""),
        ("GET", "/-8/messages/27/media", ""),
        ("GET", "/-7/events", ""),
        ("POST", "/-7/messages", r#"{"text":"publish"}"#),
        ("PATCH", "/-7/messages/27", r#"{"text":"edit"}"#),
        ("DELETE", "/-7/messages/27", ""),
        ("PATCH", "/-7", r#"{"title":"rename"}"#),
        ("PATCH", "/-7/members/88", r#"{"action":"ban"}"#),
        ("POST", "/-7/sponsors/27", r#"{"action":"view"}"#),
        ("POST", "/-7/media", "--test--\r\n"),
    ] {
        let res = f.send(method, path, payload).await;
        assert_eq!(res.status(), 403, "{path}");
        assert_eq!(body(res).await["error"]["code"], "access_denied");
    }
    assert!(f.mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn lists_only_granted_chats_and_honors_external_revocation() {
    let f = Fixture::new("chats:read,messages:read");
    assert_eq!(
        body(f.send("GET", "", "").await).await,
        json!({"data":[{"id":"-7","type":"channel","title":"Feed"}]})
    );
    let page = body(f.send("GET", "/-7/messages?limit=2", "").await).await;
    assert_eq!(page["data"][0]["text"], "hello");
    assert_eq!(page["next_before"], "27");
    f.revoke();
    assert_eq!(f.send("GET", "/-7/messages", "").await.status(), 401);
    assert_eq!(f.mock.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejections_across_routes_are_throttled_before_authorization() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let f = Fixture::new("messages:read");
    let request = |ip: &str, i: usize| {
        let (uri, expected) = match i % 3 {
            0 => ("/v1/chats/-7/messages/18/stream?ticket=invalid", 401),
            1 => ("/v1/chats/-8/messages", 403),
            _ => ("/v1/chats/-7/messages", 401),
        };
        let mut req = Request::get(uri)
            .header("x-forwarded-for", format!("192.0.2.{i}"))
            .extension(ConnectInfo(SocketAddr::new(
                ip.parse().unwrap(),
                3000 + i as u16,
            )));
        if expected == 403 {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", f.token));
        }
        (req.body(Body::empty()).unwrap(), expected)
    };
    for i in 0..48 {
        let (req, expected) = request("192.0.2.1", i);
        let res = f.app.clone().oneshot(req).await.unwrap();
        if res.status() == 429 {
            assert_eq!(res.headers()[header::RETRY_AFTER], "1");
            assert_eq!(body(res).await["error"]["code"], "rate_limited");
            let (other, _) = request("192.0.2.2", 0);
            assert_eq!(f.app.clone().oneshot(other).await.unwrap().status(), 401);
            assert!(f.mock.calls.lock().unwrap().is_empty());
            return;
        }
        assert_eq!(res.status(), expected);
    }
    panic!("authorization failures did not trigger throttling");
}

#[tokio::test]
async fn invalid_bearer_or_unexpected_parameters_never_reach_telegram() {
    let f = Fixture::new("messages:read");
    for header_count in [0, 2] {
        let mut req = Request::builder().uri("/v1/chats/-7/messages");
        for _ in 0..header_count {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", f.token));
        }
        let r = f
            .app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        assert!(r.headers().contains_key(header::WWW_AUTHENTICATE));
    }
    for path in [
        "/-7/messages?limit=101",
        "/-7/messages?chat_id=-9",
        "/-7/messages?before=-2",
        "/secret/messages",
    ] {
        let res = f.send("GET", path, "").await;
        assert_eq!(res.status(), 400);
        assert_eq!(body(res).await["error"]["code"], "invalid_request");
    }
    assert!(f.mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn files_are_bound_to_message_and_private_storage() {
    let f = Fixture::new("media:read");
    std::fs::create_dir(f.dir.path().join("files")).unwrap();
    let outside = f.dir.path().join("credentials.json");
    std::fs::write(&outside, b"private").unwrap();
    std::os::unix::fs::symlink(outside, &f.mock.file).unwrap();
    assert_eq!(
        f.send("GET", "/-7/messages/18/media", "").await.status(),
        403
    );
    std::fs::remove_file(&f.mock.file).unwrap();
    std::fs::write(&f.mock.file, b"audio").unwrap();
    assert_eq!(
        f.send("GET", "/-7/messages/19/media", "").await.status(),
        403
    );
    let res = f.send("GET", "/-7/messages/18/media", "").await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()[header::CONTENT_DISPOSITION], "attachment");
    assert_eq!(
        to_bytes(res.into_body(), 100).await.unwrap().as_ref(),
        b"audio"
    );
}

#[tokio::test]
async fn scoped_writes_and_file_cleanup() {
    let f = Fixture::new("messages:send,media:send,messages:edit,messages:delete,chats:manage");
    for (method, path, payload, status) in [
        (
            "POST",
            "/-7/messages",
            r#"{"text":"publish","reply_to":"20"}"#,
            201,
        ),
        ("PATCH", "/-7/messages/27", r#"{"text":"edit"}"#, 200),
        ("DELETE", "/-7/messages/27", "", 204),
        ("PATCH", "/-7", r#"{"title":"rename"}"#, 204),
        ("GET", "/-7/messages/27", "", 403),
        ("POST", "/-8/messages", r#"{"text":"cross-chat"}"#, 403),
    ] {
        assert_eq!(
            f.send(method, path, payload).await.status(),
            status,
            "{method} {path}"
        );
    }
    let form="--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n\r\nfile data\r\n--test--\r\n";
    assert_eq!(
        f.send("POST", "/-7/media", &form.replace("test.txt", "../file"))
            .await
            .status(),
        400
    );
    assert_eq!(f.send("POST", "/-7/media", form).await.status(), 201);
    assert!(std::fs::read_dir(f.dir.path()).unwrap().all(|file| !file
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("upload-")));
    let members = Fixture::new("members:manage");
    assert_eq!(
        members
            .send("PATCH", "/-7/members/88", r#"{"action":"ban"}"#)
            .await
            .status(),
        403
    );
    assert!(members.mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn event_stream_filters_unrelated_chats_and_rechecks_access() {
    let f = Fixture::new("messages:read,events:read");
    let r = f.send("GET", "/-7/events", "").await;
    assert_eq!(r.status(), 200);
    let mut stream = r.into_body().into_data_stream();
    for chat in [-8, -7] {
        f.mock.updates.send(json!({"@type":"updateNewMessage","message":{"chat_id":chat,"id":8,"content":"private"}})).unwrap();
    }
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let event = std::str::from_utf8(&first).unwrap();
    assert!(event.contains(r#""chat_id":"-7""#));
    assert!(!event.contains("private"));
    f.revoke();
    f.mock
        .updates
        .send(json!({"@type":"updateMessageEdited","chat_id":-7,"message_id":8}))
        .unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .is_none());
    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), async {
        while f.mock.calls.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *f.mock.calls.lock().unwrap(),
        vec![
            json!({"@type":"openChat","chat_id":-7}),
            json!({"@type":"closeChat","chat_id":-7}),
        ]
    );
}

#[tokio::test]
async fn forwarding_checks_source_destination_and_protection_before_send() {
    let limited = Fixture::new("messages:read,messages:send,media:read,media:send");
    let request = r#"{"from_chat_id":"-7","message_id":"18"}"#;
    assert_eq!(
        limited.send("POST", "/-7/forwards", request).await.status(),
        403
    );
    assert!(limited.mock.calls.lock().unwrap().is_empty());
    let f = Fixture::new("messages:read,messages:send,media:read,media:send,messages:forward");
    assert_eq!(f.send("POST", "/-8/forwards", request).await.status(), 403);
    assert_eq!(
        f.send("POST", "/-7/forwards", &request.replace("-7", "-8"))
            .await
            .status(),
        403
    );
    assert_eq!(
        f.send(
            "POST",
            "/-7/forwards",
            r#"{"from_chat_id":"-8","story_id":"1"}"#
        )
        .await
        .status(),
        403
    );
    assert!(f.mock.calls.lock().unwrap().is_empty());
    assert_eq!(
        f.send("POST", "/-7/forwards", &request.replace("18", "19"))
            .await
            .status(),
        403
    );
    assert!(f
        .mock
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call["@type"] != "sendMessage"));
    assert_eq!(f.send("POST", "/-7/forwards", request).await.status(), 201);
    let calls = f.mock.calls.lock().unwrap();
    let content = &calls.last().unwrap()["input_message_content"];
    assert_eq!(content["@type"], "inputMessageForwarded");
    assert_eq!(content["from_chat_id"], -7);
    assert_eq!(content["message_id"], 18);
}

#[tokio::test]
async fn bot_is_disabled_by_default_and_never_an_implicit_fallback() {
    let msg = r#"{"method":"sendMessage","params":{"text":"Review","reply_markup":{"inline_keyboard":[[{"text":"OK","callback_data":"ok"}]]}}}"#;
    let f = Fixture::new("messages:send");
    assert_eq!(f.send("POST", "/-7/bot-messages", msg).await.status(), 403);
    let bot = Fixture::new("messages:send,bots:send");
    assert_eq!(
        bot.send("POST", "/-8/bot-messages", msg).await.status(),
        403
    );
    assert_eq!(
        bot.send("POST", "/-7/bot-messages", msg).await.status(),
        503
    );
    assert!(bot.mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn album_route_matches_file_order_authorizes_and_cleans_up() {
    let form = concat!(
        "--test\r\nContent-Disposition: form-data; name=\"options\"\r\n\r\n",
        r#"{"items":[{"kind":"document","caption":"First"},{"kind":"document"}]}"#,
        "\r\n--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n\r\nA",
        "\r\n--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n\r\nB",
        "\r\n--test--\r\n"
    );
    for scope in ["messages:send", "media:send"] {
        let denied = Fixture::new(scope);
        assert_eq!(denied.send("POST", "/-7/albums", form).await.status(), 403);
        assert!(denied.mock.calls.lock().unwrap().is_empty());
    }
    let f = Fixture::new("messages:send,media:send");
    assert_eq!(f.send("POST", "/-8/albums", form).await.status(), 403);
    assert_eq!(
        f.send("POST", "/-7/albums", &form.replacen("document", "audio", 1))
            .await
            .status(),
        400
    );
    let res = f.send("POST", "/-7/albums", form).await;
    assert_eq!(res.status(), 201);
    assert_eq!(body(res).await, json!({"chat_id":"-7","ids":["28","29"]}));
    let calls = f.mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let items = &calls[0]["input_message_contents"];
    assert_eq!(items[0]["caption"]["text"], "First");
    assert_ne!(
        items[0]["document"]["document"]["path"],
        items[1]["document"]["document"]["path"]
    );
    for item in items.as_array().unwrap() {
        let path = item["document"]["document"]["path"].as_str().unwrap();
        assert!(!std::path::Path::new(path).exists());
    }
}

#[tokio::test]
async fn reporting_visible_messages_is_explicit_and_chat_scoped() {
    let body = r#"{"message_ids":["27"]}"#;
    for scopes in ["messages:read", "messages:view"] {
        let f = Fixture::new(scopes);
        assert_eq!(f.send("POST", "/-7/viewed", body).await.status(), 403);
        assert!(f.mock.calls.lock().unwrap().is_empty());
    }
    let f = Fixture::new("messages:read,messages:view");
    assert_eq!(f.send("POST", "/-8/viewed", body).await.status(), 403);
    for bad in [
        r#"{"message_ids":[]}"#,
        r#"{"message_ids":["0"]}"#,
        r#"{"message_ids":["1","1"]}"#,
    ] {
        assert_eq!(f.send("POST", "/-7/viewed", bad).await.status(), 400);
    }
    assert!(f.mock.calls.lock().unwrap().is_empty());
    assert_eq!(f.send("POST", "/-7/viewed", body).await.status(), 204);
    assert_eq!(
        f.mock.calls.lock().unwrap().as_slice(),
        &[json!({
            "@type":"viewMessages","chat_id":-7,"message_ids":[27],
            "source":{"@type":"messageSourceChatHistory"},"force_read":true
        })]
    );
}
