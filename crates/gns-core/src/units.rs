//! Human units: parsing and formatting of durations, rates, sizes,
//! percentages and queue limits.
//!
//! Parsing is exact for durations, rates and sizes: the decimal number is
//! parsed into an integer mantissa and a power of ten, so `"0.1ms"` is exactly
//! 100 000 ns. Percentages are returned as `f64` probabilities.

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

/// Nanoseconds per unit of time.
pub const NANOS_PER_US: u64 = 1_000;
/// Nanoseconds per millisecond.
pub const NANOS_PER_MS: u64 = 1_000_000;
/// Nanoseconds per second.
pub const NANOS_PER_SEC: u64 = 1_000_000_000;

/// A bit rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Rate {
    /// No serialization delay: frames take zero time on the wire.
    #[default]
    Unlimited,
    /// Bits per second (never zero).
    Bps(u64),
}

impl Rate {
    /// `n` bit/s. Zero means unlimited.
    pub fn bps(n: u64) -> Rate {
        if n == 0 {
            Rate::Unlimited
        } else {
            Rate::Bps(n)
        }
    }
    /// `n` kbit/s (1000 bit/s).
    pub fn kbit(n: u64) -> Rate {
        Rate::bps(n * 1_000)
    }
    /// `n` Mbit/s.
    pub fn mbit(n: u64) -> Rate {
        Rate::bps(n * 1_000_000)
    }
    /// `n` Gbit/s.
    pub fn gbit(n: u64) -> Rate {
        Rate::bps(n * 1_000_000_000)
    }
    /// The rate in bit/s, `None` if unlimited.
    pub fn as_bps(self) -> Option<u64> {
        match self {
            Rate::Unlimited => None,
            Rate::Bps(n) => Some(n),
        }
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Rate::Unlimited => f.write_str("unlimited"),
            Rate::Bps(n) => f.write_str(&format_rate(n)),
        }
    }
}

/// Limit of an egress queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueueLimit {
    /// At most this many packets waiting.
    Packets(u64),
    /// At most this many frame bytes waiting.
    Bytes(u64),
    /// A packet may wait at most this long (ns) before its transmission starts.
    Time(u64),
}

impl Default for QueueLimit {
    fn default() -> Self {
        QueueLimit::Packets(1000)
    }
}

impl fmt::Display for QueueLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            QueueLimit::Packets(n) => write!(f, "{n}p"),
            QueueLimit::Bytes(n) => f.write_str(&format_size(n)),
            QueueLimit::Time(t) => f.write_str(&format_duration(t)),
        }
    }
}

/// Splits `"36ms"` into `("36", "ms")`, trimming whitespace.
fn split_number(s: &str) -> (&str, &str) {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.'))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    (&s[..end], s[end..].trim())
}

/// Parses a non-negative decimal number and multiplies it by `scale`,
/// rounding to the nearest integer. Exact for any number of digits that fits.
fn parse_scaled(num: &str, scale: u128) -> Result<u64, String> {
    if num.is_empty() {
        return Err("missing number".into());
    }
    let (int_part, frac_part) = match num.split_once('.') {
        Some((i, f)) => (i, f),
        None => (num, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(format!("invalid number '{num}'"));
    }
    if frac_part.contains('.') {
        return Err(format!("invalid number '{num}'"));
    }
    let digits_ok = |p: &str| p.chars().all(|c| c.is_ascii_digit());
    if !digits_ok(int_part) || !digits_ok(frac_part) {
        return Err(format!("invalid number '{num}'"));
    }
    if frac_part.len() > 18 {
        return Err(format!("too many decimal places in '{num}'"));
    }
    let int: u128 = if int_part.is_empty() {
        0
    } else {
        int_part
            .parse()
            .map_err(|_| format!("number '{num}' is too large"))?
    };
    let frac: u128 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse().unwrap()
    };
    let denom = 10u128.pow(frac_part.len() as u32);
    let whole = int
        .checked_mul(scale)
        .ok_or_else(|| format!("number '{num}' is too large"))?;
    let part = (frac * scale + denom / 2) / denom;
    let total = whole + part;
    u64::try_from(total).map_err(|_| format!("number '{num}' is too large"))
}

/// Parses a duration such as `"36ms"`, `"1.5s"`, `"250us"`, `"100ns"` or
/// `"0"`. Returns nanoseconds.
pub fn parse_duration(s: &str) -> Result<u64, String> {
    let (num, unit) = split_number(s);
    let scale: u128 = match unit {
        "ns" => 1,
        "us" | "µs" | "μs" => 1_000,
        "ms" => 1_000_000,
        "s" => 1_000_000_000,
        "min" => 60_000_000_000,
        "h" => 3_600_000_000_000,
        "" => {
            if num.chars().all(|c| c == '0' || c == '.') && !num.is_empty() {
                return Ok(0);
            }
            return Err(format!(
                "duration '{s}' needs a unit (ns, us, ms, s, min, h), e.g. \"36ms\""
            ));
        }
        other => {
            return Err(format!(
                "unknown duration unit '{other}' in '{s}' (use ns, us, ms, s, min, h)"
            ));
        }
    };
    parse_scaled(num, scale).map_err(|e| format!("invalid duration '{s}': {e}"))
}

/// Parses a bit rate such as `"1gbit"`, `"100mbit"`, `"64kbit"` or
/// `"unlimited"`. Prefixes are decimal (as in tc) unless binary (`kibit`).
pub fn parse_rate(s: &str) -> Result<Rate, String> {
    let t = s.trim();
    if matches!(
        t.to_ascii_lowercase().as_str(),
        "unlimited" | "inf" | "none"
    ) {
        return Ok(Rate::Unlimited);
    }
    let (num, unit) = split_number(t);
    let unit_lc = unit.to_ascii_lowercase();
    let scale: u128 = match unit_lc.as_str() {
        "bit" => 1,
        "kbit" => 1_000,
        "mbit" => 1_000_000,
        "gbit" => 1_000_000_000,
        "tbit" => 1_000_000_000_000,
        "kibit" => 1 << 10,
        "mibit" => 1 << 20,
        "gibit" => 1 << 30,
        "bps" | "kbps" | "mbps" | "gbps" | "tbps" => {
            return Err(format!(
                "ambiguous rate unit '{unit}' in '{s}': tc reads 'bps' as bytes per second; \
                 write bits as e.g. \"100mbit\""
            ));
        }
        "" => {
            return Err(format!(
                "rate '{s}' needs a unit, e.g. \"100mbit\" or \"1gbit\""
            ));
        }
        _ => {
            return Err(format!(
                "unknown rate unit '{unit}' in '{s}' (use bit, kbit, mbit, gbit, tbit or 'unlimited')"
            ));
        }
    };
    let n = parse_scaled(num, scale).map_err(|e| format!("invalid rate '{s}': {e}"))?;
    if n == 0 {
        return Err(format!(
            "rate '{s}' is zero; use \"unlimited\" for no limit"
        ));
    }
    Ok(Rate::Bps(n))
}

/// Parses a size in bytes: `"1500B"`, `"64KiB"`, `"4MiB"`, `"1MB"`.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let (num, unit) = split_number(s);
    let scale: u128 = match unit.to_ascii_lowercase().as_str() {
        "b" => 1,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "" => {
            return Err(format!(
                "size '{s}' needs a unit (B, KiB, MiB, GiB, kB, MB, GB)"
            ));
        }
        _ => {
            return Err(format!(
                "unknown size unit '{unit}' in '{s}' (use B, KiB, MiB, GiB, kB, MB, GB)"
            ));
        }
    };
    parse_scaled(num, scale).map_err(|e| format!("invalid size '{s}': {e}"))
}

/// Parses a percentage such as `"0.1%"` into a probability in `[0, 1]`.
pub fn parse_percent(s: &str) -> Result<f64, String> {
    let t = s.trim();
    let Some(num) = t.strip_suffix('%') else {
        return Err(format!(
            "percentage '{s}' must end with '%' (e.g. \"0.1%\"); bare numbers are ambiguous"
        ));
    };
    let v: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid percentage '{s}'"))?;
    if !(0.0..=100.0).contains(&v) || v.is_nan() {
        return Err(format!("percentage '{s}' is outside 0%..100%"));
    }
    Ok(v / 100.0)
}

/// Parses a queue limit: `"1000p"` (packets), a size (bytes) or a duration.
pub fn parse_queue_limit(s: &str) -> Result<QueueLimit, String> {
    let (num, unit) = split_number(s);
    match unit {
        "p" | "pkt" | "packets" => {
            let n = parse_scaled(num, 1).map_err(|e| format!("invalid queue limit '{s}': {e}"))?;
            Ok(QueueLimit::Packets(n))
        }
        "ns" | "us" | "µs" | "μs" | "ms" | "s" => Ok(QueueLimit::Time(parse_duration(s)?)),
        "" => Err(format!(
            "queue limit '{s}' needs a unit: packets (\"1000p\"), bytes (\"64KiB\") or time (\"50ms\")"
        )),
        _ => parse_size(s).map(QueueLimit::Bytes).map_err(|_| {
            format!(
                "invalid queue limit '{s}': use packets (\"1000p\"), bytes (\"64KiB\") or time (\"50ms\")"
            )
        }),
    }
}

fn trim_decimal(v: f64, max_decimals: usize) -> String {
    let s = format!("{v:.max_decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// Formats nanoseconds with the largest unit that keeps the value readable.
pub fn format_duration(ns: u64) -> String {
    if ns == 0 {
        "0".into()
    } else if ns.is_multiple_of(NANOS_PER_SEC) || ns >= 10 * NANOS_PER_SEC {
        format!("{}s", trim_decimal(ns as f64 / 1e9, 3))
    } else if ns >= NANOS_PER_MS {
        format!("{}ms", trim_decimal(ns as f64 / 1e6, 3))
    } else if ns >= NANOS_PER_US {
        format!("{}us", trim_decimal(ns as f64 / 1e3, 3))
    } else {
        format!("{ns}ns")
    }
}

/// Formats a rate in bit/s with a decimal prefix.
pub fn format_rate(bps: u64) -> String {
    let v = bps as f64;
    if bps >= 1_000_000_000 {
        format!("{}gbit", trim_decimal(v / 1e9, 3))
    } else if bps >= 1_000_000 {
        format!("{}mbit", trim_decimal(v / 1e6, 3))
    } else if bps >= 1_000 {
        format!("{}kbit", trim_decimal(v / 1e3, 3))
    } else {
        format!("{bps}bit")
    }
}

/// Formats a byte count with a binary prefix.
pub fn format_size(bytes: u64) -> String {
    let v = bytes as f64;
    if bytes >= 1 << 30 && bytes.is_multiple_of(1 << 20) {
        format!("{}GiB", trim_decimal(v / (1u64 << 30) as f64, 3))
    } else if bytes >= 1 << 20 && bytes.is_multiple_of(1 << 10) {
        format!("{}MiB", trim_decimal(v / (1u64 << 20) as f64, 3))
    } else if bytes >= 1 << 10 && bytes.is_multiple_of(1 << 7) {
        format!("{}KiB", trim_decimal(v / 1024.0, 3))
    } else {
        format!("{bytes}B")
    }
}

/// Formats a probability as a percentage.
pub fn format_percent(p: f64) -> String {
    format!("{}%", trim_decimal(p * 100.0, 6))
}

macro_rules! string_value {
    ($(#[$doc:meta])* $name:ident, $inner:ty, $parse:path, $format:expr, $expect:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub struct $name(pub $inner);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl Visitor<'_> for V {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str($expect)
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<$name, E> {
                        $parse(v).map($name).map_err(E::custom)
                    }
                    fn visit_i64<E: de::Error>(self, v: i64) -> Result<$name, E> {
                        if v == 0 {
                            $parse("0").map($name).map_err(E::custom)
                        } else {
                            Err(E::custom(format!(
                                "bare number {v} is ambiguous: expected {}",
                                $expect
                            )))
                        }
                    }
                    fn visit_f64<E: de::Error>(self, v: f64) -> Result<$name, E> {
                        Err(E::custom(format!(
                            "bare number {v} is ambiguous: expected {}",
                            $expect
                        )))
                    }
                }
                d.deserialize_any(V)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let f: fn(&$inner) -> String = $format;
                s.serialize_str(&f(&self.0))
            }
        }
    };
}

string_value!(
    /// A duration in nanoseconds, written as `"36ms"`.
    DurationValue,
    u64,
    parse_duration,
    |v| format_duration(*v),
    "a duration such as \"36ms\""
);
string_value!(
    /// A bit rate, written as `"1gbit"` or `"unlimited"`.
    RateValue,
    Rate,
    parse_rate,
    |v| v.to_string(),
    "a rate such as \"100mbit\""
);
string_value!(
    /// A size in bytes, written as `"4MiB"`.
    SizeValue,
    u64,
    parse_size,
    |v| format_size(*v),
    "a size such as \"4MiB\""
);
string_value!(
    /// A probability, written as a percentage `"0.1%"`.
    PercentValue,
    f64,
    parse_percent,
    |v| format_percent(*v),
    "a percentage such as \"0.1%\""
);
string_value!(
    /// A queue limit, written as `"1000p"`, `"64KiB"` or `"50ms"`.
    QueueLimitValue,
    QueueLimit,
    parse_queue_limit,
    |v| v.to_string(),
    "a queue limit such as \"1000p\", \"64KiB\" or \"50ms\""
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("36ms"), Ok(36_000_000));
        assert_eq!(parse_duration("0.1ms"), Ok(100_000));
        assert_eq!(parse_duration("1.5s"), Ok(1_500_000_000));
        assert_eq!(parse_duration("250us"), Ok(250_000));
        assert_eq!(parse_duration("250µs"), Ok(250_000));
        assert_eq!(parse_duration("100ns"), Ok(100));
        assert_eq!(parse_duration("0"), Ok(0));
        assert_eq!(parse_duration(" 2 min "), Ok(120_000_000_000));
        assert_eq!(parse_duration(".5ms"), Ok(500_000));
        assert_eq!(parse_duration("0.0000005ms"), Ok(1)); // rounds to nearest
        assert!(parse_duration("36").unwrap_err().contains("needs a unit"));
        assert!(
            parse_duration("36 parsecs")
                .unwrap_err()
                .contains("unknown duration unit")
        );
        assert!(parse_duration("1.2.3ms").is_err());
        assert!(parse_duration("ms").is_err());
        assert!(parse_duration("-1ms").is_err());
    }

    #[test]
    fn rates() {
        assert_eq!(parse_rate("1gbit"), Ok(Rate::Bps(1_000_000_000)));
        assert_eq!(parse_rate("1.5Gbit"), Ok(Rate::Bps(1_500_000_000)));
        assert_eq!(parse_rate("100mbit"), Ok(Rate::Bps(100_000_000)));
        assert_eq!(parse_rate("64kbit"), Ok(Rate::Bps(64_000)));
        assert_eq!(parse_rate("1kibit"), Ok(Rate::Bps(1024)));
        assert_eq!(parse_rate("unlimited"), Ok(Rate::Unlimited));
        assert!(
            parse_rate("100mbps")
                .unwrap_err()
                .contains("bytes per second")
        );
        assert!(parse_rate("100").unwrap_err().contains("needs a unit"));
        assert!(parse_rate("0bit").unwrap_err().contains("zero"));
    }

    #[test]
    fn sizes_and_percent_and_queue() {
        assert_eq!(parse_size("1500B"), Ok(1500));
        assert_eq!(parse_size("64KiB"), Ok(65536));
        assert_eq!(parse_size("4MiB"), Ok(4 << 20));
        assert_eq!(parse_size("1MB"), Ok(1_000_000));
        assert!(parse_size("12").is_err());
        assert_eq!(parse_percent("0.1%"), Ok(0.001));
        assert_eq!(parse_percent("100%"), Ok(1.0));
        assert!(parse_percent("1").unwrap_err().contains("ambiguous"));
        assert!(parse_percent("101%").is_err());
        assert_eq!(parse_queue_limit("1000p"), Ok(QueueLimit::Packets(1000)));
        assert_eq!(parse_queue_limit("64KiB"), Ok(QueueLimit::Bytes(65536)));
        assert_eq!(parse_queue_limit("50ms"), Ok(QueueLimit::Time(50_000_000)));
        assert!(parse_queue_limit("1000").is_err());
    }

    #[test]
    fn formatting() {
        assert_eq!(format_duration(36_000_000), "36ms");
        assert_eq!(format_duration(1_500_000), "1.5ms");
        assert_eq!(format_duration(2 * NANOS_PER_SEC), "2s");
        assert_eq!(format_duration(250), "250ns");
        assert_eq!(format_rate(1_000_000_000), "1gbit");
        assert_eq!(format_rate(1_500_000), "1.5mbit");
        assert_eq!(format_size(4 << 20), "4MiB");
        assert_eq!(format_size(1500), "1500B");
        assert_eq!(format_percent(0.001), "0.1%");
        // Round trips.
        for s in ["36ms", "1.5ms", "250us", "2s"] {
            assert_eq!(format_duration(parse_duration(s).unwrap()), s);
        }
    }
}
