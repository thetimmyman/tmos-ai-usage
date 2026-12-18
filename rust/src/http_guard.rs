use crate::schema::{MAX_RESPONSE_BYTES, TIMEOUT_S, USER_AGENT};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug)]
pub enum HttpError {
    InvalidScheme(String),
    HttpStatus {
        code: u16,
        retry_after: Option<String>,
    },
    ResponseTooLarge(String),
    Timeout(String),
    Network(String),
    InvalidJson(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::InvalidScheme(msg)
            | HttpError::ResponseTooLarge(msg)
            | HttpError::Timeout(msg)
            | HttpError::Network(msg)
            | HttpError::InvalidJson(msg) => write!(f, "{msg}"),
            HttpError::HttpStatus { code, .. } => write!(f, "HTTP {code}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Credentialed GET: no redirects followed, body strictly bounded to `limit` bytes,
/// total deadline enforced across connect, headers, and body read.
pub fn read_bounded(
    url_str: &str,
    headers: &HashMap<String, String>,
    timeout_s: f64,
    limit: usize,
) -> Result<Vec<u8>, HttpError> {
    let parsed = Url::parse(url_str).map_err(|_| {
        HttpError::InvalidScheme(
            "refusing to open a relative URL; only http(s) is read".to_string(),
        )
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(HttpError::InvalidScheme(format!(
            "refusing to open a {scheme} URL; only http(s) is read"
        )));
    }

    let timeout = Duration::from_secs_f64(timeout_s.max(0.05));
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build();
    let agent: ureq::Agent = config.into();

    let mut req = agent.get(url_str);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let deadline = Instant::now() + timeout;
    let resp = req.call().map_err(|err| match err {
        ureq::Error::Timeout(_) => HttpError::Timeout(format!(
            "response body not complete within {timeout_s}s"
        )),
        other => HttpError::Network(other.to_string()),
    })?;

    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let retry_after = resp
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        return Err(HttpError::HttpStatus {
            code: status,
            retry_after,
        });
    }

    if let Some(cl) = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(declared) = cl.trim().parse::<usize>() {
            if declared > limit {
                return Err(HttpError::ResponseTooLarge(format!(
                    "response declared more than {limit} bytes; not read"
                )));
            }
        }
    }

    let mut reader = resp.into_body().into_reader();
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err(HttpError::Timeout(format!(
                "response body not complete within {timeout_s}s"
            )));
        }
        let max_read = buf.len().min(limit + 1 - out.len());
        match reader.read(&mut buf[..max_read]) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > limit {
                    return Err(HttpError::ResponseTooLarge(format!(
                        "response exceeded {limit} bytes; not parsed"
                    )));
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                return Err(HttpError::Timeout(format!(
                    "response body not complete within {timeout_s}s"
                )));
            }
            Err(e) => return Err(HttpError::Network(e.to_string())),
        }
    }
    Ok(out)
}

/// GET one JSON document with optional Bearer token and extra headers.
pub fn http_json(
    url_str: &str,
    token: Option<&str>,
    extra_headers: Option<&HashMap<String, String>>,
    timeout_s: Option<f64>,
) -> Result<Value, HttpError> {
    let mut hdrs = HashMap::new();
    hdrs.insert("Accept".to_string(), "application/json".to_string());
    hdrs.insert("Content-Type".to_string(), "application/json".to_string());
    hdrs.insert("User-Agent".to_string(), USER_AGENT.to_string());
    if let Some(tok) = token {
        if !tok.is_empty() {
            hdrs.insert("Authorization".to_string(), format!("Bearer {tok}"));
        }
    }
    if let Some(extra) = extra_headers {
        for (k, v) in extra {
            hdrs.insert(k.clone(), v.clone());
        }
    }
    let raw = read_bounded(
        url_str,
        &hdrs,
        timeout_s.unwrap_or(TIMEOUT_S),
        MAX_RESPONSE_BYTES,
    )?;
    serde_json::from_slice(&raw)
        .map_err(|e| HttpError::InvalidJson(format!("response was not JSON: {e}")))
}

/// Optional GET: returns None on any error instead of failing.
pub fn try_json(
    url_str: &str,
    token: Option<&str>,
    extra_headers: Option<&HashMap<String, String>>,
    timeout_s: Option<f64>,
) -> Option<Value> {
    http_json(url_str, token, extra_headers, timeout_s).ok()
}
