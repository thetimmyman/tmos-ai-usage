//! Identifiers, timestamps, Python-compatible canonical JSON serialization,
//! and exact decimal money arithmetic for task records and strict publication.
pub use crate::schema::{is_hex64, sha256_hex};
use crate::schema::{iso, parse_utc_aware, py_json_compact};
use crate::tasks::TaskError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::cmp::Ordering;
use std::fs::File;
use std::io::Read;

pub const PROVIDERS: [&str; 6] = [
    "antigravity",
    "claude-code",
    "clinepass",
    "codex",
    "command-code",
    "opencode-go",
];

pub fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

pub fn is_supported_provider(p: &str) -> bool {
    PROVIDERS.contains(&p)
}

pub fn is_atom(s: &str) -> bool {
    s.as_bytes().split_first().is_some_and(|(&first, rest)| {
        s.len() <= 128
            && first.is_ascii_alphanumeric()
            && rest
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    })
}

pub fn is_context_value(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

pub fn is_execution_id(s: &str) -> bool {
    s.len() == 36
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f' | b'-'))
}

pub fn is_model_name(s: &str) -> bool {
    s.as_bytes().split_first().is_some_and(|(&first, rest)| {
        s.len() <= 80
            && first.is_ascii_alphanumeric()
            && rest.iter().all(|&b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b' ' | b'.' | b'/' | b'_' | b':' | b'+' | b'-')
            })
    })
}

pub fn validate_label(value: &str) -> Result<String, TaskError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || value.chars().count() > 120 || value.chars().any(|c| (c as u32) < 32) {
        return Err(TaskError::InvalidLabel);
    }
    Ok(trimmed.to_string())
}

pub fn new_uuid_v4() -> Result<String, TaskError> {
    let mut b = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|_| TaskError::RandomUnavailable)?;
    let [b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15] = b;
    let (b6, b8) = ((b6 & 0x0f) | 0x40, (b8 & 0x3f) | 0x80);
    Ok(format!(
        "{b0:02x}{b1:02x}{b2:02x}{b3:02x}-{b4:02x}{b5:02x}-{b6:02x}{b7:02x}-{b8:02x}{b9:02x}-{b10:02x}{b11:02x}{b12:02x}{b13:02x}{b14:02x}{b15:02x}"
    ))
}

pub fn now_utc_micros() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now)
}

pub fn parse_utc(raw: &str) -> Result<DateTime<Utc>, TaskError> {
    parse_utc_aware(raw).ok_or(TaskError::InvalidTimestamp)
}

/// Like [`parse_utc`], and the error names the field that is wrong.
pub fn parse_utc_field(name: &'static str, raw: &str) -> Result<DateTime<Utc>, TaskError> {
    parse_utc_aware(raw).ok_or(TaskError::NamedTimestamp(name))
}

pub fn format_utc_z(dt: DateTime<Utc>) -> String {
    iso(dt)
}

/// Byte-for-byte match for Python `json.dumps(v, sort_keys=True, separators=(",", ":"), allow_nan=False)`.
pub fn py_json_dumps(value: &Value) -> Result<String, TaskError> {
    py_json_compact(value).ok_or(TaskError::InvalidJson)
}

pub fn py_json_bytes(value: &Value, trailing_newline: bool) -> Result<Vec<u8>, TaskError> {
    let mut out = py_json_dumps(value)?;
    if trailing_newline {
        out.push('\n');
    }
    Ok(out.into_bytes())
}

/// Nonnegative exact decimal (`digits * 10^exp`), matching Python `Decimal` rules
/// (`prec = 50` half-even allocation, exact addition, `ROUND_HALF_UP` to 1e-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactDecimal {
    digits: Vec<u8>,
    exp: i32,
}

impl ExactDecimal {
    pub fn zero() -> Self {
        Self {
            digits: vec![0],
            exp: 0,
        }
    }

    pub fn parse_nonneg(raw: &str) -> Result<Self, TaskError> {
        let s = raw.trim();
        let (neg, body) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else {
            (false, s.strip_prefix('+').unwrap_or(s))
        };
        let (mant, exp_part) = match body.split_once(['e', 'E']) {
            Some((m, e)) => (m, e.parse::<i32>().map_err(|_| TaskError::InvalidMoney)?),
            None => (body, 0),
        };
        let (mut digits, mut frac, mut dot) = (Vec::new(), 0i32, false);
        for b in mant.bytes() {
            if b == b'.' && !dot {
                dot = true;
            } else if b.is_ascii_digit() {
                digits.push(b - b'0');
                if dot {
                    frac = frac.checked_add(1).ok_or(TaskError::InvalidMoney)?;
                }
            } else {
                return Err(TaskError::InvalidMoney);
            }
        }
        if digits.is_empty() || (neg && digits.iter().any(|&d| d != 0)) {
            return Err(TaskError::InvalidMoney);
        }
        let exp = exp_part.checked_sub(frac).ok_or(TaskError::InvalidMoney)?;
        Ok(Self::trim_leading(digits, exp))
    }

    fn trim_leading(digits: Vec<u8>, exp: i32) -> Self {
        match digits.iter().position(|&d| d != 0) {
            None => Self {
                digits: vec![0],
                exp: exp.min(0),
            },
            Some(pos) => Self {
                digits: digits
                    .get(pos..)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_else(|| vec![0]),
                exp,
            },
        }
    }

    pub fn from_cents_ratio(
        cents: u64,
        overlap_micros: u128,
        total_micros: u128,
        prec: usize,
    ) -> Result<Self, TaskError> {
        if total_micros == 0 || prec == 0 {
            return Err(TaskError::InvalidMoney);
        }
        if cents == 0 || overlap_micros == 0 {
            return Ok(Self::zero());
        }
        let d1_exp = if cents.is_multiple_of(100) {
            0
        } else if cents.is_multiple_of(10) {
            -1
        } else {
            -2
        };
        let num = u128::from(cents)
            .checked_mul(overlap_micros)
            .ok_or(TaskError::InvalidMoney)?;
        let den = 100u128
            .checked_mul(total_micros)
            .ok_or(TaskError::InvalidMoney)?;
        let (q, mut rem) = (num / den, num % den);
        let mut digits: Vec<u8> = if q > 0 {
            q.to_string().bytes().map(|b| b - b'0').collect()
        } else {
            Vec::with_capacity(prec + 1)
        };
        let mut exp = 0i32;
        if digits.len() > prec {
            let mut res = Self { digits, exp: 0 };
            res.round_half_even(prec, rem > 0);
            return Ok(res);
        }
        while rem != 0 && digits.len() < prec {
            rem = rem.checked_mul(10).ok_or(TaskError::InvalidMoney)?;
            let d = (rem / den) as u8;
            rem %= den;
            exp -= 1;
            if !digits.is_empty() || d != 0 {
                digits.push(d);
            }
        }
        if digits.is_empty() {
            return Ok(Self::zero());
        }
        if rem != 0 {
            let cmp = rem.checked_mul(2).ok_or(TaskError::InvalidMoney)?.cmp(&den);
            let odd = digits.last().copied().unwrap_or(0) % 2 == 1;
            if cmp == Ordering::Greater || (cmp == Ordering::Equal && odd) {
                increment_digits(&mut digits, &mut exp, prec);
            }
        } else if exp > d1_exp {
            let pad = (exp - d1_exp) as usize;
            if digits.len() + pad <= prec {
                digits.resize(digits.len() + pad, 0);
                exp = d1_exp;
            }
        }
        Ok(Self { digits, exp })
    }

    fn round_half_even(&mut self, prec: usize, has_tail: bool) {
        if self.digits.len() <= prec {
            return;
        }
        let dropped = self.digits.len() - prec;
        let first = self.digits.get(prec).copied().unwrap_or(0);
        let more = has_tail
            || self
                .digits
                .get(prec + 1..)
                .is_some_and(|s| s.iter().any(|&d| d != 0));
        self.digits.truncate(prec);
        self.exp += dropped as i32;
        let odd = self.digits.last().copied().unwrap_or(0) % 2 == 1;
        if first > 5 || (first == 5 && (more || odd)) {
            increment_digits(&mut self.digits, &mut self.exp, prec);
        }
    }

    pub fn add(&self, other: &Self, prec: usize) -> Self {
        let min_exp = self.exp.min(other.exp);
        let (ap, bp) = (
            (self.exp - min_exp) as usize,
            (other.exp - min_exp) as usize,
        );
        let (al, bl) = (self.digits.len() + ap, other.digits.len() + bp);
        let mut rev = Vec::with_capacity(al.max(bl) + 1);
        let mut carry = 0u8;
        for pos in 0..al.max(bl) {
            let da = if pos < ap {
                0
            } else {
                al.checked_sub(1 + pos)
                    .and_then(|i| self.digits.get(i))
                    .copied()
                    .unwrap_or(0)
            };
            let db = if pos < bp {
                0
            } else {
                bl.checked_sub(1 + pos)
                    .and_then(|i| other.digits.get(i))
                    .copied()
                    .unwrap_or(0)
            };
            let s = da + db + carry;
            rev.push(s % 10);
            carry = s / 10;
        }
        if carry > 0 {
            rev.push(carry);
        }
        rev.reverse();
        let mut res = Self::trim_leading(rev, min_exp);
        if prec > 0 && res.digits.len() > prec {
            res.round_half_even(prec, false);
        }
        res
    }

    pub fn format_f(&self) -> String {
        fn push_digits(out: &mut String, s: &[u8]) {
            out.extend(s.iter().map(|&d| (b'0' + d) as char));
        }
        let mut out = String::new();
        if self.exp >= 0 {
            push_digits(&mut out, &self.digits);
            out.extend(std::iter::repeat_n('0', self.exp as usize));
        } else {
            let frac = (-self.exp) as usize;
            if self.digits.len() > frac {
                let split = self.digits.len() - frac;
                push_digits(&mut out, self.digits.get(..split).unwrap_or(&[]));
                out.push('.');
                push_digits(&mut out, self.digits.get(split..).unwrap_or(&[]));
            } else {
                out.push_str("0.");
                out.extend(std::iter::repeat_n('0', frac - self.digits.len()));
                push_digits(&mut out, &self.digits);
            }
        }
        out
    }

    pub fn round_millionths_half_up(&self) -> Result<u128, TaskError> {
        if self.digits.iter().all(|&d| d == 0) {
            return Ok(0);
        }
        let shift = self.exp.checked_add(6).ok_or(TaskError::InvalidMoney)?;
        let (kept, pad, round_up) = if shift >= 0 {
            (self.digits.as_slice(), shift as usize, false)
        } else {
            let drop = (-shift) as usize;
            let keep = self.digits.len().saturating_sub(drop);
            let first = if drop <= self.digits.len() {
                self.digits.get(keep).copied().unwrap_or(0)
            } else {
                0
            };
            (self.digits.get(..keep).unwrap_or(&[]), 0, first >= 5)
        };
        let mut total = 0u128;
        for &d in kept {
            total = total
                .checked_mul(10)
                .and_then(|v| v.checked_add(u128::from(d)))
                .ok_or(TaskError::InvalidMoney)?;
        }
        for _ in 0..pad {
            total = total.checked_mul(10).ok_or(TaskError::InvalidMoney)?;
        }
        if round_up {
            total = total.checked_add(1).ok_or(TaskError::InvalidMoney)?;
        }
        Ok(total)
    }

    pub fn to_f64(&self) -> Result<f64, TaskError> {
        self.format_f()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .ok_or(TaskError::InvalidMoney)
    }
}

pub fn millionths_to_f64(millionths: u128) -> Result<f64, TaskError> {
    format!("{}.{:06}", millionths / 1_000_000, millionths % 1_000_000)
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .ok_or(TaskError::InvalidMoney)
}

fn increment_digits(digits: &mut Vec<u8>, exp: &mut i32, max_prec: usize) {
    let mut carry = 1u8;
    for d in digits.iter_mut().rev() {
        let s = *d + carry;
        *d = s % 10;
        carry = s / 10;
        if carry == 0 {
            break;
        }
    }
    if carry > 0 {
        digits.insert(0, 1);
        if digits.len() > max_prec {
            digits.pop();
            *exp += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_file::{
        lock_file, read_bounded, read_private_bounded, write_atomic, LockMode, PrivateFileError,
        ReadMode,
    };
    use serde_json::json;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn py_json_matches_python_dumps_fixed_digests_and_unicode_floats() {
        // Fixed NIST SHA-256 digests over Python json.dumps({}, sort_keys=True, separators=(",",":"))
        // and json.dumps([], ...).
        assert_eq!(
            sha256_hex(py_json_dumps(&json!({})).unwrap().as_bytes()),
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        assert_eq!(
            sha256_hex(py_json_dumps(&json!([])).unwrap().as_bytes()),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );

        // Exact byte-for-byte Python json.dumps output for unsorted keys, ASCII-escaped Unicode,
        // UTF-16 surrogate pairs, DEL (\u007f), control characters, and Python float repr rules.
        let sample = json!({
            "b": "caf\u{00e9}",
            "a": "\x7f\n\t\"\\",
            "c": "\u{1f600}",
            "d": 10.0,
            "e": 1e-5,
            "f": 1e-6,
            "g": 0.0001,
            "h": 1e16,
            "i": 0.0
        });
        let expected_text = r#"{"a":"\u007f\n\t\"\\","b":"caf\u00e9","c":"\ud83d\ude00","d":10.0,"e":1e-05,"f":1e-06,"g":0.0001,"h":1e+16,"i":0.0}"#;
        assert_eq!(py_json_dumps(&sample).unwrap(), expected_text);

        // Fixed digest for a concrete canonical task_registered event:
        // json.dumps({"cohort":"alpha-fixes","event_id":"ev-101","provider":"codex",
        //             "started_at":"2027-03-10T09:00:00Z","task_id":"work-42","type":"task_registered"},
        //            sort_keys=True, separators=(",",":"))
        let event = json!({
            "type": "task_registered",
            "task_id": "work-42",
            "started_at": "2027-03-10T09:00:00Z",
            "provider": "codex",
            "event_id": "ev-101",
            "cohort": "alpha-fixes"
        });
        let expected_event_json = r#"{"cohort":"alpha-fixes","event_id":"ev-101","provider":"codex","started_at":"2027-03-10T09:00:00Z","task_id":"work-42","type":"task_registered"}"#;
        let dumped = py_json_dumps(&event).unwrap();
        assert_eq!(dumped, expected_event_json);
        assert_eq!(
            sha256_hex(dumped.as_bytes()),
            sha256_hex(expected_event_json.as_bytes())
        );
    }

    #[test]
    fn exact_decimal_ratio_addition_and_half_up_rounding_match_python_decimal() {
        // $20.00 over 62 days, overlapping 31 days -> exact "10"
        let half =
            ExactDecimal::from_cents_ratio(2_000, 31 * 86_400_000_000, 62 * 86_400_000_000, 50)
                .unwrap();
        assert_eq!(half.format_f(), "10");
        assert_eq!(half.round_millionths_half_up().unwrap(), 10_000_000);

        // $10.00 * 1 / 3 -> 50 significant digits, three thirds sum accurately without float drift
        let third = ExactDecimal::from_cents_ratio(1_000, 1, 3, 50).unwrap();
        assert_eq!(
            third.format_f(),
            "3.3333333333333333333333333333333333333333333333333"
        );
        let sum = third.add(&third, 50).add(&third, 50);
        assert_eq!(sum.round_millionths_half_up().unwrap(), 10_000_000);

        // ROUND_HALF_UP boundary at 7th decimal place
        assert_eq!(
            ExactDecimal::parse_nonneg("0.0000005")
                .unwrap()
                .round_millionths_half_up()
                .unwrap(),
            1
        );
        assert_eq!(
            ExactDecimal::parse_nonneg("0.0000004")
                .unwrap()
                .round_millionths_half_up()
                .unwrap(),
            0
        );
    }

    #[test]
    fn validators_enforce_exact_limits_and_limit_plus_one() {
        assert!(is_atom(&"a".repeat(128)));
        assert!(!is_atom(&"a".repeat(129)));
        assert!(!is_atom(""));
        assert!(!is_atom("-leading-dash"));
        assert!(is_context_value(&"c".repeat(80)));
        assert!(!is_context_value(&"c".repeat(81)));
        assert!(is_model_name(&"M".repeat(80)));
        assert!(!is_model_name(&"M".repeat(81)));
        assert!(validate_label(&"L".repeat(120)).is_ok());
        assert!(validate_label(&"L".repeat(121)).is_err());
        assert!(validate_label("   ").is_err());
        assert!(validate_label("bad\nline").is_err());
    }

    #[test]
    fn private_file_enforces_modes_rejects_symlinks_and_bounds_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("state.json");
        write_atomic(&target, b"12345").unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_private_bounded(&target, 5).unwrap(), b"12345");
        assert!(matches!(
            read_private_bounded(&target, 4),
            Err(PrivateFileError::TooLarge)
        ));

        fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_private_bounded(&target, 10),
            Err(PrivateFileError::UnsafePermissions)
        ));
        assert_eq!(
            read_bounded(&target, 10, ReadMode::Regular).unwrap(),
            b"12345"
        );

        let link = tmp.path().join("link.json");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            read_private_bounded(&link, 10),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            write_atomic(&link, b"x"),
            Err(PrivateFileError::Symlink)
        ));

        let lock_path = tmp.path().join("test.lock");
        let _guard = lock_file(&lock_path, LockMode::Exclusive).unwrap();
        assert!(matches!(
            lock_file(&lock_path, LockMode::TryExclusive),
            Err(PrivateFileError::WouldBlock)
        ));
    }
}
