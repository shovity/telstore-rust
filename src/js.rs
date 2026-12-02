//! The handful of JavaScript semantics this port has to reproduce exactly.
//!
//! telstore started life as a Node program, and everything it writes — manifests, captions,
//! state records, the tables `list` prints — was shaped by how JavaScript measures strings,
//! rounds numbers and prints values. A backup made by one build has to read back the same in
//! the other, so the rules live here once rather than being approximated at every call site.

use serde_json::Value;

/// `Number.MAX_SAFE_INTEGER`.
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// String length the way JavaScript counts it: UTF-16 code units. Column widths, the note
/// and hint limits and every `padEnd` in the original are counted this way.
pub fn len16(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.padEnd(width)`.
pub fn pad_end(text: &str, width: usize) -> String {
    let len = len16(text);
    if len >= width {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + width - len);
    out.push_str(text);
    out.extend(std::iter::repeat_n(' ', width - len));
    out
}

/// `text.padStart(width)`.
pub fn pad_start(text: &str, width: usize) -> String {
    let len = len16(text);
    if len >= width {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + width - len);
    out.extend(std::iter::repeat_n(' ', width - len));
    out.push_str(text);
    out
}

/// `text.slice(0, end)` in UTF-16 units. A surrogate pair the cut would split is left out
/// whole rather than halved: JavaScript would keep a lone surrogate, which no terminal prints.
pub fn slice16(text: &str, end: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        let w = c.len_utf16();
        if used + w > end {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// JavaScript's `\s`: Unicode white space plus the byte-order mark.
pub fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `String(text).replace(/\s+/g, ' ').trim()`.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    js_trim(&out).to_string()
}

/// `String.prototype.trim`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `Number.prototype.toFixed(1)`: exact decimal rounding, ties away from zero. Rust's own
/// `{:.1}` rounds the exact value too, but breaks a true tie to even, and a size such as
/// 1.25 KB is a true tie.
pub fn to_fixed1(x: f64) -> String {
    if !x.is_finite() {
        return format!("{x}");
    }
    if is_exact_tie_at_tenths(x) {
        let up = (x * 10.0).abs().floor() + 1.0;
        let up = if x < 0.0 { -up } else { up };
        return format!("{:.1}", up / 10.0);
    }
    format!("{x:.1}")
}

/// Whether `x * 10` is exactly an integer plus one half, decided on the bits of `x` rather
/// than on a product that may itself have been rounded.
fn is_exact_tie_at_tenths(x: f64) -> bool {
    if x == 0.0 {
        return false;
    }
    let bits = x.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i64;
    let fraction = bits & ((1u64 << 52) - 1);
    let (mantissa, exp) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1u64 << 52), exponent - 1075)
    };
    if exp >= 0 {
        return false;
    }
    let shift = (-exp) as u32;
    if shift > 120 {
        return false;
    }
    // x * 20 = mantissa * 20 / 2^shift must be an odd integer.
    let scaled = (mantissa as u128) * 20;
    let divisor = 1u128 << shift;
    scaled.is_multiple_of(divisor) && (scaled / divisor) % 2 == 1
}

/// `Math.round` for the non-negative values telstore rounds.
pub fn math_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// How JavaScript prints a number in a template literal. Integers print without a
/// fraction; everything else takes the shortest representation that reads back the same,
/// which is what Rust's `Display` gives as well.
pub fn number_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if x == x.trunc() && x.abs() < 1e21 {
        return format!("{}", x as i128);
    }
    format!("{x}")
}

/// A JSON number for a value that JavaScript would have written: an integer when it is one.
pub fn json_number(x: f64) -> Value {
    if x == x.trunc() && x.abs() <= MAX_SAFE_INTEGER as f64 {
        Value::from(x as i64)
    } else {
        serde_json::Number::from_f64(x)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// `JSON.stringify(value)` as it appears inside an error message, including the
/// `undefined` an absent field prints as.
pub fn stringify(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "undefined".into()),
    }
}

/// `JSON.stringify(text)` for a string.
pub fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// `Number.isSafeInteger` on a JSON value. A JSON `5.0` is the number 5 to JavaScript.
pub fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_number()?;
    if let Some(i) = number.as_i64() {
        return (i.abs() <= MAX_SAFE_INTEGER).then_some(i);
    }
    if number.as_u64().is_some() {
        return None;
    }
    let f = number.as_f64()?;
    (f.is_finite() && f == f.trunc() && f.abs() <= MAX_SAFE_INTEGER as f64).then_some(f as i64)
}

/// `typeof value` as JavaScript would answer it about something parsed from JSON.
pub fn type_of(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "object",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "object",
        Some(Value::Object(_)) => "object",
    }
}

/// The "a list" / typeof wording the original uses when a value is the wrong shape.
pub fn describe_kind(value: Option<&Value>) -> &'static str {
    match value {
        Some(Value::Array(_)) => "a list",
        other => type_of(other),
    }
}

/// `JSON.stringify(value, null, 2)` followed by a newline, which is how every JSON file
/// telstore writes is laid out.
pub fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// A JSON value's own string form, the way a template literal would print it.
pub fn value_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.as_i64().is_none() && n.as_u64().is_none() => number_string(f),
            _ => n.to_string(),
        },
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items.iter().map(value_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// Days since the Unix epoch to a civil date (Howard Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A civil date to days since the Unix epoch.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `new Date(ms).toISOString()`.
pub fn iso_string(epoch_ms: i64) -> String {
    let days = epoch_ms.div_euclid(86_400_000);
    let rest = epoch_ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let h = rest / 3_600_000;
    let min = (rest % 3_600_000) / 60_000;
    let s = (rest % 60_000) / 1000;
    let ms = rest % 1000;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}.{ms:03}Z")
}

/// Milliseconds since the epoch, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `fs.Stats.mtimeMs` exactly as Node computes it: seconds times a thousand plus
/// nanoseconds over a million, in a double. Resume records are keyed on this number, so a
/// record either build wrote has to hash the same in the other.
pub fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mtime() as f64 * 1e3 + meta.mtime_nsec() as f64 / 1e6
    }
    #[cfg(not(unix))]
    {
        match meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        {
            Some(d) => d.as_secs() as f64 * 1e3 + d.subsec_nanos() as f64 / 1e6,
            None => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_matches_javascript() {
        assert_eq!(to_fixed1(1.25), "1.3");
        assert_eq!(to_fixed1(0.75), "0.8");
        assert_eq!(to_fixed1(1.45), "1.4");
        assert_eq!(to_fixed1(1.05), "1.1");
        assert_eq!(to_fixed1(21.4), "21.4");
        assert_eq!(to_fixed1(1800.0), "1800.0");
    }

    #[test]
    fn utf16_lengths() {
        assert_eq!(len16("📦"), 2);
        assert_eq!(pad_end("ab", 4), "ab  ");
        assert_eq!(pad_start("ab", 4), "  ab");
        assert_eq!(slice16("a📦b", 2), "a");
    }

    #[test]
    fn iso_and_civil() {
        assert_eq!(iso_string(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_string(1_788_566_400_123), "2026-09-05T00:00:00.123Z");
        assert_eq!(days_from_civil(2026, 9, 5), 1_788_566_400 / 86_400);
    }

    #[test]
    fn numbers_print_like_javascript() {
        assert_eq!(number_string(1733128000123.0), "1733128000123");
        assert_eq!(number_string(1733128000123.4563), "1733128000123.4563");
    }
}
