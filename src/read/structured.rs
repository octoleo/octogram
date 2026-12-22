//! Only project visible text and labels. Never copy a TDLib entity, action,
//! link target, contact, location, poll result or sticker file into a response.
use super::nonempty;
use serde_json::{json, Value};

fn items(array: &Value) -> &[Value] {
    array.as_array().map_or(&[], Vec::as_slice)
}

fn formatted(text: &Value) -> Option<&str> {
    text["text"].as_str().and_then(nonempty)
}

// Explicitly follow the displayed text branch. In particular, ignore the old
// side of a diff, action data, hidden spoilers and future unknown objects.
fn rich(text: &Value, depth: usize, line: &mut String) {
    if depth >= 24 {
        return;
    }
    match text["@type"].as_str().unwrap_or_default() {
        "richTextPlain" => line.push_str(text["text"].as_str().unwrap_or_default()),
        "richTextCustomEmoji" => {
            line.push_str(text["alternative_text"].as_str().unwrap_or_default())
        }
        "richTexts" => {
            for part in items(&text["texts"]) {
                rich(part, depth + 1, line);
            }
        }
        "richTextButton" => rich(&text["button"]["text"], depth + 1, line),
        "richTextBold"
        | "richTextItalic"
        | "richTextUnderline"
        | "richTextStrikethrough"
        | "richTextMarked"
        | "richTextFixed"
        | "richTextSubscript"
        | "richTextSuperscript"
        | "richTextDateTime"
        | "richTextMention"
        | "richTextMentionName"
        | "richTextHashtag"
        | "richTextCashtag"
        | "richTextBotCommand"
        | "richTextUrl"
        | "richTextDiff"
        | "richTextReference"
        | "richTextReferenceLink"
        | "richTextAnchorLink" => rich(&text["text"], depth + 1, line),
        _ => {}
    }
}

fn label(text: &Value) -> Option<String> {
    let mut line = String::new();
    rich(text, 0, &mut line);
    (!line.is_empty()).then_some(line)
}

#[derive(Default)]
struct Visible {
    lines: Vec<String>,
    buttons: Vec<Vec<String>>,
}

impl Visible {
    fn blocks(&mut self, blocks: &Value, depth: usize) {
        if depth >= 16 {
            return;
        }
        for block in items(blocks) {
            let text = match block["@type"].as_str().unwrap_or_default() {
                "pageBlockParagraph"
                | "pageBlockPreformatted"
                | "pageBlockSectionHeading"
                | "pageBlockPullQuote" => &block["text"],
                "pageBlockTitle" => &block["title"],
                "pageBlockSubtitle" => &block["subtitle"],
                "pageBlockHeader" => &block["header"],
                "pageBlockSubheader" => &block["subheader"],
                "pageBlockKicker" => &block["kicker"],
                "pageBlockFooter" => &block["footer"],
                "pageBlockAudio" | "pageBlockVideo" | "pageBlockPhoto" | "pageBlockVoiceNote"
                | "pageBlockDocument" | "pageBlockAnimation" => &block["caption"]["text"],
                "pageBlockBlockQuote" | "pageBlockExpandableBlockQuote" => {
                    self.blocks(&block["blocks"], depth + 1);
                    continue;
                }
                "pageBlockList" => {
                    for item in items(&block["items"]) {
                        self.blocks(&item["blocks"], depth + 1);
                    }
                    continue;
                }
                "pageBlockButtonRow" => {
                    let row: Vec<_> = items(&block["buttons"])
                        .iter()
                        .filter_map(|b| label(&b["text"]))
                        .collect();
                    if !row.is_empty() {
                        self.buttons.push(row);
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(line) = label(text) {
                self.lines.push(line);
            }
        }
    }

    fn keyboard(&mut self, markup: &Value) {
        if markup["@type"] == "replyMarkupInlineKeyboard" {
            for buttons in items(&markup["rows"]) {
                let row: Vec<_> = items(buttons)
                    .iter()
                    .filter_map(|b| formatted(b).map(str::to_owned))
                    .collect();
                if !row.is_empty() {
                    self.buttons.push(row);
                }
            }
        }
    }
}

fn body(content: &Value, message: &mut Value, visible: &mut Visible) {
    let (kind, text) = match content["@type"].as_str().unwrap_or_default() {
        "messageRichMessage" => {
            visible.blocks(&content["message"]["blocks"], 0);
            ("rich", json!(nonempty(&visible.lines.join("\n"))))
        }
        "messageChecklist" => {
            let list = &content["list"];
            message["tasks"] = items(&list["tasks"])
                .iter()
                .filter_map(|task| {
                    let text = formatted(&task["text"])?;
                    let done = task["completion_date"].as_u64().is_some_and(|d| d > 0);
                    Some(json!({"text":text, "done":done}))
                })
                .collect();
            ("checklist", json!(formatted(&list["title"])))
        }
        "messagePoll" => {
            let poll = &content["poll"];
            message["options"] = items(&poll["options"])
                .iter()
                .filter_map(|option| formatted(&option["text"]))
                .map(Value::from)
                .collect();
            if let Some(description) = formatted(&content["description"]) {
                message["description"] = json!(description);
            }
            ("poll", json!(formatted(&poll["question"])))
        }
        "messageGame" => {
            let game = &content["game"];
            for field in ["title", "description"] {
                if let Some(value) = game[field].as_str().and_then(nonempty) {
                    message[field] = json!(value);
                }
            }
            ("game", json!(formatted(&game["text"])))
        }
        "messageDice" => {
            if let Some(value) = content["value"].as_u64() {
                message["value"] = json!(value);
            }
            ("dice", json!(content["emoji"].as_str()))
        }
        "messageAnimatedEmoji" => ("animated_emoji", json!(content["emoji"].as_str())),
        "messageSticker" => ("sticker", json!(content["sticker"]["emoji"].as_str())),
        "messageContact" => ("contact", Value::Null),
        "messageLocation" => ("location", Value::Null),
        "messageLiveLocation" => ("live_location", Value::Null),
        "messageVenue" => ("venue", Value::Null),
        _ => return,
    };
    message["type"] = json!(kind);
    message["text"] = text;
    message["caption"] = Value::Null;
}

pub(super) fn project(content: &Value, markup: &Value, message: &mut Value) {
    let mut visible = Visible::default();
    body(content, message, &mut visible);
    if matches!(
        message["type"].as_str(),
        Some("contact" | "location" | "live_location" | "venue")
    ) {
        return;
    }
    visible.keyboard(markup);
    if !visible.buttons.is_empty() {
        message["buttons"] = json!(visible.buttons);
    }
}

#[cfg(test)]
mod tests {
    use crate::read::project;
    use serde_json::{json, Value};

    fn message(content: Value) -> Value {
        let raw = json!({"chat_id":-7,"id":14,"can_be_saved":true,"content":content});
        let result = project(&raw, None).unwrap();
        assert!(!result.to_string().contains("private"));
        result
    }

    #[test]
    fn rich_blocks_and_keyboard_expose_labels_without_actions() {
        let mut raw = json!({
            "chat_id":-7,"id":14,"can_be_saved":true,
            "content":{"@type":"messageRichMessage","message":{"blocks":[
                {"@type":"pageBlockSectionHeading","text":{"@type":"richTextPlain","text":"News"}},
                {"@type":"pageBlockBlockQuote","blocks":[
                    {"@type":"pageBlockParagraph","text":{"@type":"richTexts","texts":[
                        {"@type":"richTextBold","text":{"@type":"richTextPlain","text":"Read "}},
                        {"@type":"richTextUrl","url":"private","text":{"@type":"richTextPlain","text":"more"}},
                        {"@type":"richTextSpoiler","text":{"@type":"richTextPlain","text":"private"}}
                    ]}}
                ]},
                {"@type":"pageBlockEmbedded","html":"private"},
                {"@type":"pageBlockButtonRow","buttons":[
                    {"text":{"@type":"richTextPlain","text":"Copy"},
                     "type":{"@type":"inlineKeyboardButtonTypeCopyText","text":"private"}}
                ]}
            ]}},
            "reply_markup":{"@type":"replyMarkupInlineKeyboard","rows":[[
                {"text":"Open","type":{"data":"private"}},
                {"text":"Visit","type":{"url":"private"}}
            ]]}
        });
        let result = project(&raw, None).unwrap();
        assert_eq!(result["type"], "rich");
        assert_eq!(result["text"], "News\nRead more");
        assert_eq!(result["buttons"], json!([["Copy"], ["Open", "Visit"]]));
        assert!(!result.to_string().contains("private"));
        raw["can_be_saved"] = json!(false);
        let restricted = project(&raw, None).unwrap();
        assert_eq!(restricted["type"], "restricted");
        assert!(restricted["text"].is_null());
        assert!(restricted.get("buttons").is_none());
    }

    #[test]
    fn poll_and_checklist_omit_results_and_identities() {
        let poll = message(
            json!({"@type":"messagePoll","description":{"text":"Pick one"},
                "poll":{"question":{"text":"Lunch?"},"options":[
                    {"text":{"text":"Pizza"},"author":"private","is_chosen":true},
                    {"text":{"text":"Soup"},"recent_voter_ids":["private"]}
                ],"type":{"correct_option_ids":[1],"explanation":{"text":"private"}}}
            }),
        );
        assert_eq!(poll["type"], "poll");
        assert_eq!(poll["text"], "Lunch?");
        assert_eq!(poll["description"], "Pick one");
        assert_eq!(poll["options"], json!(["Pizza", "Soup"]));
        assert!(!poll.to_string().contains("is_chosen"));
        let list = message(json!({"@type":"messageChecklist","list":{
            "title":{"text":"Agenda"},"tasks":[
                {"id":82,"text":{"text":"Call"},"completed_by":"private","completion_date":20},
                {"id":83,"text":{"text":"Report"},"completion_date":0}
            ]
        }}));
        assert_eq!(list["type"], "checklist");
        assert_eq!(list["text"], "Agenda");
        assert_eq!(
            list["tasks"],
            json!([{"text":"Call","done":true},{"text":"Report","done":false}])
        );
    }

    #[test]
    fn game_dice_emoji_and_sticker_keep_display_values_only() {
        let game = message(
            json!({"@type":"messageGame","game":{"title":"Match","description":"Play",
            "short_name":"private","text":{"text":"Ready"},"animation":{"file":"private"}}}),
        );
        assert_eq!(game["title"], "Match");
        assert_eq!(game["description"], "Play");
        assert_eq!(game["text"], "Ready");
        let dice =
            message(json!({"@type":"messageDice","emoji":"🎲","value":4,"final_state":"private"}));
        assert_eq!(dice["text"], "🎲");
        assert_eq!(dice["value"], 4);
        let emoji = message(
            json!({"@type":"messageAnimatedEmoji","emoji":"🙂","animated_emoji":"private"}),
        );
        assert_eq!(emoji["type"], "animated_emoji");
        assert_eq!(emoji["text"], "🙂");
        let sticker =
            message(json!({"@type":"messageSticker","sticker":{"emoji":"🙂","sticker":"private"}}));
        assert_eq!(sticker["type"], "sticker");
        assert_eq!(sticker["text"], "🙂");
        assert!(sticker["media"].is_null());
    }

    #[test]
    fn contact_and_location_only_identify_the_kind() {
        for (tag, kind) in [
            ("messageContact", "contact"),
            ("messageLocation", "location"),
            ("messageLiveLocation", "live_location"),
            ("messageVenue", "venue"),
        ] {
            let result = message(json!({"@type":tag, "contact":{"phone_number":"private"},
                "location":{"latitude":38.25},"venue":{"address":"private"},
                "caption":{"text":"private"},"text":{"text":"private"}}));
            assert_eq!(result["type"], kind);
            assert!(result["text"].is_null());
            assert!(result["caption"].is_null());
            assert!(!result.to_string().contains("38.25"));
        }
    }
}
