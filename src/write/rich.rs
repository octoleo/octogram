//! TDLib's rich-message button rows are available to regular users.
//! Reply keyboards and bot callbacks are a different protocol.
use super::{decimal, required};
use crate::Error;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Style {
    #[default]
    Default,
    Primary,
    Success,
    Danger,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Button {
    text: String,
    url: Option<String>,
    copy_text: Option<String>,
    user_id: Option<String>,
    #[serde(default)]
    style: Style,
}

fn plain(text: &str) -> Value {
    json!({"@type":"richTextPlain","text":text})
}

impl Button {
    fn build(self) -> Result<Value, Error> {
        let label = plain(required(&self.text, 64)?);
        let action = match (self.url, self.copy_text, self.user_id) {
            (Some(url), None, None) => {
                let parsed =
                    reqwest::Url::parse(required(&url, 2048)?).map_err(|_| Error::Invalid)?;
                if parsed.scheme() != "https"
                    || !parsed.has_host()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || url.chars().any(char::is_whitespace)
                {
                    return Err(Error::Invalid);
                }
                json!({"@type":"inlineKeyboardButtonTypeUrl","url":parsed.as_str()})
            }
            (None, Some(text), None) => {
                json!({"@type":"inlineKeyboardButtonTypeCopyText","text":required(&text,256)?})
            }
            (None, None, Some(id)) => {
                json!({"@type":"inlineKeyboardButtonTypeUser","user_id":decimal(&id)?})
            }
            _ => return Err(Error::Invalid),
        };
        let style = match self.style {
            Style::Default => "buttonStyleDefault",
            Style::Primary => "buttonStylePrimary",
            Style::Success => "buttonStyleSuccess",
            Style::Danger => "buttonStyleDanger",
        };
        Ok(json!({"@type":"inlineButton","text":label,"style":{"@type":style},"type":action}))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Block {
    Heading { text: String, size: u8 },
    Paragraph { text: String },
    Preformatted { text: String, language: String },
    Quote { text: String },
    Footer { text: String },
    Divider {},
}

pub(super) fn paragraph(text: &str) -> Result<Value, Error> {
    Ok(json!({"@type":"inputPageBlockParagraph","text":plain(required(text,4096)?)}))
}

pub(super) fn blocks(items: Vec<Block>) -> Result<Vec<Value>, Error> {
    if !(1..=64).contains(&items.len()) {
        return Err(Error::Invalid);
    }
    items
        .into_iter()
        .map(|item| {
            Ok(match item {
                Block::Heading { text, size } if (1..=6).contains(&size) => {
                    json!({"@type":"inputPageBlockSectionHeading","text":plain(required(&text,256)?),"size":size})
                }
                Block::Paragraph { text } => paragraph(&text)?,
                Block::Preformatted { text, language } => {
                    super::bounded(&language, 64)?;
                    json!({"@type":"inputPageBlockPreformatted","text":plain(required(&text,4096)?),"language":language})
                }
                Block::Quote { text } => {
                    json!({"@type":"inputPageBlockBlockQuote","blocks":[paragraph(&text)?]})
                }
                Block::Footer { text } => {
                    json!({"@type":"inputPageBlockFooter","footer":plain(required(&text,4096)?)})
                }
                Block::Divider {} => json!({"@type":"inputPageBlockDivider"}),
                _ => return Err(Error::Invalid),
            })
        })
        .collect()
}

pub(super) type Rows = Vec<Vec<Button>>;

pub(super) fn message(mut blocks: Vec<Value>, buttons: Option<Rows>) -> Result<Value, Error> {
    if let Some(rows) = buttons {
        if !(1..=10).contains(&rows.len()) {
            return Err(Error::Invalid);
        }
        for row in rows {
            if !(1..=8).contains(&row.len()) {
                return Err(Error::Invalid);
            }
            let buttons = row
                .into_iter()
                .map(Button::build)
                .collect::<Result<Vec<_>, _>>()?;
            blocks.push(json!({"@type":"inputPageBlockButtonRow","buttons":buttons}));
        }
    }
    Ok(json!({
        "@type":"inputMessageRichMessage","clear_draft":false,
        "message":{"@type":"inputRichMessage","detect_automatic_blocks":true,
            "source":{"@type":"richMessageSourceBlocks","blocks":blocks}}
    }))
}
