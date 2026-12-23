use super::*;
use crate::access::Chats;
use serde_json::json;
use std::sync::Mutex;
use tokio::sync::broadcast;

async fn execute(
    td: &dyn Telegram,
    grant: &Grant,
    method: &str,
    body: Value,
) -> Result<Value, Error> {
    super::execute(td, grant, method, body, async { Ok(()) }).await
}

fn grant(scopes: &[&str]) -> Grant {
    Grant {
        id: 1,
        account_id: 7,
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        chats: Chats::All,
        expires: u64::MAX,
    }
}

#[derive(Default)]
struct Mock(Mutex<Vec<Value>>);

fn message() -> Value {
    json!({"@type":"message","id":48,"chat_id":-7,"can_be_saved":true,
        "content":{"@type":"messageText","text":{"@type":"formattedText","text":"Hello"}}})
}

#[async_trait::async_trait]
impl Telegram for Mock {
    async fn request(&self, input: Value) -> anyhow::Result<Value> {
        self.0.lock().unwrap().push(input.clone());
        Ok(match input["@type"].as_str().unwrap() {
            "createNewSupergroupChat" => json!({"@type":"chat","id":-7,"title":input["title"]}),
            "createNewBasicGroupChat" => json!({"@type":"createdBasicGroupChat","chat_id":-7}),
            "createChatInviteLink" => {
                json!({"@type":"chatInviteLink","invite_link":"https://t.me/+example"})
            }
            "addChatMembers" => json!({"@type":"failedToAddMembers","failed_to_add_members":[]}),
            "getChatAvailableMessageSenders" => json!({"@type":"chatMessageSenders","senders":[{
                "@type":"chatMessageSender","sender":{"@type":"messageSenderChat","chat_id":-20}
            }]}),
            "setChatMessageSender"
            | "setChatMemberStatus"
            | "addMessageReaction"
            | "setPollAnswer"
            | "stopPoll" => json!({"@type":"ok"}),
            "sendMessage" | "editMessageText" => message(),
            "forwardMessages" | "sendMessageAlbum" => {
                json!({"@type":"messages","messages":[message()]})
            }
            "getMessages" => {
                let mut rows = vec![];
                for id in input["message_ids"].as_array().unwrap() {
                    let mut raw = message();
                    raw["chat_id"] = input["chat_id"].clone();
                    raw["id"] = id.clone();
                    match id.as_i64().unwrap() {
                        49 => raw["auto_delete_in"] = json!(2.0),
                        50 => raw["forward_info"] = json!({"origin":{"sender_user_id":777000}}),
                        51 => raw["can_be_saved"] = json!(false),
                        52 => raw = Value::Null,
                        53 => raw["chat_id"] = json!(-90),
                        54 => raw["id"] = json!(999),
                        55 => raw["sending_state"] = json!({"@type":"messageSendingStatePending"}),
                        56 => continue,
                        _ => {}
                    }
                    rows.push(raw);
                }
                json!({"@type":"messages","messages":rows})
            }
            "getMessage" => {
                let mut msg = message();
                msg["reply_markup"] = json!({"@type":"replyMarkupInlineKeyboard","rows":[[{
                    "@type":"inlineKeyboardButton","text":"Start","type":{
                        "@type":"inlineKeyboardButtonTypeCallback","data":"QQ=="}
                }]]});
                msg
            }
            "getCallbackQueryAnswer" => json!({"@type":"callbackQueryAnswer","text":"Received"}),
            "getCurrentState" => json!({"@type":"updates","updates":[
                {"@type":"updateAuthorizationState","authorization_state":{"@type":"authorizationStateWaitCode"}},
                {"@type":"updateNewMessage","message":message()},
                {"@type":"updateChatTitle","chat_id":-7,"title":"Example"},
                {"@type":"updateFileGenerationStart","original_path":"/private"},
                {"@type":"updateUser","user":{"@type":"user","id":1,"first_name":"Ada","phone_number":"private"}}
            ]}),
            "getMe" => json!({"@type":"error","code":400,"message":"private details"}),
            _ => panic!("Unexpected Telegram operation"),
        })
    }

    fn subscribe(&self) -> broadcast::Receiver<Value> {
        unreachable!()
    }
}

#[tokio::test]
async fn elevated_grants_and_explicit_method_policies_are_mandatory() {
    let td = Mock::default();
    let broad = grant(&["tdlib:client"]);
    let scoped = Grant {
        chats: Chats::Selected(vec![-7]),
        ..broad.clone()
    };
    for limited in [
        &scoped,
        &grant(&["messages:send", "messages:read"]),
        &grant(&["chats:create"]),
    ] {
        assert_eq!(
            execute(&td, limited, "getMe", json!({})).await,
            Err(Error::Forbidden)
        );
    }
    assert_eq!(
        execute(
            &td,
            &broad,
            "createNewSupergroupChat",
            json!({"title":"Demo"})
        )
        .await,
        Err(Error::Forbidden)
    );
    let all = grant(&["tdlib:client", "chats:create"]);
    for name in [
        "setTdlibParameters",
        "getActiveSessions",
        "getPasswordState",
        "checkAuthenticationCode",
        "getManagedBotToken",
        "getLoginUrl",
        "getTonWalletSecretPhrase",
        "setDatabaseEncryptionKey",
        "readFilePart",
        "downloadFile",
        "setLogStream",
        "setOption",
        "sendCustomRequest",
        "deleteAccount",
        "sendPaymentForm",
        "addPendingPaidMessageReaction",
        "approveSuggestedPost",
        "transferChatOwnership",
        "testNetwork",
        "answerCallbackQuery",
    ] {
        assert_eq!(
            execute(&td, &all, name, json!({})).await,
            Err(Error::Forbidden),
            "{name}"
        );
    }
    for name in ["someFutureMethod", "message", "updateNewMessage"] {
        assert_eq!(
            execute(&td, &all, name, json!({})).await,
            Err(Error::NotFound)
        );
    }
    assert!(td.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invitations_creation_and_sender_identity_follow_the_pinned_schema() {
    let td = Mock::default();
    let all = grant(&["tdlib:client", "chats:create"]);
    for (method, args, expected) in [
        (
            "createNewSupergroupChat",
            json!({"title":"News","is_channel":true}),
            "chat",
        ),
        (
            "createNewBasicGroupChat",
            json!({"title":"Team","user_ids":["1",2]}),
            "createdBasicGroupChat",
        ),
        (
            "addChatMembers",
            json!({"chat_id":-7,"user_ids":[1,2]}),
            "failedToAddMembers",
        ),
        (
            "setChatMemberStatus",
            json!({"chat_id":-7,"member_id":{"@type":"messageSenderUser","user_id":1},
            "status":{"@type":"chatMemberStatusAdministrator","rights":{"can_invite_users":true}}}),
            "ok",
        ),
        (
            "setChatMessageSender",
            json!({"chat_id":"-7","message_sender_id":{"@type":"messageSenderChat","chat_id":-20}}),
            "ok",
        ),
    ] {
        let reply = execute(&td, &all, method, args).await.unwrap();
        assert_eq!(reply["@type"], expected);
    }
    let link = execute(
        &td,
        &all,
        "createChatInviteLink",
        json!({"chat_id":"-7","member_limit":5}),
    )
    .await
    .unwrap();
    assert_eq!(link["invite_link"], "https://t.me/+example");
    let senders = execute(
        &td,
        &all,
        "getChatAvailableMessageSenders",
        json!({"chat_id":-7}),
    )
    .await
    .unwrap();
    assert_eq!(senders["senders"][0]["sender"]["chat_id"], -20);
    let calls = td.0.lock().unwrap();
    assert_eq!(calls[1]["user_ids"], json!([1, 2]));
    assert_eq!(
        calls[3]["status"]["rights"]["@type"],
        "chatAdministratorRights"
    );
    assert_eq!(calls[4]["chat_id"], -7);
}

#[tokio::test]
async fn message_reaction_and_poll_inputs_are_typed() {
    let td = Mock::default();
    let all = grant(&["tdlib:client"]);
    let content = json!({"@type":"inputMessageText","text":{"text":"Hello","entities":[]}});
    let reply = execute(
        &td,
        &all,
        "sendMessage",
        json!({"chat_id":-7,"input_message_content":content,
        "reply_markup":null,"options":{"disable_notification":true,"paid_message_star_count":0}}),
    )
    .await
    .unwrap();
    assert_eq!(reply["content"]["text"]["text"], "Hello");
    for (method, args) in [
        (
            "editMessageText",
            json!({"chat_id":-7,"message_id":48,"input_message_content":content}),
        ),
        (
            "addMessageReaction",
            json!({"chat_id":-7,"message_id":48,"reaction_type":{"@type":"reactionTypeEmoji","emoji":"👍"}}),
        ),
        (
            "setPollAnswer",
            json!({"chat_id":-7,"message_id":48,"option_ids":[0,1]}),
        ),
        ("stopPoll", json!({"chat_id":-7,"message_id":48})),
    ] {
        execute(&td, &all, method, args).await.unwrap();
    }
    assert_eq!(
        td.0.lock().unwrap()[0]["input_message_content"]["text"]["@type"],
        "formattedText"
    );
    assert_eq!(
        execute(&td, &all, "getMe", json!({})).await,
        Err(Error::Invalid)
    );
}

#[tokio::test]
async fn invalid_nested_values_never_reach_tdlib() {
    let td = Mock::default();
    let all = grant(&["tdlib:client"]);
    for args in [
        json!({"@type":"logOut","chat_id":-7}),
        json!({"chat_id":-7,"@extra":"correlation"}),
        json!({"chat_id":-7,"@client_id":1}),
        json!({"chat_id":777000}),
        json!({"chat_id":"424000"}),
        json!({"chat_id":-2000000000000_i64}),
        json!({"chat_id":"-07"}),
        json!({"chat_id":-7,"options":{"@type":"sendMessage"}}),
        json!({"chat_id":-7,"options":{"paid_message_star_count":"1"}}),
        json!({"chat_id":-7,"options":{"allow_paid_broadcast":true}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessagePaidMedia"}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageStakeDice"}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageDice","emoji":1}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageText","text":{"@type":"parseTextEntities"}}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageText","text":{"text":"hello","@extra":1}}}),
        json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageForwarded","from_chat_id":"777000","message_id":49}}),
        json!({"chat_id":-7,"reply_markup":{"@type":"replyMarkupInlineKeyboard","rows":[]}}),
    ] {
        assert!(execute(&td, &all, "sendMessage", args).await.is_err());
    }
    for file in [
        json!({"@type":"inputFileLocal","path":"/private"}),
        json!({"@type":"inputFileGenerated","original_path":"/private"}),
        json!({"@type":"inputFileId","id":1}),
        json!({"@type":"inputFileRemote","id":"remote"}),
    ] {
        let args = json!({"chat_id":-7,"input_message_content":{"@type":"inputMessageDocument",
            "document":{"document":file}}});
        assert_eq!(
            execute(&td, &all, "sendMessage", args).await,
            Err(Error::Forbidden)
        );
    }
    let args = json!({"chat_id":-7,"message_id":48,"reaction_type":{"@type":"reactionTypePaid"}});
    assert_eq!(
        execute(&td, &all, "addMessageReaction", args).await,
        Err(Error::Forbidden)
    );
    let args = json!({"chat_id":-7,"user_ids":vec![42;1001]});
    assert_eq!(
        execute(&td, &all, "addChatMembers", args).await,
        Err(Error::Invalid)
    );
    assert!(td.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn forwards_validate_every_source_and_recheck_the_grant_before_writing() {
    let td = Mock::default();
    let all = grant(&["tdlib:client"]);
    let batch = |ids: Vec<i64>| json!({"chat_id":-7,"from_chat_id":"-8","message_ids":ids,"send_copy":true});
    let nested = |id: i64| {
        json!({"@type":"inputMessageForwarded","from_chat_id":-8,
        "message_id":id.to_string(),"copy_options":{"send_copy":true}})
    };
    for ids in [
        vec![],
        vec![48, 47],
        vec![47, 47],
        vec![0],
        (1..=101).collect(),
    ] {
        assert_eq!(
            execute(&td, &all, "forwardMessages", batch(ids)).await,
            Err(Error::Invalid)
        );
    }
    let oversized = json!({"chat_id":-7,"input_message_contents":vec![nested(48);11]});
    assert_eq!(
        execute(&td, &all, "sendMessageAlbum", oversized).await,
        Err(Error::Invalid)
    );
    assert!(td.0.lock().unwrap().is_empty());
    for id in 49..=56 {
        let expected = if id == 56 {
            Error::Upstream
        } else {
            Error::Forbidden
        };
        for (method, args) in [
            ("forwardMessages", batch(vec![48, id])),
            (
                "sendMessage",
                json!({"chat_id":-7,"input_message_content":nested(id)}),
            ),
            (
                "sendMessageAlbum",
                json!({"chat_id":-7,"input_message_contents":[nested(48),nested(id)]}),
            ),
        ] {
            assert_eq!(
                execute(&td, &all, method, args).await.unwrap_err(),
                expected
            );
        }
    }
    let valid = batch(vec![47, 48]);
    assert_eq!(
        super::execute(&td, &all, "forwardMessages", valid.clone(), async {
            Err(Error::Unauthorized)
        })
        .await,
        Err(Error::Unauthorized)
    );
    assert!(td
        .0
        .lock()
        .unwrap()
        .iter()
        .all(|request| request["@type"] == "getMessages"));
    td.0.lock().unwrap().clear();
    execute(&td, &all, "forwardMessages", valid).await.unwrap();
    execute(
        &td,
        &all,
        "sendMessage",
        json!({"chat_id":-7,"input_message_content":nested(48)}),
    )
    .await
    .unwrap();
    let calls = td.0.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0],
        json!({"@type":"getMessages","chat_id":-8,"message_ids":[47,48]})
    );
    assert_eq!(calls[1]["@type"], "forwardMessages");
    assert_eq!(calls[2]["message_ids"], json!([48]));
    assert_eq!(calls[3]["@type"], "sendMessage");
}

#[tokio::test]
async fn state_and_individual_updates_use_the_same_policy() {
    let td = Mock::default();
    let state = execute(&td, &grant(&["tdlib:client"]), "getCurrentState", json!({}))
        .await
        .unwrap();
    let events = state["updates"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["message"]["content"]["text"]["text"], "Hello");
    assert_eq!(events[1]["title"], "Example");
    assert_eq!(events[2]["user"]["first_name"], "Ada");
    assert!(!state.to_string().contains("private"));
    for event in [
        json!({"@type":"updateAuthorizationState"}),
        json!({"@type":"updateFileGenerationStart"}),
        json!({"@type":"updateUnknownFuture"}),
        json!({"@type":"updateChatTitle","chat_id":777000}),
        json!({"@type":"updateNewMessage","message":{"@type":"message","id":1,"chat_id":424000}}),
        json!({"@type":"updateNewChat","chat":{"@type":"chat","id":-2000000000000_i64}}),
    ] {
        assert!(project_update(&event).is_none());
    }
    let edited = json!({"@type":"updateMessageContent","chat_id":-7,"message_id":48,"new_content":message()["content"]});
    assert!(project_update(&edited)
        .unwrap()
        .get("new_content")
        .is_none());
    let preview = json!({"@type":"updateChatLastMessage","chat_id":-7,"last_message":message()});
    assert!(project_update(&preview).unwrap()["last_message"]
        .get("content")
        .is_none());
}

#[test]
fn histories_redact_sensitive_fields_including_nested_previews_and_errors() {
    for (field, value) in [
        ("self_destruct_in", json!(2.0)),
        ("auto_delete_in", json!(1.0)),
        ("can_be_saved", json!(false)),
        ("ephemeral_content", json!({})),
        ("restriction_info", json!({})),
    ] {
        let mut raw = message();
        raw[field] = value;
        let page = json!({"@type":"messages","messages":[raw]});
        let projected = output::response("Messages", &page).unwrap();
        assert_eq!(projected["messages"][0]["id"], 48);
        assert!(!projected.to_string().contains("Hello"));
    }
    let mut raw = message();
    raw["content"] = json!({"@type":"messageDocument","document":{"@type":"document","file_name":"report",
        "document":{"@type":"file","id":9,"size":10,
            "local":{"@type":"localFile","path":"/private"},
            "remote":{"@type":"remoteFile","id":"private"}}}});
    raw["@extra"] = json!("private");
    raw["reply_to"] = json!({"@type":"messageReplyToMessage","chat_id":-7,"message_id":46,
        "content":message()["content"],"quote":{"@type":"textQuote","text":{"@type":"formattedText","text":"private"}}});
    raw["sending_state"] = json!({"@type":"messageSendingStateFailed",
        "error":{"@type":"error","code":403,"message":"private"}});
    let clean = output::response("Message", &raw).unwrap();
    assert_eq!(clean["content"]["document"]["document"]["size"], 10);
    assert_eq!(clean["reply_to"]["message_id"], 46);
    assert!(!clean.to_string().contains("private"));
    assert!(!clean.to_string().contains("Hello"));
}

#[tokio::test]
async fn only_available_senders_and_visible_button_actions_can_be_used() {
    let td = Mock::default();
    let all = grant(&["tdlib:client"]);
    let sender =
        json!({"chat_id":-7,"message_sender_id":{"@type":"messageSenderChat","chat_id":-21}});
    assert_eq!(
        execute(&td, &all, "setChatMessageSender", sender).await,
        Err(Error::Forbidden)
    );
    let request = json!({"chat_id":-7,"message_id":48,"payload":{"@type":"callbackQueryPayloadData","data":"QQ=="}});
    let mut wrong = request.clone();
    wrong["payload"]["data"] = json!("Qg==");
    assert_eq!(
        execute(&td, &all, "getCallbackQueryAnswer", wrong).await,
        Err(Error::Forbidden)
    );
    let password = json!({"chat_id":-7,"message_id":48,"payload":{"@type":"callbackQueryPayloadDataWithPassword","data":"QQ=="}});
    assert_eq!(
        execute(&td, &all, "getCallbackQueryAnswer", password).await,
        Err(Error::Forbidden)
    );
    let denied = super::execute(
        &td,
        &all,
        "getCallbackQueryAnswer",
        request.clone(),
        async { Err(Error::Unauthorized) },
    )
    .await;
    assert_eq!(denied, Err(Error::Unauthorized));
    assert!(td
        .0
        .lock()
        .unwrap()
        .iter()
        .all(|c| c["@type"] == "getChatAvailableMessageSenders" || c["@type"] == "getMessage"));
    let answer = execute(&td, &all, "getCallbackQueryAnswer", request)
        .await
        .unwrap();
    assert_eq!(answer["text"], "Received");
    let raw = td.request(json!({"@type":"getMessage"})).await.unwrap();
    let event = project_update(&json!({"@type":"updateNewMessage","message":raw})).unwrap();
    assert!(!event.to_string().contains("QQ=="));
}

#[tokio::test]
async fn every_declaration_is_checked_before_any_native_work() {
    let td = Mock::default();
    let broad = grant(&["tdlib:client", "chats:create"]);
    let mut limited = broad.clone();
    limited.chats = Chats::Selected(vec![-7]);
    let mut counts = [0; 3];
    for declaration in include_str!("../tdlib.schema").lines() {
        let mut words = declaration.split_ascii_whitespace();
        let category = words.next().unwrap();
        let method = words.next().unwrap();
        if let Some(policy) = catalog::policy(method) {
            counts[0] += 1;
            assert_eq!(
                execute(&td, &limited, method, json!({})).await,
                Err(Error::Forbidden),
                "{method}"
            );
            if !matches!(policy, "client" | "create") {
                assert_eq!(
                    execute(&td, &broad, method, json!({})).await,
                    Err(Error::Forbidden),
                    "{method}"
                );
            } else {
                counts[1] += 1;
                assert_eq!(
                    execute(&td, &broad, method, json!({"@extra":5})).await,
                    Err(Error::Invalid),
                    "{method}"
                );
            }
        } else if let Some(policy) = catalog::update_policy(method) {
            counts[2] += 1;
            if policy != "event" {
                assert!(
                    project_update(&json!({"@type":method})).is_none(),
                    "{method}"
                );
            }
        } else {
            assert_eq!(category, "type");
        }
    }
    assert_eq!(counts, [1139, 563, 205]);
    assert!(td.0.lock().unwrap().is_empty());
}
