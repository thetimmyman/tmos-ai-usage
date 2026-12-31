//! Private USD invoice ledger. Cash paid and elapsed service-period expense remain
//! separate, computed with exact integer arithmetic in cents and 10^-18 USD.

use crate::private_file::{self, LockMode, PrivateFileError, ReadMode};
use crate::report::{iso_utc_offset, parse_timestamp_utc};
use crate::schema::{is_hex64, parse_iso_date, sha256_hex};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Number, Value};
use std::collections::HashSet;
use std::path::Path;

pub const MAX_EVIDENCE_BYTES: usize = 20 * 1024 * 1024;
const MAX_LEDGER_BYTES: usize = 20 * 1024 * 1024;
const MAX_USD_CENTS: u64 = 100_000_000_000;
const SCALE_FROM_CENTS: u128 = 10_000_000_000_000_000; // 10^16 -> 10^-18 USD
const HALF_MILLIONTH: u128 = 500_000_000_000;
const ONE_MILLIONTH: u128 = 1_000_000_000_000;

const SUMMARY_NOTE: &str = "Observed invoices only. Payments include tax, fees and discounts. Known service periods are allocated by elapsed time; date-only invoice boundaries use midnight UTC as an accounting convention; missing invoices and service dates prevent complete period cost.";
const ATTACH_ERROR_NOTE: &str = "Billing evidence unavailable or invalid. No complete period cost.";

#[derive(Debug, thiserror::Error)]
pub enum BillingError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
    #[error("cannot read the {0} file: {1}")]
    Input(&'static str, PrivateFileError),
}

fn valid_id(s: &str) -> bool {
    (1..=120).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Parse a finite, nonnegative USD value exact to whole cents (<= $1,000,000,000.00).
pub fn parse_cents(value: &Value) -> Result<u64, BillingError> {
    let err = || BillingError::Invalid("USD must be finite, nonnegative, and exact cents");
    let raw = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return Err(err()),
    };
    let s = raw.trim();
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, s.get(1..).unwrap_or("")),
        Some(b'+') => (false, s.get(1..).unwrap_or("")),
        Some(_) => (false, s),
        None => return Err(err()),
    };
    let (mantissa, exp_val): (&str, i64) = match body.find(['e', 'E']) {
        Some(idx) => {
            let exp: i64 = body
                .get(idx + 1..)
                .unwrap_or("")
                .parse()
                .map_err(|_| err())?;
            (body.get(..idx).unwrap_or(""), exp)
        }
        None => (body, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(err());
    }
    let digits = format!("{int_part}{frac_part}");
    let trimmed_start = digits.trim_start_matches('0');
    if trimmed_start.is_empty() {
        return Ok(0);
    }
    if negative {
        return Err(err());
    }
    let trimmed = trimmed_start.trim_end_matches('0');
    let trailing = trimmed_start.len() - trimmed.len();
    let scale = exp_val
        .checked_sub(i64::try_from(frac_part.len()).map_err(|_| err())?)
        .and_then(|v| v.checked_add(i64::try_from(trailing).ok()?))
        .and_then(|v| v.checked_add(2))
        .ok_or_else(err)?;
    if scale < 0 || trimmed.len() as i64 + scale > 12 {
        return Err(err());
    }
    let mut cents: u64 = trimmed.parse().map_err(|_| err())?;
    for _ in 0..scale {
        cents = cents.checked_mul(10).ok_or_else(err)?;
    }
    (cents <= MAX_USD_CENTS).then_some(cents).ok_or_else(err)
}

fn decimal_to_json(whole: u128, frac: u128, width: usize) -> Result<Value, BillingError> {
    let text = format!("{whole}.{frac:0width$}");
    let val: f64 = text
        .parse()
        .map_err(|_| BillingError::Invalid("numeric overflow"))?;
    Number::from_f64(val)
        .map(Value::Number)
        .ok_or(BillingError::Invalid("numeric overflow"))
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Exact `round_half_up(a * b / d)` for `b <= d` and `d > 0` via 256-bit product.
fn mul_div_round_half_up(a: u128, b: u128, d: u128) -> Option<u128> {
    if d == 0 || b > d {
        return None;
    }
    if a == 0 || b == 0 {
        return Some(0);
    }
    let mask = 0xFFFF_FFFF_FFFF_FFFFu128;
    let (a_lo, a_hi, b_lo, b_hi) = (a & mask, a >> 64, b & mask, b >> 64);
    let (p0, p1, p2, p3) = (a_lo * b_lo, a_lo * b_hi, a_hi * b_lo, a_hi * b_hi);
    let mid = (p0 >> 64) + (p1 & mask) + (p2 & mask);
    let lo = (p0 & mask) | (mid << 64);
    let hi = p3 + (p1 >> 64) + (p2 >> 64) + (mid >> 64);

    let (mut rem, mut quot) = (hi, 0u128);
    for bit in (0..128).rev() {
        let top = rem >> 127;
        rem = (rem << 1) | ((lo >> bit) & 1);
        quot <<= 1;
        if top != 0 || rem >= d {
            rem = rem.wrapping_sub(d);
            quot |= 1;
        }
    }
    if rem >= d - rem {
        quot = quot.checked_add(1)?;
    }
    Some(quot)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedInvoice {
    pub id: String,
    pub provider: String,
    pub paid_at: DateTime<Utc>,
    pub paid_at_iso: String,
    pub base_cents: u64,
    pub discount_cents: u64,
    pub tax_cents: u64,
    pub fees_cents: u64,
    pub paid_cents: u64,
    pub service_start: Option<DateTime<Utc>>,
    pub service_end: Option<DateTime<Utc>>,
    pub service_start_iso: Option<String>,
    pub service_end_iso: Option<String>,
    pub service_precision: String,
    pub source_ref: String,
    pub source_sha256: String,
}

impl NormalizedInvoice {
    fn to_ledger_json(&self) -> Result<Value, BillingError> {
        Ok(json!({
            "id": self.id,
            "provider": self.provider,
            "currency": "USD",
            "paid_at": self.paid_at_iso,
            "base_usd": decimal_to_json(u128::from(self.base_cents / 100), u128::from(self.base_cents % 100), 2)?,
            "discount_usd": decimal_to_json(u128::from(self.discount_cents / 100), u128::from(self.discount_cents % 100), 2)?,
            "tax_usd": decimal_to_json(u128::from(self.tax_cents / 100), u128::from(self.tax_cents % 100), 2)?,
            "fees_usd": decimal_to_json(u128::from(self.fees_cents / 100), u128::from(self.fees_cents % 100), 2)?,
            "paid_usd": decimal_to_json(u128::from(self.paid_cents / 100), u128::from(self.paid_cents % 100), 2)?,
            "service_start": self.service_start_iso,
            "service_end": self.service_end_iso,
            "service_precision": self.service_precision,
            "source_ref": self.source_ref,
            "source_sha256": self.source_sha256,
        }))
    }

    fn to_projection_json(&self) -> Result<Value, BillingError> {
        Ok(json!({
            "paid_at": self.paid_at_iso,
            "base_usd": decimal_to_json(u128::from(self.base_cents / 100), u128::from(self.base_cents % 100), 2)?,
            "discount_usd": decimal_to_json(u128::from(self.discount_cents / 100), u128::from(self.discount_cents % 100), 2)?,
            "tax_usd": decimal_to_json(u128::from(self.tax_cents / 100), u128::from(self.tax_cents % 100), 2)?,
            "fees_usd": decimal_to_json(u128::from(self.fees_cents / 100), u128::from(self.fees_cents % 100), 2)?,
            "paid_usd": decimal_to_json(u128::from(self.paid_cents / 100), u128::from(self.paid_cents % 100), 2)?,
            "service_start": self.service_start_iso,
            "service_end": self.service_end_iso,
            "service_precision": self.service_precision,
        }))
    }
}

pub fn normalize(record: &Value) -> Result<NormalizedInvoice, BillingError> {
    let obj = record
        .as_object()
        .ok_or(BillingError::Invalid("expected invoice object"))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| valid_id(s))
        .ok_or(BillingError::Invalid("invalid id"))?
        .to_string();
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| valid_id(s))
        .ok_or(BillingError::Invalid("invalid provider"))?
        .to_string();
    if obj.get("currency").and_then(Value::as_str) != Some("USD") {
        return Err(BillingError::Invalid(
            "only documented USD receipts supported",
        ));
    }
    let paid_at = obj
        .get("paid_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_utc)
        .ok_or(BillingError::Invalid("timestamp must include timezone"))?;

    let req_cents = |k: &str| {
        obj.get(k)
            .ok_or(BillingError::Invalid("invalid USD amount"))
            .and_then(parse_cents)
    };
    let (base, discount, tax, paid) = (
        req_cents("base_usd")?,
        req_cents("discount_usd")?,
        req_cents("tax_usd")?,
        req_cents("paid_usd")?,
    );
    let fees = obj
        .get("fees_usd")
        .map(parse_cents)
        .transpose()?
        .unwrap_or(0);
    if discount > base {
        return Err(BillingError::Invalid("discount exceeds invoice base"));
    }
    let reconciled = (base - discount)
        .checked_add(tax)
        .and_then(|v| v.checked_add(fees))
        .ok_or(BillingError::Invalid("numeric overflow"))?;
    if reconciled != paid {
        return Err(BillingError::Invalid("invoice amounts do not reconcile"));
    }

    let endpoint = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok((!s.is_empty()).then_some(s.as_str())),
        Some(_) => Err(BillingError::Invalid("invalid service endpoint")),
    };
    let (raw_start, raw_end) = (endpoint("service_start")?, endpoint("service_end")?);
    if raw_start.is_some() != raw_end.is_some() {
        return Err(BillingError::Invalid(
            "service interval requires both endpoints",
        ));
    }
    let precision = match obj.get("service_precision") {
        None => "timestamp".to_string(),
        Some(Value::String(s)) if s == "timestamp" || s == "calendar_date_utc" => s.clone(),
        Some(_) => return Err(BillingError::Invalid("invalid service precision")),
    };

    let (service_start, service_end, service_start_iso, service_end_iso) =
        if let (Some(s_raw), Some(e_raw)) = (raw_start, raw_end) {
            let resolve_ep = |raw: &str| {
                let text = if precision == "calendar_date_utc" && parse_iso_date(raw).is_some() {
                    format!("{raw}T00:00:00Z")
                } else {
                    raw.to_string()
                };
                parse_timestamp_utc(&text)
                    .ok_or(BillingError::Invalid("timestamp must include timezone"))
            };
            let (s_dt, e_dt) = (resolve_ep(s_raw)?, resolve_ep(e_raw)?);
            if s_dt >= e_dt {
                return Err(BillingError::Invalid("invalid service interval"));
            }
            (
                Some(s_dt),
                Some(e_dt),
                Some(iso_utc_offset(s_dt)),
                Some(iso_utc_offset(e_dt)),
            )
        } else {
            (None, None, None, None)
        };

    let source_ref = obj
        .get("source_ref")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 2000)
        .ok_or(BillingError::Invalid("source reference required"))?
        .to_string();
    let source_sha256 = obj
        .get("source_sha256")
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
        .ok_or(BillingError::Invalid("source evidence digest required"))?
        .to_string();

    Ok(NormalizedInvoice {
        id,
        provider,
        paid_at,
        paid_at_iso: iso_utc_offset(paid_at),
        base_cents: base,
        discount_cents: discount,
        tax_cents: tax,
        fees_cents: fees,
        paid_cents: paid,
        service_start,
        service_end,
        service_start_iso,
        service_end_iso,
        service_precision: precision,
        source_ref,
        source_sha256,
    })
}

fn read_evidence(
    path: &Path,
    max_bytes: usize,
    require_private: bool,
) -> Result<Vec<u8>, BillingError> {
    let res = if require_private {
        private_file::read_private_bounded(path, max_bytes)
    } else {
        private_file::read_bounded(path, max_bytes, ReadMode::Regular)
    };
    let bytes = match res {
        Ok(b) => b,
        Err(PrivateFileError::TooLarge) => {
            return Err(BillingError::Invalid(
                "invoice evidence must be nonempty and at most 20 MiB",
            ))
        }
        Err(PrivateFileError::NotRegular) => {
            return Err(BillingError::Invalid(
                "invoice evidence must be a regular file",
            ))
        }
        Err(
            PrivateFileError::UnsafePermissions
            | PrivateFileError::NotOwned
            | PrivateFileError::Symlink,
        ) if require_private => {
            return Err(BillingError::Invalid(
                "billing evidence must be private regular file",
            ))
        }
        Err(err) => return Err(BillingError::Input("evidence", err)),
    };
    if bytes.is_empty() {
        return Err(BillingError::Invalid(
            "invoice evidence must be nonempty and at most 20 MiB",
        ));
    }
    Ok(bytes)
}

fn load_ledger(path: &Path) -> Result<Vec<Value>, BillingError> {
    let raw = match private_file::read_bounded(path, MAX_LEDGER_BYTES, ReadMode::Regular) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => return Ok(Vec::new()),
        Err(err) => return Err(BillingError::File(err)),
    };
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|_| BillingError::Invalid("invalid billing ledger"))?;
    let obj = val
        .as_object()
        .ok_or(BillingError::Invalid("invalid billing ledger"))?;
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(BillingError::Invalid("invalid billing ledger"));
    }
    let invoices = obj
        .get("invoices")
        .and_then(Value::as_array)
        .ok_or(BillingError::Invalid("invalid billing ledger"))?;
    if invoices.iter().any(|r| !r.is_object()) {
        return Err(BillingError::Invalid("invalid invoice row"));
    }
    Ok(invoices.clone())
}

pub fn import_invoice_with_limit(
    state_dir: &Path,
    record: &Value,
    evidence_path: &Path,
    max_evidence_bytes: usize,
) -> Result<bool, BillingError> {
    let obj = record
        .as_object()
        .ok_or(BillingError::Invalid("expected invoice object"))?;
    let raw = read_evidence(evidence_path, max_evidence_bytes, false)?;
    let digest = sha256_hex(&raw);
    if let Some(sha) = obj.get("source_sha256").filter(|v| !v.is_null()) {
        if sha.as_str() != Some(digest.as_str()) {
            return Err(BillingError::Invalid("source evidence digest mismatch"));
        }
    }
    let mut with_digest = obj.clone();
    with_digest.insert("source_sha256".to_string(), Value::String(digest.clone()));
    let row = normalize(&Value::Object(with_digest))?;

    private_file::ensure_private_dir(state_dir)?;
    let _lock = private_file::lock_file(&state_dir.join("billing.lock"), LockMode::Exclusive)?;
    let ledger_path = state_dir.join("billing-ledger.json");
    let mut invoices = load_ledger(&ledger_path)?;
    let evidence_dir = state_dir.join("billing-evidence");

    if let Some(old) = invoices.iter().find(|r| {
        r.get("provider").and_then(Value::as_str) == Some(row.provider.as_str())
            && r.get("id").and_then(Value::as_str) == Some(row.id.as_str())
    }) {
        let old_sha = old
            .get("source_sha256")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
            .ok_or(BillingError::Invalid("source evidence digest required"))?;
        let stored = read_evidence(&evidence_dir.join(old_sha), max_evidence_bytes, false)?;
        if sha256_hex(&stored) != old_sha {
            return Err(BillingError::Invalid("stored billing evidence changed"));
        }
        if normalize(old)? != row {
            return Err(BillingError::Invalid(
                "conflicting invoice ID; preserve original evidence",
            ));
        }
        return Ok(false);
    }

    if invoices
        .iter()
        .any(|r| r.get("source_sha256").and_then(Value::as_str) == Some(digest.as_str()))
    {
        return Err(BillingError::Invalid(
            "evidence already attributed to another invoice",
        ));
    }

    private_file::ensure_private_dir(&evidence_dir)?;
    let target = evidence_dir.join(&digest);
    if !private_file::write_immutable_atomic(&target, &raw)? {
        let stored = read_evidence(&target, max_evidence_bytes, false)?;
        if sha256_hex(&stored) != digest {
            return Err(BillingError::Invalid("stored billing evidence changed"));
        }
    }

    invoices.push(row.to_ledger_json()?);
    private_file::write_json_atomic(
        &ledger_path,
        &json!({"version": 1, "invoices": invoices}),
        false,
    )?;
    Ok(true)
}

pub fn import_invoice(
    state_dir: &Path,
    record: &Value,
    evidence_path: &Path,
) -> Result<bool, BillingError> {
    import_invoice_with_limit(state_dir, record, evidence_path, MAX_EVIDENCE_BYTES)
}

pub fn import_invoice_file(
    state_dir: &Path,
    invoice_path: &Path,
    evidence_path: &Path,
) -> Result<bool, BillingError> {
    let raw = private_file::read_bounded(invoice_path, MAX_LEDGER_BYTES, ReadMode::Regular)
        .map_err(|err| BillingError::Input("invoice", err))?;
    let record: Value = serde_json::from_slice(&raw)
        .map_err(|_| BillingError::Invalid("expected invoice object"))?;
    import_invoice(state_dir, &record, evidence_path)
}

fn duration_nanos(d: Duration) -> Option<u128> {
    let secs = u128::try_from(d.num_seconds()).ok()?;
    let subsec = u128::try_from(d.subsec_nanos()).ok()?;
    secs.checked_mul(1_000_000_000)?.checked_add(subsec)
}

pub fn summary_with_limit(
    state_dir: &Path,
    provider: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    max_evidence_bytes: usize,
) -> Result<Value, BillingError> {
    if start >= end {
        return Err(BillingError::Invalid("invalid report interval"));
    }
    let invoices = load_ledger(&state_dir.join("billing-ledger.json"))?;
    let evidence_dir = state_dir.join("billing-evidence");

    let (mut seen_ids, mut seen_ev) = (HashSet::new(), HashSet::new());
    let mut rows: Vec<(DateTime<Utc>, Value)> = Vec::new();
    let (mut cash_cents, mut expense_scaled) = (0u64, 0u128);
    let (mut unknown, mut known) = (0usize, 0usize);

    for source in &invoices {
        if source.get("provider").and_then(Value::as_str) != Some(provider) {
            continue;
        }
        let row = normalize(source)?;
        if !seen_ids.insert(row.id.clone()) {
            return Err(BillingError::Invalid("duplicate invoice"));
        }
        if !seen_ev.insert(row.source_sha256.clone()) {
            return Err(BillingError::Invalid("duplicate invoice evidence"));
        }
        let raw = read_evidence(
            &evidence_dir.join(&row.source_sha256),
            max_evidence_bytes,
            true,
        )?;
        if sha256_hex(&raw) != row.source_sha256 {
            return Err(BillingError::Invalid("billing evidence changed"));
        }

        let in_period = start <= row.paid_at && row.paid_at < end;
        let mut overlap = false;
        if let (Some(a), Some(b)) = (row.service_start, row.service_end) {
            let (ov_start, ov_end) = (start.max(a), end.min(b));
            if ov_end > ov_start {
                overlap = true;
                let ov_ns = duration_nanos(ov_end - ov_start)
                    .ok_or(BillingError::Invalid("numeric overflow"))?;
                let span_ns =
                    duration_nanos(b - a).ok_or(BillingError::Invalid("numeric overflow"))?;
                let g = gcd_u128(ov_ns, span_ns);
                let alloc = mul_div_round_half_up(
                    u128::from(row.paid_cents) * SCALE_FROM_CENTS,
                    ov_ns / g,
                    span_ns / g,
                )
                .ok_or(BillingError::Invalid("numeric overflow"))?;
                expense_scaled = expense_scaled
                    .checked_add(alloc)
                    .ok_or(BillingError::Invalid("numeric overflow"))?;
            }
            if in_period || overlap {
                known += 1;
            }
        } else if row.paid_at < end {
            unknown += 1;
        }
        if in_period {
            cash_cents = cash_cents
                .checked_add(row.paid_cents)
                .ok_or(BillingError::Invalid("numeric overflow"))?;
        }
        if in_period || overlap {
            rows.push((row.paid_at, row.to_projection_json()?));
        }
    }

    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    let projected: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    let cash_paid = if projected.is_empty() {
        Value::Null
    } else {
        decimal_to_json(
            u128::from(cash_cents / 100),
            u128::from(cash_cents % 100),
            2,
        )?
    };
    let allocated = if known > 0 {
        let millionths = expense_scaled
            .checked_add(HALF_MILLIONTH)
            .ok_or(BillingError::Invalid("numeric overflow"))?
            / ONE_MILLIONTH;
        decimal_to_json(millionths / 1_000_000, millionths % 1_000_000, 6)?
    } else {
        Value::Null
    };

    Ok(json!({
        "period_start": iso_utc_offset(start),
        "period_end": iso_utc_offset(end),
        "cash_paid_usd": cash_paid,
        "allocated_known_usd": allocated,
        "unknown_service_periods": unknown,
        "coverage_complete": false,
        "invoices": projected,
        "note": SUMMARY_NOTE,
    }))
}

pub fn summary(
    state_dir: &Path,
    provider: &str,
    start: &str,
    end: &str,
) -> Result<Value, BillingError> {
    let start_dt = parse_timestamp_utc(start)
        .ok_or(BillingError::Invalid("timestamp must include timezone"))?;
    let end_dt =
        parse_timestamp_utc(end).ok_or(BillingError::Invalid("timestamp must include timezone"))?;
    summary_with_limit(state_dir, provider, start_dt, end_dt, MAX_EVIDENCE_BYTES)
}

pub fn attach(document: &mut Value, state_dir: &Path, now: DateTime<Utc>) {
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    let start = now - Duration::days(30);
    for row in providers {
        let Some(provider) = row
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let billing = summary_with_limit(state_dir, &provider, start, now, MAX_EVIDENCE_BYTES)
            .unwrap_or_else(|_| {
                json!({
                    "coverage_complete": false,
                    "invoices": [],
                    "note": ATTACH_ERROR_NOTE,
                })
            });
        if let Some(obj) = row.as_object_mut() {
            obj.insert("billing".to_string(), billing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn sample_row() -> Value {
        json!({
            "id": "inv-1",
            "provider": "codex",
            "currency": "USD",
            "paid_at": "2026-09-23T12:47:17Z",
            "base_usd": 100,
            "discount_usd": 10,
            "tax_usd": 5,
            "paid_usd": 95,
            "service_start": null,
            "service_end": null,
            "source_ref": "private-source-note"
        })
    }

    #[test]
    fn receipt_reconciliation_unknown_interval_and_privacy() {
        let dir = tempfile::tempdir().unwrap();
        let evidence = dir.path().join("receipt.txt");
        fs::write(&evidence, b"Synthetic invoice evidence").unwrap();

        assert!(import_invoice(dir.path(), &sample_row(), &evidence).unwrap());
        assert!(!import_invoice(dir.path(), &sample_row(), &evidence).unwrap());

        let rep = summary(
            dir.path(),
            "codex",
            "2026-09-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(rep["cash_paid_usd"], 95.0);
        assert_eq!(rep["unknown_service_periods"], 1);
        assert_eq!(rep["allocated_known_usd"], Value::Null);
        assert_eq!(rep["coverage_complete"], false);
        assert!(!rep.to_string().contains("private-source-note"));
        assert_eq!(
            fs::metadata(dir.path().join("billing-ledger.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let mut mismatched = sample_row();
        mismatched["paid_usd"] = json!(200);
        assert!(import_invoice(dir.path(), &mismatched, &evidence).is_err());

        // Same evidence cannot be attributed to a second invoice ID.
        let mut second = sample_row();
        second["id"] = json!("inv-2");
        assert!(import_invoice(dir.path(), &second, &evidence).is_err());
    }

    #[test]
    fn service_allocation_exact_thirds_and_prepaid_future_service() {
        let dir = tempfile::tempdir().unwrap();
        let ev1 = dir.path().join("r1");
        fs::write(&ev1, b"annual-evidence").unwrap();
        let annual = json!({
            "id": "inv-annual", "provider": "codex", "currency": "USD",
            "paid_at": "2026-08-01T00:00:00Z", "base_usd": 365, "discount_usd": 0,
            "tax_usd": 0, "paid_usd": 365, "service_start": "2026-08-01T00:00:00Z",
            "service_end": "2027-08-01T00:00:00Z", "source_ref": "annual-ref"
        });
        import_invoice(dir.path(), &annual, &ev1).unwrap();
        let rep = summary(
            dir.path(),
            "codex",
            "2026-09-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(rep["cash_paid_usd"], 0.0);
        assert_eq!(rep["allocated_known_usd"], 30.0);

        // Paid in September for October service -> cash paid in Sep, allocated_known_usd is 0.0.
        let dir_pre = tempfile::tempdir().unwrap();
        let ev_pre = dir_pre.path().join("pre");
        fs::write(&ev_pre, b"prepaid").unwrap();
        let prepaid = json!({
            "id": "inv-pre", "provider": "codex", "currency": "USD",
            "paid_at": "2026-09-15T00:00:00Z", "base_usd": 20, "discount_usd": 0,
            "tax_usd": 0, "paid_usd": 20, "service_start": "2026-10-01",
            "service_end": "2026-11-01", "service_precision": "calendar_date_utc",
            "source_ref": "pre-ref"
        });
        import_invoice(dir_pre.path(), &prepaid, &ev_pre).unwrap();
        let pre_rep = summary(
            dir_pre.path(),
            "codex",
            "2026-09-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(pre_rep["cash_paid_usd"], 20.0);
        assert_eq!(pre_rep["allocated_known_usd"], 0.0);

        // Three $1 invoices over 3-day service periods overlapping 1 day -> exact $1.00.
        let dir2 = tempfile::tempdir().unwrap();
        for i in 1..=3 {
            let ev = dir2.path().join(format!("e{i}"));
            fs::write(&ev, format!("ev-{i}")).unwrap();
            let inv = json!({
                "id": format!("third-{i}"), "provider": "codex", "currency": "USD",
                "paid_at": "2026-09-01T00:00:00Z", "base_usd": 1, "discount_usd": 0,
                "tax_usd": 0, "paid_usd": 1, "service_start": "2026-09-01",
                "service_end": "2026-09-04", "service_precision": "calendar_date_utc",
                "source_ref": "ref"
            });
            import_invoice(dir2.path(), &inv, &ev).unwrap();
        }
        let exact = summary(
            dir2.path(),
            "codex",
            "2026-09-01T00:00:00Z",
            "2026-09-02T00:00:00Z",
        )
        .unwrap();
        assert_eq!(exact["allocated_known_usd"], 1.0);
    }

    #[test]
    fn invalid_amounts_intervals_and_conflicting_ids_are_rejected() {
        for bad in [
            json!(true),
            json!(-1),
            json!("1.001"),
            json!("1e100"),
            json!("1000000000.01"),
            json!("nan"),
        ] {
            assert!(parse_cents(&bad).is_err(), "accepted {bad}");
        }
        assert_eq!(parse_cents(&json!("1000000000")).unwrap(), MAX_USD_CENTS);
        assert_eq!(parse_cents(&json!("0.01")).unwrap(), 1);

        let sha = "a".repeat(64);
        for (start, end) in [
            (json!("2026-09-01"), json!("2026-10-01")),
            (json!("2026-09-01T00:00:00Z"), Value::Null),
            (json!(0), json!(false)),
            (json!("2026-10-01T00:00:00Z"), json!("2026-09-01T00:00:00Z")),
        ] {
            let mut r = sample_row();
            r["source_sha256"] = json!(sha);
            r["service_start"] = start;
            r["service_end"] = end;
            assert!(normalize(&r).is_err());
        }

        let dir = tempfile::tempdir().unwrap();
        let ev = dir.path().join("ev");
        fs::write(&ev, b"ev").unwrap();
        import_invoice(dir.path(), &sample_row(), &ev).unwrap();
        let mut conflicting = sample_row();
        conflicting["paid_at"] = json!("2026-09-24T00:00:00Z");
        assert!(import_invoice(dir.path(), &conflicting, &ev).is_err());
        assert!(summary(
            dir.path(),
            "codex",
            "2026-10-01T00:00:00Z",
            "2026-09-01T00:00:00Z"
        )
        .is_err());
    }

    #[test]
    fn corruption_evidence_limits_non_regular_and_non_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let ev = dir.path().join("ev");
        fs::write(&ev, b"").unwrap();
        assert!(import_invoice(dir.path(), &sample_row(), &ev).is_err());

        let folder = dir.path().join("not-a-file");
        fs::create_dir(&folder).unwrap();
        assert!(import_invoice(dir.path(), &sample_row(), &folder).is_err());

        fs::write(&ev, b"1234").unwrap();
        assert!(import_invoice_with_limit(dir.path(), &sample_row(), &ev, 3).is_err());
        assert!(!dir.path().join("billing-ledger.json").exists());

        assert!(import_invoice_with_limit(dir.path(), &sample_row(), &ev, 4).unwrap());
        let start = Utc.with_ymd_and_hms(2026, 9, 1, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        assert!(summary_with_limit(dir.path(), "codex", start, end, 3).is_err());

        let stored = fs::read_dir(dir.path().join("billing-evidence"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // World-readable stored evidence is rejected by summary.
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(summary_with_limit(dir.path(), "codex", start, end, 100).is_err());
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o600)).unwrap();

        fs::write(&stored, b"tampered").unwrap();
        assert!(summary_with_limit(dir.path(), "codex", start, end, 100).is_err());
        assert!(import_invoice(dir.path(), &sample_row(), &ev).is_err());

        let mut doc = json!({"providers": [{"provider": "codex"}]});
        attach(&mut doc, dir.path(), end);
        assert_eq!(doc["providers"][0]["billing"]["coverage_complete"], false);
        assert_eq!(doc["providers"][0]["billing"]["note"], ATTACH_ERROR_NOTE);

        // Missing ledger summary returns null cash/allocated and empty invoice list.
        let empty = tempfile::tempdir().unwrap();
        let empty_rep = summary(
            empty.path(),
            "codex",
            "2026-09-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(empty_rep["cash_paid_usd"], Value::Null);
        assert_eq!(empty_rep["allocated_known_usd"], Value::Null);
        assert_eq!(empty_rep["invoices"], json!([]));

        // FIFO evidence file is rejected immediately without blocking.
        let fifo = empty.path().join("pipe.txt");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        assert!(import_invoice(empty.path(), &sample_row(), &fifo).is_err());
    }
}
