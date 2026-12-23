//! Reviewed policy and verbatim public declarations from the pinned TDLib schema.
//! The same signatures drive runtime validation, CLI discovery and the drift test.
use serde::Serialize;
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Serialize)]
struct Entry {
    policy: &'static str,
    fields: &'static str,
    result: &'static str,
}

static INDEX: LazyLock<BTreeMap<&'static str, Entry>> = LazyLock::new(|| {
    let mut table = BTreeMap::new();
    for line in include_str!("tdlib.schema").lines() {
        let (policy, rest) = line.split_once(' ').expect("schema policy");
        let (input, result) = rest.strip_suffix(';').unwrap().split_once(" = ").unwrap();
        let (name, fields) = input.split_once(' ').unwrap_or((input, ""));
        assert!(
            table
                .insert(
                    name,
                    Entry {
                        policy,
                        fields,
                        result
                    }
                )
                .is_none(),
            "duplicate declaration {name}"
        );
    }
    table
});

pub fn policy(name: &str) -> Option<&'static str> {
    INDEX
        .get(name)
        .filter(|e| e.policy != "type" && !name.starts_with("update"))
        .map(|e| e.policy)
}

pub fn update_policy(name: &str) -> Option<&'static str> {
    INDEX
        .get(name)
        .filter(|e| e.result == "Update" && name.starts_with("update"))
        .map(|e| e.policy)
}

pub fn signature(name: &str) -> Option<(&'static str, &'static str)> {
    INDEX.get(name).map(|e| (e.result, e.fields))
}

pub fn print() -> anyhow::Result<()> {
    serde_json::to_writer(std::io::stdout().lock(), &*INDEX)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schema_covers_pinned_release() {
        assert_eq!(INDEX.keys().filter(|k| policy(k).is_some()).count(), 1139);
        assert_eq!(
            INDEX.keys().filter(|k| update_policy(k).is_some()).count(),
            205
        );
        assert_eq!(policy("testUseUpdate"), Some("test"));
        assert_eq!(policy("getMe"), Some("client"));
        assert_eq!(policy("createNewSupergroupChat"), Some("create"));
        assert_eq!(update_policy("updateAuthorizationState"), Some("private"));
        assert_eq!(signature("getCurrentState"), Some(("Updates", "")));
        assert_eq!(policy("sendMessage"), Some("client"));
        assert_eq!(policy("unknownMethod"), None);
        assert_eq!(policy("message"), None);
        assert_eq!(policy("updateNewMessage"), None);
    }
}
