//! Non-file content uses an explicit allowlist. No variant can select
//! another chat, forward existing messages, attach files or spend Stars.
use super::{bounded, decimal, formatted, required, rich};
use crate::Error;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Content {
    Rich {
        blocks: Vec<rich::Block>,
    },
    Dice {
        emoji: String,
    },
    Contact {
        phone_number: String,
        first_name: String,
        #[serde(default)]
        last_name: String,
    },
    Location {
        latitude: f64,
        longitude: f64,
        live_period: Option<u32>,
    },
    Venue {
        latitude: f64,
        longitude: f64,
        title: String,
        address: String,
    },
    Poll {
        question: String,
        options: Vec<String>,
        anonymous: Option<bool>,
        #[serde(default)]
        multiple: bool,
        correct_option_ids: Option<Vec<usize>>,
        explanation: Option<String>,
        #[serde(default)]
        open_period: u32,
        #[serde(default)]
        shuffle: bool,
    },
    Checklist {
        title: String,
        tasks: Vec<String>,
        #[serde(default)]
        allow_add: bool,
        #[serde(default)]
        allow_mark: bool,
    },
    Game {
        bot_user_id: String,
        short_name: String,
    },
}

fn location(lat: f64, lon: f64) -> Result<Value, Error> {
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(Error::Invalid);
    }
    Ok(json!({"@type":"location","latitude":lat,"longitude":lon}))
}

impl Content {
    pub(super) fn build(self, buttons: Option<rich::Rows>) -> Result<Value, Error> {
        if buttons.is_some() && !matches!(&self, Self::Rich { .. }) {
            return Err(Error::Invalid);
        }
        Ok(match self {
            Self::Rich { blocks } => rich::message(rich::blocks(blocks)?, buttons)?,
            Self::Dice { emoji } => {
                if !matches!(emoji.as_str(), "🎲" | "🎯" | "🏀" | "⚽" | "🎳" | "🎰") {
                    return Err(Error::Invalid);
                }
                json!({"@type":"inputMessageDice","emoji":emoji,"clear_draft":false})
            }
            Self::Contact {
                phone_number,
                first_name,
                last_name,
            } => {
                required(&phone_number, 32)?;
                required(&first_name, 64)?;
                bounded(&last_name, 64)?;
                json!({"@type":"inputMessageContact","contact":{
                    "@type":"contact","phone_number":phone_number,"first_name":first_name,
                    "last_name":last_name,"user_id":0
                }})
            }
            Self::Location {
                latitude,
                longitude,
                live_period,
            } => {
                let point = location(latitude, longitude)?;
                match live_period {
                    None => json!({"@type":"inputMessageLocation","location":point}),
                    Some(period @ 60..=86400) => {
                        json!({"@type":"inputMessageLiveLocation","location":{
                            "@type":"liveLocation","location":point,"live_period":period
                        }})
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            Self::Venue {
                latitude,
                longitude,
                title,
                address,
            } => {
                required(&title, 256)?;
                required(&address, 512)?;
                json!({"@type":"inputMessageVenue","venue":{"@type":"venue",
                    "location":location(latitude,longitude)?,"title":title,"address":address}})
            }
            Self::Poll {
                question,
                options,
                anonymous,
                multiple,
                correct_option_ids,
                explanation,
                open_period,
                shuffle,
            } => {
                if !(2..=12).contains(&options.len()) || open_period > i32::MAX as u32 {
                    return Err(Error::Invalid);
                }
                let question = formatted(required(&question, 255)?, 255)?;
                let options = options
                    .iter()
                    .map(|s| {
                        let text = formatted(required(s, 100)?, 100)?;
                        Ok(json!({"@type":"inputPollOption","text":text}))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                let kind = match correct_option_ids {
                    Some(ids) => {
                        let explanation = explanation.unwrap_or_default();
                        if ids.is_empty()
                            || (ids.len() > 1 && !multiple)
                            || ids.iter().any(|i| *i >= options.len())
                            || ids.windows(2).any(|pair| pair[0] >= pair[1])
                            || explanation.matches('\n').count() > 2
                        {
                            return Err(Error::Invalid);
                        }
                        json!({"@type":"inputPollTypeQuiz","correct_option_ids":ids,
                            "explanation":formatted(&explanation,200)?})
                    }
                    None if explanation.is_none() => json!({"@type":"inputPollTypeRegular"}),
                    None => return Err(Error::Invalid),
                };
                json!({"@type":"inputMessagePoll","question":question,"options":options,
                    "is_anonymous":anonymous.unwrap_or(true),"allows_multiple_answers":multiple,
                    "allows_revoting":kind["@type"]=="inputPollTypeRegular","type":kind,
                    "open_period":open_period,"shuffle_options":shuffle})
            }
            Self::Checklist {
                title,
                tasks,
                allow_add,
                allow_mark,
            } => {
                if !(1..=30).contains(&tasks.len()) {
                    return Err(Error::Invalid);
                }
                let title = formatted(required(&title, 255)?, 255)?;
                let tasks = tasks
                    .iter()
                    .enumerate()
                    .map(|(i, task)| {
                        if task.contains(['\r', '\n']) {
                            return Err(Error::Invalid);
                        }
                        let text = formatted(required(task, 100)?, 100)?;
                        Ok(json!({"@type":"inputChecklistTask","id":i+1,"text":text}))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                json!({"@type":"inputMessageChecklist","checklist":{
                    "@type":"inputChecklist","title":title,"tasks":tasks,
                    "others_can_add_tasks":allow_add,"others_can_mark_tasks_as_done":allow_mark
                }})
            }
            Self::Game {
                bot_user_id,
                short_name,
            } => {
                if !required(&short_name, 64)?
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return Err(Error::Invalid);
                }
                json!({"@type":"inputMessageGame","bot_user_id":decimal(&bot_user_id)?,
                    "game_short_name":short_name})
            }
        })
    }
}
