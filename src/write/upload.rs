//! The multipart handler owns the staged file until delivery completes.
//! All media constructors use only that path, never an API-supplied file ID.
use super::{bounded, deliver, parse, rich, Delivery, Format};
use crate::{Error, Telegram};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Upload {
    pub kind: Option<String>,
    pub caption: Option<String>,
    pub reply_to: Option<String>,
    pub topic_id: Option<String>,
    pub options: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Options {
    format: Format,
    silent: bool,
    effect_id: Option<String>,
    duration: u16,
    width: u16,
    height: u16,
    length: u16,
    title: String,
    performer: String,
    emoji: String,
    streaming: bool,
    spoiler: bool,
    caption_above: bool,
    buttons: Option<rich::Rows>,
}

impl Options {
    fn validate(&self, kind: &str, caption: &str) -> Result<(), Error> {
        let visual = matches!(kind, "photo" | "video" | "animation");
        let no_caption = matches!(kind, "video_note" | "sticker");
        if ((self.spoiler || self.caption_above) && !visual)
            || (self.streaming && kind != "video")
            || (self.length != 0 && kind != "video_note")
            || (kind == "video_note" && (!(1..=640).contains(&self.length) || self.duration > 60))
            || (kind != "audio" && (!self.title.is_empty() || !self.performer.is_empty()))
            || (kind != "sticker" && !self.emoji.is_empty())
            || ((self.width != 0 || self.height != 0) && !visual && kind != "sticker")
            || (self.duration > 0 && matches!(kind, "document" | "photo" | "sticker"))
            || (no_caption
                && (!caption.is_empty() || self.format != Format::Plain || self.buttons.is_some()))
            || (self.buttons.is_some() && (self.format != Format::Plain || self.caption_above))
        {
            return Err(Error::Invalid);
        }
        bounded(&self.title, 64)?;
        bounded(&self.performer, 64)?;
        bounded(&self.emoji, 32)?;
        bounded(caption, 1024)?;
        Ok(())
    }
}

pub async fn upload(t: &dyn Telegram, id: i64, path: &Path, input: Upload) -> Result<Value, Error> {
    let kind = input.kind.as_deref().unwrap_or("document");
    let caption = input.caption.as_deref().unwrap_or_default();
    let opts: Options = input
        .options
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| Error::Invalid)?
        .unwrap_or_default();
    let delivery = Delivery::new(
        input.reply_to.as_deref(),
        input.topic_id.as_deref(),
        opts.silent,
        opts.effect_id.as_deref(),
    )?;
    let content = content(t, path, kind, caption, opts).await?;
    deliver(t, id, content, delivery).await
}

async fn content(
    t: &dyn Telegram,
    path: &Path,
    kind: &str,
    caption: &str,
    opts: Options,
) -> Result<Value, Error> {
    opts.validate(kind, caption)?;
    let file = json!({"@type":"inputFileLocal","path":path.to_str().ok_or(Error::Invalid)?});
    let (name, media) = match kind {
        "document" => (
            "Document",
            json!({"@type":"inputDocument","document":file,
            "disable_content_type_detection":true}),
        ),
        "audio" => (
            "Audio",
            json!({"@type":"inputAudio","audio":file,"duration":opts.duration,
            "title":opts.title,"performer":opts.performer}),
        ),
        "photo" => (
            "Photo",
            json!({"@type":"inputPhoto","photo":file,
            "width":opts.width,"height":opts.height}),
        ),
        "video" => (
            "Video",
            json!({"@type":"inputVideo","video":file,"duration":opts.duration,
            "width":opts.width,"height":opts.height,"supports_streaming":opts.streaming}),
        ),
        "animation" => (
            "Animation",
            json!({"@type":"inputAnimation","animation":file,
            "duration":opts.duration,"width":opts.width,"height":opts.height}),
        ),
        "voice" => (
            "VoiceNote",
            json!({"@type":"inputVoiceNote","voice_note":file,
            "duration":opts.duration}),
        ),
        "video_note" => (
            "VideoNote",
            json!({"@type":"inputVideoNote","video_note":file,
            "duration":opts.duration,"length":opts.length}),
        ),
        "sticker" => (
            "Sticker",
            json!({"@type":"inputSticker","sticker":file,
            "width":opts.width,"height":opts.height}),
        ),
        _ => return Err(Error::Invalid),
    };
    let field = if kind == "voice" { "voice_note" } else { kind };
    let mut content = json!({(field):media});
    if matches!(kind, "photo" | "video" | "animation") {
        content["has_spoiler"] = json!(opts.spoiler);
    }
    if let Some(rows) = opts.buttons {
        content["@type"] = json!(format!("inputPageBlock{name}"));
        if !caption.is_empty() {
            content["caption"] = json!({"@type":"pageBlockCaption",
                "text":{"@type":"richTextPlain","text":caption}});
        }
        content = rich::message(vec![content], Some(rows))?;
    } else {
        content["@type"] = json!(format!("inputMessage{name}"));
        if kind == "sticker" {
            content["emoji"] = json!(opts.emoji);
        } else if kind != "video_note" {
            content["caption"] = parse(t, caption, opts.format, 1024).await?;
        }
        if matches!(kind, "photo" | "video" | "animation") {
            content["show_caption_above_media"] = json!(opts.caption_above);
        }
    }
    Ok(content)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Album {
    items: Vec<Item>,
    #[serde(default)]
    silent: bool,
    effect_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    kind: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    options: Options,
}

pub async fn album(
    t: &dyn Telegram,
    chat: i64,
    paths: &[PathBuf],
    input: Upload,
) -> Result<Value, Error> {
    let album: Album = serde_json::from_str(input.options.as_deref().ok_or(Error::Invalid)?)
        .map_err(|_| Error::Invalid)?;
    if !(2..=10).contains(&paths.len()) || paths.len() != album.items.len() {
        return Err(Error::Invalid);
    }
    let first = &album.items[0];
    for item in &album.items {
        let compatible = match first.kind.as_str() {
            "photo" | "video" => matches!(item.kind.as_str(), "photo" | "video"),
            "document" | "audio" => first.kind == item.kind,
            _ => false,
        };
        if !compatible
            || item.options.buttons.is_some()
            || item.options.silent
            || item.options.effect_id.is_some()
            || item.options.caption_above != first.options.caption_above
        {
            return Err(Error::Invalid);
        }
    }
    let delivery = Delivery::new(
        input.reply_to.as_deref(),
        input.topic_id.as_deref(),
        album.silent,
        album.effect_id.as_deref(),
    )?;
    let mut contents = Vec::with_capacity(paths.len());
    for (item, path) in album.items.into_iter().zip(paths) {
        contents.push(content(t, path, &item.kind, &item.caption, item.options).await?);
    }
    let mut request = super::prepare(t, chat, delivery).await?;
    request["@type"] = json!("sendMessageAlbum");
    request["input_message_contents"] = Value::Array(contents);
    // Subscribe before issuing the one album request. Completions can arrive
    // in any order, including before TDLib returns the temporary IDs.
    let updates: Vec<_> = paths.iter().map(|_| t.subscribe()).collect();
    let result = crate::call(t, request).await?;
    let messages = result["messages"].as_array().ok_or(Error::Upstream)?;
    if result["@type"] != "messages" || messages.len() != paths.len() {
        return Err(Error::Upstream);
    }
    let receipts = futures_util::future::try_join_all(
        updates
            .into_iter()
            .zip(messages)
            .map(|(rx, msg)| super::confirm(rx, chat, msg)),
    )
    .await?;
    let ids: Vec<_> = receipts.iter().map(|r| &r["id"]).collect();
    Ok(json!({"chat_id":chat.to_string(),"ids":ids}))
}
