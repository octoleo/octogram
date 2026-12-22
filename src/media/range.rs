//! A single HTTP byte range maps to one contiguous span of the TDLib file.
use axum::{
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::ops::Range;

/// Use exclusive ends internally, including for the empty resource. We have no
/// strong validators to match If-Range, so its fallback is the full response.
pub(super) fn parse(
    method: &Method,
    headers: &HeaderMap,
    size: u64,
) -> Result<Option<Range<u64>>, ()> {
    let mut ranges = headers.get_all(header::RANGE).iter();
    let Some(first) = ranges.next() else {
        return Ok(None);
    };
    if method != Method::GET || headers.contains_key(header::IF_RANGE) {
        return Ok(None);
    }
    if ranges.next().is_some() {
        return Err(());
    }
    let (unit, value) = first.to_str().map_err(|_| ())?.split_once('=').ok_or(())?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Ok(None);
    }
    let (from, to) = value.trim().split_once('-').ok_or(())?;
    let number = |s: &str| {
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        s.parse::<u64>().map_err(|_| ())
    };
    let span = if from.is_empty() {
        size.saturating_sub(number(to)?)..size
    } else {
        let start = number(from)?;
        let end = if to.is_empty() {
            size
        } else {
            number(to)?.saturating_add(1).min(size)
        };
        start..end
    };
    if span.is_empty() {
        Err(())
    } else {
        Ok(Some(span))
    }
}

pub(super) fn unsatisfiable(size: u64) -> Response {
    (
        StatusCode::RANGE_NOT_SATISFIABLE,
        [
            (header::ACCEPT_RANGES, "bytes".to_owned()),
            (header::CONTENT_RANGE, format!("bytes */{size}")),
        ],
        Json(json!({"error":{"code":"range_not_satisfiable"}})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(s: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, s.parse().unwrap());
        h
    }

    #[test]
    fn closed_open_suffix_and_clamped_intervals() {
        for (value, expected) in [
            ("bytes=2-3", 2..4),
            ("bytes=7-", 7..10),
            ("bytes=-2", 8..10),
            ("bytes=-99", 0..10),
            ("BYTES=9-99", 9..10),
            ("bytes=0-18446744073709551615", 0..10),
        ] {
            assert_eq!(parse(&Method::GET, &headers(value), 10), Ok(Some(expected)));
        }
        for value in [
            "bytes=-0",
            "bytes=10-",
            "bytes=5-2",
            "bytes=-",
            "bytes=0-1,3-4",
            "bytes=+1-2",
            "bytes=0--1",
            "bytes=18446744073709551616-",
        ] {
            assert!(parse(&Method::GET, &headers(value), 10).is_err(), "{value}");
        }
        let mut h = headers("bytes=0-");
        assert!(parse(&Method::GET, &h, 0).is_err());
        h.append(header::RANGE, "bytes=1-".parse().unwrap());
        assert!(parse(&Method::GET, &h, 10).is_err());
    }

    #[test]
    fn ignores_unknown_units_head_and_unmatched_if_range() {
        let mut h = headers("bytes=5-");
        assert_eq!(parse(&Method::HEAD, &h, 10), Ok(None));
        h.insert(header::IF_RANGE, "\"old\"".parse().unwrap());
        assert_eq!(parse(&Method::GET, &h, 10), Ok(None));
        assert_eq!(parse(&Method::GET, &headers("items=1-"), 10), Ok(None));
    }
}
