use crate::schema::{MAX_RESPONSE_BYTES, TIMEOUT_S, USER_AGENT};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("{0}")]
    InvalidScheme(String),
    #[error("HTTP {code}")]
    HttpStatus {
        code: u16,
        retry_after: Option<String>,
    },
    #[error("{0}")]
    ResponseTooLarge(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    InvalidJson(String),
}

impl HttpError {
    /// The short failure name a provider note shows: an answer that arrived but could not be used
    /// is named apart from one that never arrived.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::HttpStatus { .. } => "HTTPError",
            Self::Timeout(_) => "TimeoutError",
            Self::ResponseTooLarge(_) => "ResponseTooLarge",
            Self::InvalidScheme(_) | Self::InvalidJson(_) => "ValueError",
            Self::Network(_) => "URLError",
        }
    }
}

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

    let safe_timeout = if timeout_s.is_finite() {
        timeout_s.clamp(0.05, 86_400.0)
    } else {
        86_400.0
    };
    let timeout = Duration::from_secs_f64(safe_timeout);
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .accept_encoding(ureq::config::AutoHeaderValue::None)
        .timeout_global(Some(timeout))
        .build();
    let agent: ureq::Agent = config.into();

    let mut req = agent.get(url_str);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let deadline = Instant::now() + timeout;
    let resp = req.call().map_err(|err| match err {
        ureq::Error::Timeout(_) => {
            HttpError::Timeout(format!("response body not complete within {timeout_s}s"))
        }
        ureq::Error::HostNotFound => HttpError::Network("host not found".to_string()),
        ureq::Error::ConnectionFailed => HttpError::Network("connection failed".to_string()),
        ureq::Error::Tls(_) => HttpError::Network("TLS handshake failed".to_string()),
        ureq::Error::Io(e) => HttpError::Network(e.kind().to_string()),
        _ => HttpError::Network("request failed".to_string()),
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
        if let Ok(declared) = cl.trim().parse::<u64>() {
            if declared > limit as u64 {
                return Err(HttpError::ResponseTooLarge(format!(
                    "response declared more than {limit} bytes; not read"
                )));
            }
        }
    }

    let mut reader = resp
        .into_body()
        .into_with_config()
        .limit((limit as u64).saturating_add(1))
        .reader();
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err(HttpError::Timeout(format!(
                "response body not complete within {timeout_s}s"
            )));
        }
        let remaining = limit.saturating_add(1).saturating_sub(out.len());
        let max_read = buf.len().min(remaining);
        let Some(slice) = buf.get_mut(..max_read) else {
            return Err(HttpError::ResponseTooLarge(format!(
                "response exceeded {limit} bytes; not parsed"
            )));
        };
        match reader.read(slice) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(chunk) = buf.get(..n) {
                    out.extend_from_slice(chunk);
                }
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
            Err(e) => {
                let exceeds = e
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<ureq::Error>())
                    .is_some_and(|ue| matches!(ue, ureq::Error::BodyExceedsLimit(_)))
                    || e.to_string().to_ascii_lowercase().contains("body exceeds");
                if exceeds {
                    return Err(HttpError::ResponseTooLarge(format!(
                        "response exceeded {limit} bytes; not parsed"
                    )));
                }
                if Instant::now() >= deadline
                    || e.to_string().to_ascii_lowercase().contains("timeout")
                {
                    return Err(HttpError::Timeout(format!(
                        "response body not complete within {timeout_s}s"
                    )));
                }
                return Err(HttpError::Network(e.kind().to_string()));
            }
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
            hdrs.retain(|existing, _| !existing.eq_ignore_ascii_case(k));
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
        .map_err(|_| HttpError::InvalidJson("response was not JSON".to_string()))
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
