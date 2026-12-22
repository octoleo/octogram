//! Message URLs and file resolution share the same TDLib selection rules.
//! Keep Telegram identifiers server-side, including the identity used for signing.
use super::{nonempty, restricted};
use crate::media::MediaKind;
use serde_json::{json, Value};

pub(crate) struct Rendition {
    pub file_id: i64,
    pub size: Option<u64>,
    pub mime: Option<String>,
    pub unique_id: Option<String>,
}

pub(crate) fn rendition(raw: &Value, kind: MediaKind) -> Option<Rendition> {
    if restricted(raw) {
        return None;
    }
    let (file, mime) = Attachment::parse(&raw["content"])?.select(kind)?;
    Some(Rendition {
        file_id: file_id(file)?,
        // TDLib uses zero when the exact file size is unknown. Its
        // expected_size is only an estimate and cannot delimit HTTP ranges.
        size: file["size"].as_u64().filter(|&n| n > 0),
        mime: mime.map(str::to_owned),
        unique_id: file["remote"]["unique_id"]
            .as_str()
            .and_then(nonempty)
            .map(str::to_owned),
    })
}

fn file_id(file: &Value) -> Option<i64> {
    file["id"].as_i64().filter(|&n| n > 0)
}

pub(crate) fn attachment_id(content: &Value) -> Option<i64> {
    file_id(Attachment::parse(content)?.file)
}

pub(super) struct Attachment<'a> {
    pub kind: &'static str,
    content: &'a Value,
    item: &'a Value,
    file: &'a Value,
}

impl<'a> Attachment<'a> {
    pub fn parse(content: &'a Value) -> Option<Self> {
        let (kind, item, field) = match content["@type"].as_str()? {
            "messageAudio" => ("audio", &content["audio"], "audio"),
            "messageDocument" => ("document", &content["document"], "document"),
            "messageVideo" => ("video", &content["video"], "video"),
            "messageVoiceNote" => ("voice", &content["voice_note"], "voice"),
            "messageVideoNote" => ("video_note", &content["video_note"], "video"),
            "messageAnimation" => ("animation", &content["animation"], "animation"),
            "messagePhoto" => ("photo", largest_photo(&content["photo"])?, "photo"),
            _ => return None,
        };
        Some(Self {
            kind,
            content,
            item,
            file: &item[field],
        })
    }

    pub fn metadata(&self, chat: i64, mid: i64) -> Value {
        let url = |kind: MediaKind| self.select(kind).map(|_| kind.path(chat, mid));
        let item = self.item;
        json!({
            "size":self.file["size"].as_i64(), "file_name":item["file_name"].as_str(),
            "mime_type":item["mime_type"].as_str(), "duration":item["duration"].as_i64(),
            "height":item["height"].as_i64(), "width":item["width"].as_i64(),
            "title":item["title"].as_str(), "performer":item["performer"].as_str(),
            "download_url":url(MediaKind::Download),
            "stream_url":url(MediaKind::Stream),
            "thumbnail_url":url(MediaKind::Thumbnail)
        })
    }

    fn select(&self, kind: MediaKind) -> Option<(&'a Value, Option<&'a str>)> {
        let original = file_id(self.file)?;
        match kind {
            MediaKind::Thumbnail => {
                let (file, mime) = self.thumbnail()?;
                (file_id(file)? != original).then_some((file, Some(mime)))
            }
            MediaKind::Stream if self.kind == "document" => None,
            MediaKind::Download | MediaKind::Stream => {
                let mime = match self.kind {
                    "photo" => Some("image/jpeg"),
                    "video_note" => Some("video/mp4"),
                    _ => self.item["mime_type"].as_str().and_then(nonempty),
                };
                Some((self.file, mime))
            }
        }
    }

    fn thumbnail(&self) -> Option<(&'a Value, &'static str)> {
        match self.kind {
            // Never silently return the full photo when a preview is unavailable.
            "photo" => smallest_photo(&self.content["photo"], area(self.item)),
            "video" => smallest_photo(&self.content["cover"], u64::MAX)
                .or_else(|| image(&self.item["thumbnail"])),
            "audio" => image(&self.item["album_cover_thumbnail"]).or_else(|| {
                self.item["external_album_covers"]
                    .as_array()?
                    .iter()
                    .filter(|v| image(v).is_some())
                    .min_by_key(|v| area(v))
                    .and_then(image)
            }),
            "document" | "animation" | "video_note" => image(&self.item["thumbnail"]),
            _ => None,
        }
    }
}

// TDLib can also return video thumbnails. Only advertise previews suitable for <img>.
fn image(thumb: &Value) -> Option<(&Value, &'static str)> {
    let mime = match thumb["format"]["@type"].as_str()? {
        "thumbnailFormatJpeg" => "image/jpeg",
        "thumbnailFormatPng" => "image/png",
        "thumbnailFormatGif" => "image/gif",
        "thumbnailFormatWebp" => "image/webp",
        _ => return None,
    };
    file_id(&thumb["file"])?;
    Some((&thumb["file"], mime))
}

fn area(size: &Value) -> u64 {
    size["width"]
        .as_u64()
        .unwrap_or(0)
        .saturating_mul(size["height"].as_u64().unwrap_or(0))
}

pub(crate) fn largest_photo(photo: &Value) -> Option<&Value> {
    photo["sizes"].as_array()?.iter().max_by_key(|v| area(v))
}

fn smallest_photo(photo: &Value, below: u64) -> Option<(&Value, &'static str)> {
    let size = photo["sizes"]
        .as_array()?
        .iter()
        .filter(|v| (1..below).contains(&area(v)) && file_id(&v["photo"]).is_some())
        .min_by_key(|v| area(v))?;
    Some((&size["photo"], "image/jpeg"))
}
