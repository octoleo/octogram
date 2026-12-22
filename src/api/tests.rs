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
                json!({"can_be_replied":true,"can_be_deleted_for_all_users":true,"can_be_edited":true})
            }
            "downloadFile" => {
                let path = if req["file_id"] == 33 {
                    self.file.with_file_name("cover")
                } else {
                    self.file.clone()
                };
                json!({"id":req["file_id"],"local":{"is_downloading_completed":true,"path":path}})
            }
            "sendMessage" | "editMessageText" => json!({"@type":"message","id":27,"chat_id":chat}),
            "openChat" | "closeChat" | "deleteMessages" | "setChatTitle" | "banChatMember" => {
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
