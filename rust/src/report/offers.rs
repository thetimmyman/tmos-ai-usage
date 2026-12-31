//! Refresh sourced public deal observations for display; never authorizes routing.

use crate::private_file::{self, PrivateFileError, ReadMode};
use crate::report::{iso_utc_offset, parse_timestamp_utc, FetchError, Fetcher};
use crate::schema::{find_plugin_asset, is_hex64, parse_iso_date, sha256_hex};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

pub const URL: &str = "https://commandcode.ai/docs/resources/pricing-limits";
pub const FRESH_SECONDS: i64 = 6 * 3600;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

pub const MODELS: [&str; 9] = [
    "deepseek-v4.1-flash",
    "mimo-v2.6-flash",
    "minimax-m3",
    "grok-4.7",
    "mimo-v2.5",
    "stealth/space-bunny-alpha",
    "laguna-s-2.1-free",
    "ling-3.0-flash-sante:free",
    "typesafe/jev",
];

const TERMS: &str = "Provider advertisement; eligibility, current tariff and callable route require dispatch-time verification.";

#[derive(Debug, thiserror::Error)]
pub enum OfferError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("fetch failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
}

fn decode_entities(input: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(input.len()), input);
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or(""));
        let after = rest.get(amp + 1..).unwrap_or("");
        if let Some(semi) = after.find(';').filter(|&i| i <= 12) {
            let decoded = match after.get(..semi).unwrap_or("") {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "times" => Some('\u{00D7}'),
                s if s.starts_with("#x") || s.starts_with("#X") => s
                    .get(2..)
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .and_then(char::from_u32),
                s if s.starts_with('#') => s
                    .get(1..)
                    .and_then(|d| d.parse::<u32>().ok())
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = after.get(semi + 1..).unwrap_or("");
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    (!n.is_empty() && h.len() >= n.len())
        .then(|| h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n)))
        .flatten()
}

/// Extract visible text outside `<script>` and `<style>`, matching Python `HTMLParser`.
fn extract_html_text(html: &str) -> String {
    let (bytes, len) = (html.as_bytes(), html.len());
    let (mut pos, mut text_start, mut ignored) = (0usize, 0usize, 0usize);
    let mut raw_end: Option<&'static str> = None;
    let mut parts: Vec<String> = Vec::new();

    while pos < len {
        let rest = html.get(pos..).unwrap_or("");
        if let Some(end_tag) = raw_end {
            let Some(rel) = find_ci(rest, end_tag) else {
                text_start = len;
                break;
            };
            let tag_end = pos + rel + end_tag.len();
            let after = html.get(tag_end..).unwrap_or("");
            let valid_close = after.find('>').and_then(|gt| {
                let between = after.get(..gt).unwrap_or("");
                between
                    .bytes()
                    .all(|b| b.is_ascii_whitespace())
                    .then_some(tag_end + gt + 1)
            });
            if let Some(next_pos) = valid_close {
                pos = next_pos;
                ignored = ignored.saturating_sub(1);
                raw_end = None;
                text_start = pos;
            } else {
                pos = tag_end;
            }
            continue;
        }
        let Some(rel_lt) = rest.find('<') else { break };
        let lt = pos + rel_lt;
        if ignored == 0 && lt > text_start {
            parts.push(decode_entities(html.get(text_start..lt).unwrap_or("")));
        }
        let after = html.get(lt + 1..).unwrap_or("");
        if after.starts_with("!--") {
            pos = after.find("-->").map(|i| lt + i + 4).unwrap_or(len);
            text_start = pos;
            continue;
        }
        let Some(&first) = after.as_bytes().first() else {
            text_start = len;
            break;
        };
        if matches!(first, b'!' | b'?') {
            pos = after.find('>').map(|i| lt + i + 2).unwrap_or(len);
            text_start = pos;
            continue;
        }
        let is_close = first == b'/';
        let name_slice = after.get(usize::from(is_close)..).unwrap_or("");
        let name_len = name_slice
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':'))
            .count();
        if name_len == 0
            || !name_slice
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
        {
            if ignored == 0 {
                parts.push("<".to_string());
            }
            pos = lt + 1;
            text_start = pos;
            continue;
        }
        let tag = name_slice
            .get(..name_len)
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut scan = lt + 1 + usize::from(is_close) + name_len;
        let (mut quote, mut self_closing) = (None::<u8>, false);
        while scan < len {
            let b = bytes.get(scan).copied().unwrap_or(0);
            if quote == Some(b) {
                quote = None;
            } else if quote.is_none() && matches!(b, b'"' | b'\'') {
                quote = Some(b);
            } else if quote.is_none() && b == b'>' {
                self_closing = scan > lt + 1 && bytes.get(scan - 1) == Some(&b'/');
                scan += 1;
                break;
            }
            scan += 1;
        }
        if is_close && matches!(tag.as_str(), "script" | "style") {
            ignored = ignored.saturating_sub(1);
        } else if !is_close && !self_closing {
            if tag == "script" {
                ignored += 1;
                raw_end = Some("</script");
            } else if tag == "style" {
                ignored += 1;
                raw_end = Some("</style");
            }
        }
        pos = scan;
        text_start = pos;
    }
    if ignored == 0 && text_start < len {
        parts.push(decode_entities(html.get(text_start..len).unwrap_or("")));
    }
    parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn stop_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\s+DEAL\b|How it works|Overview)").ok())
        .as_ref()
}

fn expiry_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"through (?:Sep(?:tember)?)[ ]+(\d{1,2})(?:st|nd|rd|th)?(?:, (\d{4}))?").ok()
    })
    .as_ref()
}

fn extract_deal<'a>(text: &'a str, model: &str) -> Option<&'a str> {
    let start_re = Regex::new(&format!(r"\bDEAL\s*{}\s+", regex::escape(model))).ok()?;
    let stop = stop_re()?;
    for found in start_re.find_iter(text) {
        let rest = text.get(found.end()..)?;
        let stop_pos = stop.find(rest).map(|m| m.start()).unwrap_or(rest.len());
        let candidate = rest.get(..stop_pos)?;
        if (1..=450).contains(&candidate.chars().count()) {
            return Some(candidate.trim());
        }
    }
    None
}

pub fn parse(raw: &[u8], now: DateTime<Utc>) -> Result<Value, OfferError> {
    if raw.len() > MAX_BYTES {
        return Err(OfferError::Invalid("oversized offer page"));
    }
    let html = std::str::from_utf8(raw).map_err(|_| OfferError::Invalid("invalid UTF-8"))?;
    let text = extract_html_text(html);
    let mut offers = Vec::new();
    for model in MODELS {
        let Some(desc) = extract_deal(&text, model) else {
            continue;
        };
        let lower = desc.to_ascii_lowercase();
        if !["free", "usage", "off", "credits"]
            .iter()
            .any(|w| lower.contains(w))
        {
            continue;
        }
        let expiry = expiry_re().and_then(|re| re.captures(desc)).and_then(|c| {
            let day: u32 = c.get(1)?.as_str().parse().ok()?;
            let year: i32 = c
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or_else(|| now.year());
            (year >= 1)
                .then(|| NaiveDate::from_ymd_opt(year, 9, day))
                .flatten()
                .map(|d| d.format("%Y-%m-%d").to_string())
        });
        offers.push(json!({
            "expires_date": expiry,
            "provider": "command-code",
            "model": model,
            "description": desc,
            "terms": TERMS,
            "source": URL,
        }));
    }
    if offers.is_empty() {
        return Err(OfferError::Invalid("no recognized deal banners"));
    }
    Ok(json!({
        "schema_version": 1,
        "observed_at": iso_utc_offset(now),
        "fresh_for_seconds": FRESH_SECONDS,
        "source_sha256": sha256_hex(raw),
        "offers": offers,
    }))
}

pub fn validate_observation(
    value: &Value,
    now: DateTime<Utc>,
    require_digest: bool,
) -> Result<(DateTime<Utc>, i64), OfferError> {
    let obj = value
        .as_object()
        .ok_or(OfferError::Invalid("invalid offer observation schema"))?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(OfferError::Invalid("invalid offer observation schema"));
    }
    let observed = obj
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_utc)
        .ok_or(OfferError::Invalid("invalid offer observation timestamp"))?;
    if observed > now {
        return Err(OfferError::Invalid("offer observation is in the future"));
    }
    let freshness = obj
        .get("fresh_for_seconds")
        .and_then(Value::as_i64)
        .filter(|&f| (1..=86_400).contains(&f))
        .ok_or(OfferError::Invalid("invalid offer freshness interval"))?;
    match obj.get("source_sha256") {
        None | Some(Value::Null) if !require_digest => {}
        Some(Value::String(s)) if is_hex64(s) => {}
        _ => return Err(OfferError::Invalid("invalid offer source digest")),
    }
    let offers = obj
        .get("offers")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty() && a.len() <= MODELS.len())
        .ok_or(OfferError::Invalid("invalid offer list"))?;

    let mut seen = HashSet::new();
    for offer in offers {
        let o = offer
            .as_object()
            .ok_or(OfferError::Invalid("invalid offer fields"))?;
        let model = o
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| MODELS.contains(m))
            .ok_or(OfferError::Invalid("invalid offer fields"))?;
        let ok = o.get("provider").and_then(Value::as_str) == Some("command-code")
            && o.get("source").and_then(Value::as_str) == Some(URL)
            && o.get("description")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 450)
            && o.get("terms")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 500)
            && seen.insert(model);
        if !ok {
            return Err(OfferError::Invalid("invalid offer fields"));
        }
        if let Some(exp) = o.get("expires_date").filter(|v| !v.is_null()) {
            let s = exp
                .as_str()
                .ok_or(OfferError::Invalid("invalid offer expiry"))?;
            if parse_iso_date(s).is_none() {
                return Err(OfferError::Invalid("invalid offer expiry"));
            }
        }
    }
    Ok((observed, freshness))
}

pub fn bundled_offers() -> Result<Value, OfferError> {
    let path = find_plugin_asset("collector/offer-observations.json")
        .ok_or(OfferError::File(PrivateFileError::NotFound))?;
    let bytes = private_file::read_bounded(&path, MAX_BYTES, ReadMode::Regular)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| OfferError::Invalid("invalid offer observation schema"))
}

pub fn load(
    state_dir: &Path,
    now: DateTime<Utc>,
    fetcher: &dyn Fetcher,
) -> Result<Value, OfferError> {
    let path = state_dir.join("offer-observations.json");
    let mut cached: Option<Value> = None;
    if let Ok(bytes) = private_file::read_bounded(&path, MAX_BYTES, ReadMode::Regular) {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
            if let Ok((observed, freshness)) = validate_observation(&val, now, true) {
                let age_ms = (now - observed).num_milliseconds();
                if age_ms >= 0 && age_ms < freshness * 1000 {
                    return Ok(val);
                }
                cached = Some(val);
            }
        }
    }

    let fetched = fetcher
        .get(URL, &[("User-Agent", "TMOS-AI-Usage/0.3")], MAX_BYTES)
        .map_err(OfferError::Fetch)
        .and_then(|raw| parse(&raw, now))
        .and_then(|result| {
            private_file::ensure_private_dir(state_dir)?;
            private_file::write_json_atomic(&path, &result, false)?;
            Ok(result)
        });
    match fetched {
        Ok(result) => Ok(result),
        Err(_) => {
            if let Some(prev) = cached {
                return Ok(prev);
            }
            let bundled = bundled_offers()?;
            let _ = validate_observation(&bundled, now, false)?;
            Ok(bundled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 24, 0, 0, 0).unwrap()
    }

    struct OkFetch(Vec<u8>);
    impl Fetcher for OkFetch {
        fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            Ok(self.0.clone())
        }
    }

    struct FailFetch;
    impl Fetcher for FailFetch {
        fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            Err(FetchError::Http)
        }
    }

    #[test]
    fn only_explicit_banners_outside_scripts_and_expiry_parsed() {
        let now = fixed_now();
        let raw = b"<script>DEAL typesafe/jev free</script><style>DEAL grok-4.7 free</style><div>DEAL <code>stealth/space-bunny-alpha</code> is free through September 28th. Requests on this model cost no credits.</div><div>DEAL minimax-m3 2x usage through Sep 31.</div> How it works";
        let result = parse(raw, now).unwrap();
        let models: Vec<&str> = result["offers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect();
        assert_eq!(models, vec!["minimax-m3", "stealth/space-bunny-alpha"]);
        assert_eq!(result["offers"][0]["expires_date"], Value::Null);
        assert_eq!(result["offers"][1]["expires_date"], "2026-09-28");
        assert!(result.get("routing_authorized").is_none());

        assert!(parse(b"<p>minimax-m3 price table</p>", now).is_err());
        assert!(parse(&[0xff, 0xfe], now).is_err());
    }

    #[test]
    fn failed_refresh_preserves_previous_timestamp_and_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let now = fixed_now();
        let raw = b"DEAL minimax-m3 2x usage. How it works".to_vec();
        let first = load(dir.path(), now, &OkFetch(raw)).unwrap();
        let second = load(dir.path(), now + Duration::days(1), &FailFetch).unwrap();
        assert_eq!(first["observed_at"], second["observed_at"]);
        assert_eq!(
            fs::metadata(dir.path().join("offer-observations.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn malformed_recent_cache_is_refetched_before_display() {
        let dir = tempfile::tempdir().unwrap();
        let now = fixed_now();
        let raw = b"DEAL minimax-m3 2x usage. How it works".to_vec();
        let mut tampered = parse(&raw, now).unwrap();
        tampered["offers"][0]["source"] = json!("https://attacker.invalid");
        fs::write(
            dir.path().join("offer-observations.json"),
            tampered.to_string(),
        )
        .unwrap();

        let result = load(dir.path(), now, &OkFetch(raw.clone())).unwrap();
        assert_eq!(result["source_sha256"], sha256_hex(&raw));
        assert_eq!(result["offers"][0]["source"], URL);
    }

    #[test]
    fn size_limit_future_cache_and_duplicate_models_are_enforced() {
        let now = fixed_now();
        let banner = b"DEAL minimax-m3 2x usage. How it works";
        let mut exact = vec![b' '; MAX_BYTES - banner.len()];
        exact.extend_from_slice(banner);
        assert!(parse(&exact, now).is_ok());
        exact.push(b' ');
        assert!(parse(&exact, now).is_err());

        let future = parse(banner, now + Duration::seconds(60)).unwrap();
        assert!(validate_observation(&future, now, true).is_err());

        let mut dup = parse(banner, now).unwrap();
        let item = dup["offers"][0].clone();
        dup["offers"].as_array_mut().unwrap().push(item);
        assert!(validate_observation(&dup, now, true).is_err());
    }

    #[test]
    fn bundled_fallback_used_when_no_cache_and_fetch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let later = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        let result = load(dir.path(), later, &FailFetch).unwrap();
        assert_eq!(result["observed_at"], "2026-09-24T18:07:26Z");
        assert_eq!(result["offers"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn fresh_cache_is_reused_without_fetching() {
        struct MustNotFetch;
        impl Fetcher for MustNotFetch {
            fn get(&self, _: &str, _: &[(&str, &str)], _: usize) -> Result<Vec<u8>, FetchError> {
                panic!("fetcher must not be called when cache is fresh");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let now = fixed_now();
        let raw = b"DEAL minimax-m3 2x usage. How it works".to_vec();
        let first = load(dir.path(), now, &OkFetch(raw)).unwrap();
        let second = load(dir.path(), now + Duration::seconds(60), &MustNotFetch).unwrap();
        assert_eq!(first, second);
    }
}
