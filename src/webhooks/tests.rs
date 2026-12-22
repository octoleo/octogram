use super::*;
use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicUsize, Ordering},
};

#[test]
fn private_atomic_configuration_and_redacted_listing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(FILE);
    assert!(load(dir.path())?.is_empty());
    let input=br#"[{"name":"news","chat":-7,"url":"https://example.org/private-path","bearer":"receiver-token","secret":"0123456789abcdef0123456789abcdef"}]"#;
    configure(dir.path(), input)?;
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    let original = load(dir.path())?.remove(0);
    let listing = original.summary().to_string();
    for secret in ["private-path", "receiver-token", "0123456789abcdef"] {
        assert!(!listing.contains(secret));
    }
    let mut changed = original.clone();
    changed.bearer = Some("rotated".into());
    assert_eq!(changed.key(), original.key());
    changed.payload = Payload::Message;
    assert_ne!(changed.key(), original.key());
    for bad in [
        r#"[{"name":"x","chat":0,"url":"https://example.org"}]"#,
        r#"[{"name":"x","chat":-7,"url":"https://example.org","secret":"short"}]"#,
        r#"[{"name":"x","chat":-7,"url":"https://example.org","bearer":"bad\ntoken"}]"#,
        r#"[{"name":"x","chat":-7,"url":"https://example.org","events":["unknown"]}]"#,
        r#"[{"name":"x","chat":-7,"url":"https://example.org"},{"name":"x","chat":-8,"url":"https://example.net"}]"#,
        r#"[{"name":"x","chat":-7,"url":"http://127.0.0.1"}]"#,
        r#"[{"name":"x","chat":-7,"url":"https://example.org","unknown":true}]"#,
    ] {
        assert!(configure(dir.path(), bad.as_bytes()).is_err());
        assert_eq!(std::fs::read(&path)?, input);
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    assert!(load(dir.path()).is_err());
    Ok(())
}

#[derive(Default)]
struct Fixture(AtomicUsize);

#[async_trait::async_trait]
impl Telegram for Fixture {
    async fn request(&self, req: Value) -> Result<Value> {
        self.0.fetch_add(1, Ordering::Relaxed);
        match req["@type"].as_str() {
            Some("getFullRichMessage") if req["chat_id"] == -7 && req["message_id"] == 42 => {
                Ok(json!({"@type":"richMessage","is_full":true,"blocks":[{
                    "@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"complete"}
                }]}))
            }
            Some("getMessage") if req["chat_id"] == -7 && req["message_id"] == 42 => Ok(message()),
            Some("getUser") => Ok(json!({"id":7,"first_name":"Reader","phone_number":"private"})),
            _ => anyhow::bail!("unexpected request"),
        }
    }
    fn subscribe(&self) -> broadcast::Receiver<Value> {
        unreachable!()
    }
}

fn message() -> Value {
    json!({"@type":"message","id":42,"chat_id":-7,"can_be_saved":true,"is_outgoing":false,
        "sender_id":{"@type":"messageSenderUser","user_id":7},
        "content":{"@type":"messageText","text":{"text":"hello"}}})
}

#[tokio::test]
async fn fanout_filters_chat_direction_and_events_and_reuses_the_read_model() {
    let td = Fixture::default();
    let hooks=parse(br#"[
        {"name":"metadata","chat":-7,"url":"https://example.org"},
        {"name":"full","chat":-7,"url":"https://example.org/2","payload":"message","events":["new","edited","deleted"]},
        {"name":"copy","chat":-7,"url":"https://example.org/3","payload":"message","include_outgoing":true},
        {"name":"other","chat":-8,"url":"https://example.org/4","payload":"message"}
    ]"#).unwrap();
    let mut update = json!({"@type":"updateNewMessage","message":message()});
    let items = deliveries(&td, -7, &hooks, &update).await;
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[0].1,
        json!({"type":"new","chat_id":"-7","message_ids":["42"]})
    );
    assert_eq!(items[1].1, items[2].1);
    assert_eq!(td.0.load(Ordering::Relaxed), 1);
    assert_eq!(
        items[1].1["message"],
        read::message(&td, -7, 42).await.unwrap()
    );
    assert!(!items[1].1.to_string().contains("private"));
    assert!(deliveries(&td, -8, &hooks, &update).await.is_empty());
    update["message"]["can_be_saved"] = json!(false);
    update["message"]["is_outgoing"] = json!(true);
    let items = deliveries(&td, -7, &hooks, &update).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0.name, "copy");
    assert_eq!(items[0].1["message"]["type"], "restricted");
    assert!(!items[0].1.to_string().contains("hello"));
    update["message"]["sending_state"] = json!({"@type":"messageSendingStatePending"});
    assert!(deliveries(&td, -7, &hooks, &update).await.is_empty());
}

#[tokio::test]
async fn edits_deletes_and_unavailable_content_do_not_leak_raw_updates() {
    let td = Fixture::default();
    let mut hook = test_hook();
    hook.payload = Payload::Message;
    hook.events = vec!["edited".into(), "deleted".into()];
    let hooks = [hook];
    let mut edit =
        json!({"@type":"updateMessageEdited","chat_id":-7,"message_id":42,"raw":"private"});
    let items = deliveries(&td, -7, &hooks, &edit).await;
    assert_eq!(items[0].1["message"]["text"], "hello");
    edit["message_id"] = json!(44);
    let items = deliveries(&td, -7, &hooks, &edit).await;
    assert_eq!(items[0].1["message_unavailable"], true);
    assert!(!items[0].1.to_string().contains("private"));
    let mut delete = json!({"@type":"updateDeleteMessages","chat_id":-7,"message_ids":[42,43],"from_cache":false});
    let items = deliveries(&td, -7, &hooks, &delete).await;
    assert_eq!(
        items[0].1,
        json!({"type":"deleted","chat_id":"-7","message_ids":["42","43"]})
    );
    delete["from_cache"] = json!(true);
    assert!(deliveries(&td, -7, &hooks, &delete).await.is_empty());
}

struct StreamFixture {
    updates: broadcast::Sender<Value>,
    closed: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Telegram for StreamFixture {
    async fn request(&self, request: Value) -> Result<Value> {
        assert_eq!(request["chat_id"], -7);
        match request["@type"].as_str() {
            Some("getChat") => Ok(json!({"id":-7,"type":{"@type":"chatTypeBasicGroup"}})),
            Some("openChat") => {
                // Updates can arrive before TDLib acknowledges openChat.
                self.updates
                    .send(json!({"@type":"updateNewMessage","message":{"id":22,"chat_id":-8}}))?;
                let mut raw = message();
                raw["sender_id"] = Value::Null;
                self.updates
                    .send(json!({"@type":"updateNewMessage","message":raw}))?;
                Ok(json!({"@type":"ok"}))
            }
            Some("closeChat") => {
                self.closed.notify_one();
                Ok(json!({"@type":"ok"}))
            }
            _ => anyhow::bail!("unexpected TDLib request"),
        }
    }
    fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.updates.subscribe()
    }
}

#[tokio::test]
async fn one_chat_lease_routes_only_matching_updates_to_independent_queues() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let td = Arc::new(StreamFixture {
        updates: broadcast::channel(8).0,
        closed: tokio::sync::Notify::new(),
    });
    let mut full = test_hook();
    full.name = "complete".into();
    full.payload = Payload::Message;
    let hooks = vec![test_hook(), full];
    let outbox = Arc::new(outbox::Outbox::offline(dir.path(), &hooks)?);
    let (sender, rx) = broadcast::channel(8);
    let mut monitor = Monitor {
        updates: Some(td.subscribe()),
        groups: BTreeMap::from([(-7, sender)]),
        workers: tokio::task::JoinSet::new(),
    };
    monitor
        .workers
        .spawn(watch_chat(td.clone(), -7, hooks, outbox, rx));
    let job = tokio::spawn(monitor.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if outbox::status(dir.path()).unwrap()["pending"] == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    job.abort();
    tokio::time::timeout(Duration::from_secs(2), td.closed.notified()).await?;
    let db = rusqlite::Connection::open(dir.path().join("webhooks.sqlite3"))?;
    let mut statement = db.prepare("SELECT body FROM jobs ORDER BY id")?;
    let payloads = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))?
        .map(|body| Ok(serde_json::from_slice::<Value>(&body?)?))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(
        payloads[0],
        json!({"type":"new","chat_id":"-7","message_ids":["42"]})
    );
    assert_eq!(payloads[1]["message"]["text"], "hello");
    Ok(())
}

#[tokio::test]
async fn partial_rich_content_is_expanded_only_for_visible_full_deliveries() {
    let td = Fixture::default();
    let mut update = json!({"@type":"updateNewMessage","message":message()});
    update["message"]["sender_id"] = Value::Null;
    update["message"]["content"] =
        json!({"@type":"messageRichMessage","message":{"is_full":false,"blocks":[]}});
    let mut hooks = [test_hook()];
    let event = deliveries(&td, -7, &hooks, &update).await;
    assert!(event[0].1.get("message").is_none());
    assert_eq!(td.0.load(Ordering::Relaxed), 0);
    hooks[0].payload = Payload::Message;
    let full = deliveries(&td, -7, &hooks, &update).await;
    assert_eq!(full[0].1["message"]["text"], "complete");
    update["message"]["can_be_saved"] = json!(false);
    let redacted = deliveries(&td, -7, &hooks, &update).await;
    assert_eq!(redacted[0].1["message"]["type"], "restricted");
    assert_eq!(td.0.load(Ordering::Relaxed), 1);
    update["message"] = message();
    update["message"]["content"]["text"]["text"] = json!("x".repeat(outbox::MAX_PAYLOAD));
    let big = deliveries(&td, -7, &hooks, &update).await;
    assert_eq!(big[0].1["message_unavailable"], true);
    assert_eq!(big[0].1["message_ids"], json!(["42"]));
    assert!(big[0].1.get("message").is_none());
}
