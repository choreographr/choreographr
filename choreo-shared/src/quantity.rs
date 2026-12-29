//! Fixed-point rendering and parsing for bytes, counts and durations, plus
//! percentage rendering.
//!
//! Three quantity families share one implementation and one unit table per
//! family so a value formatted here and a value parsed here cannot drift apart
//! (percentages are rendered through the same fixed-point/decimals contract but
//! have no parser yet):
//!
//! - **Bytes** — IEC binary units ([`format_bytes`]: `B`, `KiB`, `MiB`, `GiB`,
//!   `TiB`, `PiB`, `EiB`, divisors `2^0` … `2^60`) and decimal SI units
//!   ([`format_bytes_si`]: `B`, `kB`, `MB`, `GB`, `TB`, `PB`, `EB`, divisors
//!   `10^0` … `10^18`). IEC is the default display. The SI kilo prefix is
//!   spelled lowercase `kB` — that is the standards-correct symbol (`K` is
//!   kelvin).
//! - **Counts** — metric prefixes (`""`, `k`, `M`, `G`, `T`, `P`, `E`, ×1000
//!   each), lowercase `k` only, rendered with no space between number and unit
//!   (`15.32k`).
//! - **Durations** — a single unit displayed with a space, stepping from
//!   nanoseconds through days (`ns`, `µs`, `ms`, `s`, `m`, `h`, `d`). The ladder
//!   is not a uniform base (×1000 then ×60 then ×24 then ×24), so the divisors
//!   are a table rather than computed from a base.
//! - **Percentages** — a ratio `numerator / denominator`
//!   ([`format_percent`]) rendered as a percent with a `%` suffix and no space
//!   (`58%`, `57.5%`). A numerator above the denominator renders past `100%`.
//!   This family is render-only.
//!
//! Exact round-tripping holds only at the displayed precision: a rounded
//! rendering (`15k`) parses back to the rounded amount (`15_000`), not the
//! original value.
//!
//! # Decimals
//!
//! The `decimals: Option<u8>` argument has one contract across every family
//! and both directions:
//!
//! - `Some(n)` renders **exactly** `n` digits after the decimal point,
//!   zero-padded (e.g. `format_bytes(64 MiB, Some(2))` → `"64.00 MiB"`).
//!   Values larger than 18 are clamped to 18, the most `u128`-scaled fixed
//!   point supports without losing precision on the top rung.
//! - `None` is automatic: round to at most 2 decimal places, then trim trailing
//!   zeros and a trailing `.` (`64 MiB` → `"64 MiB"`, `1.5 KiB` → `"1.5 KiB"`,
//!   `1.24 GiB` → `"1.24 GiB"`).
//!
//! Parsing accepts fractions regardless of the formatting decimals; the
//! fractional value is resolved to a whole base unit with half-up rounding.
//!
//! # Fixed-point arithmetic
//!
//! No floating point is used anywhere in this module. Rounding is half-up in
//! integer arithmetic: for value `v`, divisor `D` and decimal count `d`,
//! `scaled = (v * 10^d + D / 2) / D`, evaluated with checked `u128` operations
//! (the formula is decomposed as `(v / D) * 10^d + ((v % D) * 10^d + D / 2) /
//! D` so it stays exact and overflow-free on the `u128` range). If the rounded
//! result reaches the next rung up, the unit is promoted and the value is
//! recomputed from the original with the new divisor — so `1_048_575` bytes at
//! 2 decimals rounds to `1024.00 KiB` and is promoted to `"1.00 MiB"`. At the
//! top rung there is nothing to promote to.
//!
//! The base rung of each ladder (bytes below `1 KiB`, counts below 1000,
//! durations below `1 µs`) renders the plain integer with no decimal part
//! regardless of `decimals`. `Duration::ZERO` is the one special case and
//! renders as `"0 s"`.
//!
//! # Parsing
//!
//! [`parse_bytes`] accepts case-insensitive suffixes, an optional leading `+`,
//! and optional whitespace between number and suffix: bare numbers are bytes,
//! `B`, the SI family (`k`/`kB`/`kb`/`K`/`KB`, `M`/`MB`, …, `E`/`EB`), and the
//! IEC family (`Ki`/`KiB`, `Mi`/`MiB`, …, `Ei`/`EiB`, any casing).
//! [`parse_count`] accepts the metric prefixes case-insensitively, a bare
//! integer, and optional whitespace before the suffix. [`parse_duration`]
//! accepts one `<number><unit>` component with a lowercase unit (`ns`, `us`,
//! `µs`, `ms`, `s`, `m`, `h`, `d`), optional whitespace between number and
//! unit, and rejects compound strings (`"1h 30m"`), uppercase units, unknown
//! units, negatives, and values that do not fit [`std::time::Duration`].

use std::fmt;
use std::num::NonZeroU64;
use std::time::Duration;

/// The most fractional digits a fixed-point rendering supports.
///
/// `10^18` is the largest power of ten whose product with a `u64` (or a
/// `Duration` in nanoseconds) still fits a `u128`, so clamping here keeps the
/// scaling arithmetic exact and checked.
const MAX_DECIMALS: u8 = 18;

/// `10^n` for `n` in `0..=18`, indexed by the decimal count.
const POW10: [u128; 19] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
];

/// Nanoseconds in one second, the divisor that splits a nanosecond count into
/// the `(seconds, subsecond nanos)` pair [`Duration::new`] takes.
const NANOS_PER_SEC: u128 = 1_000_000_000;

/// One rung of a quantity ladder: the display symbol and the base-unit divisor.
///
/// The ladder is ordered ascending by divisor; index 0 is always the base rung
/// (bytes, counts, nanoseconds). The formatter walks it to pick a unit and the
/// parser walks the same table to resolve a suffix, so the two cannot drift.
#[derive(Clone, Copy, Debug)]
struct Unit {
    /// The suffix appended after the number (empty for a bare count).
    symbol: &'static str,
    /// How many base units one of this rung represents.
    divisor: u128,
}

/// IEC byte ladder: binary prefixes, base 2 (`B`, `KiB`, …, `EiB`).
const BYTES_IEC: &[Unit] = &[
    Unit {
        symbol: "B",
        divisor: 1,
    },
    Unit {
        symbol: "KiB",
        divisor: 1_024,
    },
    Unit {
        symbol: "MiB",
        divisor: 1_048_576,
    },
    Unit {
        symbol: "GiB",
        divisor: 1_073_741_824,
    },
    Unit {
        symbol: "TiB",
        divisor: 1_099_511_627_776,
    },
    Unit {
        symbol: "PiB",
        divisor: 1_125_899_906_842_624,
    },
    Unit {
        symbol: "EiB",
        divisor: 1_152_921_504_606_846_976,
    },
];

/// SI byte ladder: decimal prefixes, base 10 (`B`, `kB`, …, `EB`).
const BYTES_SI: &[Unit] = &[
    Unit {
        symbol: "B",
        divisor: 1,
    },
    Unit {
        symbol: "kB",
        divisor: 1_000,
    },
    Unit {
        symbol: "MB",
        divisor: 1_000_000,
    },
    Unit {
        symbol: "GB",
        divisor: 1_000_000_000,
    },
    Unit {
        symbol: "TB",
        divisor: 1_000_000_000_000,
    },
    Unit {
        symbol: "PB",
        divisor: 1_000_000_000_000_000,
    },
    Unit {
        symbol: "EB",
        divisor: 1_000_000_000_000_000_000,
    },
];

/// Count ladder: metric prefixes, base 1000, no space before the suffix.
const COUNT_UNITS: &[Unit] = &[
    Unit {
        symbol: "",
        divisor: 1,
    },
    Unit {
        symbol: "k",
        divisor: 1_000,
    },
    Unit {
        symbol: "M",
        divisor: 1_000_000,
    },
    Unit {
        symbol: "G",
        divisor: 1_000_000_000,
    },
    Unit {
        symbol: "T",
        divisor: 1_000_000_000_000,
    },
    Unit {
        symbol: "P",
        divisor: 1_000_000_000_000_000,
    },
    Unit {
        symbol: "E",
        divisor: 1_000_000_000_000_000_000,
    },
];

/// Duration ladder in nanoseconds. Written out rather than derived from a
/// single base because the step alternates ×1000, ×60, ×60, ×24.
const DURATION_UNITS: &[Unit] = &[
    Unit {
        symbol: "ns",
        divisor: 1,
    },
    Unit {
        symbol: "\u{00B5}s",
        divisor: 1_000,
    },
    Unit {
        symbol: "ms",
        divisor: 1_000_000,
    },
    Unit {
        symbol: "s",
        divisor: 1_000_000_000,
    },
    Unit {
        symbol: "m",
        divisor: 60_000_000_000,
    },
    Unit {
        symbol: "h",
        divisor: 3_600_000_000_000,
    },
    Unit {
        symbol: "d",
        divisor: 86_400_000_000_000,
    },
];

/// An error returned when a quantity string cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseError {
    /// The input was empty or contained only whitespace.
    Empty,
    /// The numeric part was malformed (a sign other than a leading `+`, a
    /// second decimal point, or non-digit junk).
    InvalidNumber,
    /// The unit suffix is not one of the suffixes the quantity family accepts.
    UnknownUnit,
    /// The value is too large to represent in the target type.
    Overflow,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty input"),
            Self::InvalidNumber => f.write_str("invalid number"),
            Self::UnknownUnit => f.write_str("unknown unit"),
            Self::Overflow => f.write_str("value out of range"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parse a human-readable byte quantity into a whole number of bytes.
///
/// Accepts a bare number (bytes), `B`, decimal SI suffixes (`k`/`kB`/`kb`/
/// `K`/`KB`, `M`/`MB`, …, `E`/`EB`), and IEC suffixes (`Ki`/`KiB`, `Mi`/`MiB`,
/// …, `Ei`/`EiB`), all case-insensitively and with optional whitespace between
/// the number and the suffix. An optional leading `+` is allowed. Fractions
/// are resolved in integer arithmetic and rounded half-up to a whole byte.
///
/// # Errors
///
/// Returns [`ParseError::Empty`] for empty or whitespace-only input,
/// [`ParseError::InvalidNumber`] for a malformed number (including a leading
/// `-`, multiple decimal points, or trailing junk), [`ParseError::UnknownUnit`]
/// for an unrecognized suffix, and [`ParseError::Overflow`] when the result
/// exceeds `u64::MAX` bytes.
pub fn parse_bytes(input: &str) -> Result<u64, ParseError> {
    let (number, suffix) = split_number_and_suffix(input)?;
    let divisor = bytes_divisor(suffix).ok_or(ParseError::UnknownUnit)?;
    let value = parse_number_times_divisor(number, divisor)?;
    u64::try_from(value).map_err(|_| ParseError::Overflow)
}

/// Format a byte count using IEC binary units (`B`, `KiB`, `MiB`, `GiB`, `TiB`,
/// `PiB`, `EiB`), with a space between the number and the unit.
///
/// `decimals` follows the module's shared contract: `Some(n)` renders exactly
/// `n` fractional digits (clamped at 18), and `None` rounds to at most 2
/// decimals and trims trailing zeros. Values below `1 KiB` render as a plain
/// integer number of bytes with no decimal part.
#[must_use]
pub fn format_bytes(bytes: u64, decimals: Option<u8>) -> String {
    format_ladder(BYTES_IEC, u128::from(bytes), decimals, " ")
}

/// Format a byte count using decimal SI units (`B`, `kB`, `MB`, `GB`, `TB`,
/// `PB`, `EB`), with a space between the number and the unit.
///
/// The kilo prefix is the lowercase `kB`, the standards-correct SI symbol.
/// `decimals` follows the module's shared contract; values below `1 kB` render
/// as a plain integer number of bytes with no decimal part.
#[must_use]
pub fn format_bytes_si(bytes: u64, decimals: Option<u8>) -> String {
    format_ladder(BYTES_SI, u128::from(bytes), decimals, " ")
}

/// Parse a count with an optional metric suffix (`k`, `M`, `G`, `T`, `P`, `E`,
/// case-insensitive) into a whole count.
///
/// A bare integer is accepted, as is optional whitespace between the number
/// and the suffix. Fractions are resolved in integer arithmetic and rounded
/// half-up to a whole count.
///
/// # Errors
///
/// Returns [`ParseError::Empty`] for empty or whitespace-only input,
/// [`ParseError::InvalidNumber`] for a malformed number, [`ParseError::UnknownUnit`]
/// for an unrecognized suffix, and [`ParseError::Overflow`] when the result
/// exceeds `u64::MAX`.
pub fn parse_count(input: &str) -> Result<u64, ParseError> {
    let (number, suffix) = split_number_and_suffix(input)?;
    let divisor = count_divisor(suffix).ok_or(ParseError::UnknownUnit)?;
    let value = parse_number_times_divisor(number, divisor)?;
    u64::try_from(value).map_err(|_| ParseError::Overflow)
}

/// Format a count using metric prefixes (`""`, `k`, `M`, `G`, `T`, `P`, `E`),
/// with no space between the number and the suffix.
///
/// `decimals` follows the module's shared contract; counts below 1000 render
/// as a plain integer with no decimal part.
#[must_use]
pub fn format_count(count: u64, decimals: Option<u8>) -> String {
    format_ladder(COUNT_UNITS, u128::from(count), decimals, "")
}

/// Format the ratio `numerator / denominator` as a percentage with a `%`
/// suffix, e.g. `115 / 200` at `Some(0)` → `"58%"`.
///
/// `decimals` follows the module's shared contract (`Some(n)` renders exactly
/// `n` fractional digits, `Some(0)` a whole percent, `None` up to 2 trimmed
/// decimals). The division and half-up rounding use checked integer arithmetic
/// with no floating point, so exact half-percent ties (`57.5%` → `58%`) round
/// deterministically. A numerator larger than the denominator renders above
/// `100%`.
///
/// The denominator is a [`NonZeroU64`], so division by zero is unrepresentable
/// and the renderer is total for every argument; a caller whose ratio may be
/// undefined handles the zero case before calling.
#[must_use]
pub fn format_percent(numerator: u64, denominator: NonZeroU64, decimals: Option<u8>) -> String {
    let (decimals, trim) = match decimals {
        Some(n) => (n.min(MAX_DECIMALS), false),
        None => (2, true),
    };
    // `u64::MAX * 100` sits far below `u128::MAX`, so this cannot overflow.
    let value = u128::from(numerator) * 100;
    let divisor = u128::from(denominator.get());
    if let Some(scaled) = round_scaled(value, divisor, decimals) {
        format!("{}%", render_scaled(scaled, decimals, trim))
    } else {
        // The scaled product overflows `u128` only for a near-`u64::MAX`
        // numerator at a very large decimal count; degrade to a whole percent
        // so the renderer stays total rather than panicking.
        let whole = round_scaled(value, divisor, 0).unwrap_or(value / divisor);
        format!("{whole}%")
    }
}

/// Parse a single-component duration string into a [`Duration`].
///
/// The unit must be lowercase: `ns`, `us` or `µs`, `ms`, `s`, `m`, `h`, or `d`,
/// with optional whitespace between the number and the unit. Fractions are
/// resolved in integer arithmetic and rounded half-up to a whole nanosecond.
/// Compound strings such as `"1h 30m"`, uppercase units, negatives, and values
/// that do not fit a [`Duration`] are rejected.
///
/// # Errors
///
/// Returns [`ParseError::Empty`] for empty or whitespace-only input,
/// [`ParseError::InvalidNumber`] for a malformed number, [`ParseError::UnknownUnit`]
/// for an unrecognized or wrong-case unit, and [`ParseError::Overflow`] when the
/// value exceeds [`Duration::MAX`].
pub fn parse_duration(input: &str) -> Result<Duration, ParseError> {
    let (number, suffix) = split_number_and_suffix(input)?;
    let divisor = duration_divisor(suffix).ok_or(ParseError::UnknownUnit)?;
    let nanos = parse_number_times_divisor(number, divisor)?;
    let seconds = nanos
        .checked_div(NANOS_PER_SEC)
        .ok_or(ParseError::Overflow)?;
    let subsec_nanos = nanos
        .checked_rem(NANOS_PER_SEC)
        .ok_or(ParseError::Overflow)?;
    let seconds = u64::try_from(seconds).map_err(|_| ParseError::Overflow)?;
    let subsec_nanos = u32::try_from(subsec_nanos).map_err(|_| ParseError::Overflow)?;
    Ok(Duration::new(seconds, subsec_nanos))
}

/// Format a [`Duration`] as a single unit with a space before it (`ns`, `µs`,
/// `ms`, `s`, `m`, `h`, `d`).
///
/// `decimals` follows the module's shared contract. Durations below `1 µs`
/// render as a plain integer number of nanoseconds, and `Duration::ZERO`
/// renders as `"0 s"`.
#[must_use]
pub fn format_duration(duration: Duration, decimals: Option<u8>) -> String {
    if duration.is_zero() {
        return "0 s".to_string();
    }
    format_ladder(DURATION_UNITS, duration.as_nanos(), decimals, " ")
}

/// Resolve a byte suffix to its divisor, or `None` when unrecognized.
///
/// Matches the two byte ladders so the accepted suffixes track the rendered
/// symbols: the full symbol (`KiB`, `kB`) and, for prefixed units, the short
/// form without the trailing `B` (`Ki`, `k`), all case-insensitively. IEC is
/// tried first so `Ki` resolves to 1024 rather than matching a SI prefix.
fn bytes_divisor(suffix: &str) -> Option<u128> {
    if suffix.is_empty() {
        return Some(1);
    }
    BYTES_IEC
        .iter()
        .chain(BYTES_SI.iter())
        .find(|unit| {
            suffix.eq_ignore_ascii_case(unit.symbol)
                || unit
                    .symbol
                    .strip_suffix('B')
                    .is_some_and(|short| !short.is_empty() && suffix.eq_ignore_ascii_case(short))
        })
        .map(|unit| unit.divisor)
}

/// Resolve a count suffix to its divisor, or `None` when unrecognized.
///
/// The base rung's symbol is the empty string, so a bare number resolves to
/// divisor 1. Matching is ASCII case-insensitive so `K` and `k` both work.
fn count_divisor(suffix: &str) -> Option<u128> {
    COUNT_UNITS
        .iter()
        .find(|unit| suffix.eq_ignore_ascii_case(unit.symbol))
        .map(|unit| unit.divisor)
}

/// Resolve a duration suffix to its nanosecond divisor, or `None` when
/// unrecognized.
///
/// Units are matched exactly in lowercase; `us` is accepted as an ASCII alias
/// for the microsecond symbol `µs`.
fn duration_divisor(suffix: &str) -> Option<u128> {
    if suffix == "us" {
        return Some(1_000);
    }
    DURATION_UNITS
        .iter()
        .find(|unit| unit.symbol == suffix)
        .map(|unit| unit.divisor)
}

/// Split an input into its numeric part and trimmed unit suffix, applying the
/// shared leading-`+`/`-` and decimal-point rules.
///
/// The scan stops at the first character that is neither a digit nor a decimal
/// point; that index begins the suffix (whitespace is trimmed off it). A second
/// decimal point or a leading `-` is an [`ParseError::InvalidNumber`].
fn split_number_and_suffix(input: &str) -> Result<(&str, &str), ParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ParseError::Empty);
    }
    let unsigned = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if unsigned.starts_with('-') || unsigned.is_empty() {
        return Err(ParseError::InvalidNumber);
    }

    let mut dots = 0u8;
    let mut split = unsigned.len();
    for (index, ch) in unsigned.char_indices() {
        if ch.is_ascii_digit() {
            continue;
        }
        if ch == '.' {
            dots = dots.saturating_add(1);
            if dots > 1 {
                return Err(ParseError::InvalidNumber);
            }
            continue;
        }
        split = index;
        break;
    }

    let (number, rest) = unsigned
        .split_at_checked(split)
        .ok_or(ParseError::InvalidNumber)?;
    if !number.bytes().any(|byte| byte.is_ascii_digit()) {
        return Err(ParseError::InvalidNumber);
    }
    Ok((number, rest.trim()))
}

/// Parse a decimal number and multiply it by `divisor`, rounding the
/// fractional part half-up to a whole base unit.
///
/// The integer part and the fractional part are handled separately so the
/// result never needs a power of ten larger than `u128` can hold, no matter how
/// many fractional digits the input carries: the integer part is accumulated
/// with checked multiply-adds and multiplied by the divisor, while the
/// fraction is multiplied by the divisor digit-by-digit (right to left) and
/// rounded using the most significant product digit.
fn parse_number_times_divisor(number: &str, divisor: u128) -> Result<u128, ParseError> {
    let (integer_part, fractional_part) = match number.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (number, ""),
    };

    let mut integer_value: u128 = 0;
    for byte in integer_part.bytes() {
        let digit = byte
            .checked_sub(b'0')
            .filter(|digit| *digit <= 9)
            .ok_or(ParseError::InvalidNumber)?;
        integer_value = integer_value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u128::from(digit)))
            .ok_or(ParseError::Overflow)?;
    }
    let whole = integer_value
        .checked_mul(divisor)
        .ok_or(ParseError::Overflow)?;

    let fraction = fractional_times_divisor(fractional_part, divisor)?;
    whole.checked_add(fraction).ok_or(ParseError::Overflow)
}

/// Multiply the decimal fraction `0.<frac>` by `divisor` and round half-up to
/// an integer.
///
/// Multiplying the fraction digit-by-digit from the least significant digit
/// leftwards keeps every intermediate value bounded by the divisor: at the end
/// `carry` is the integer part of the product and the last emitted product
/// digit is the most significant fractional digit, which decides the rounding.
fn fractional_times_divisor(fraction: &str, divisor: u128) -> Result<u128, ParseError> {
    let mut carry: u128 = 0;
    let mut round_digit: u8 = 0;
    for byte in fraction.bytes().rev() {
        let digit = byte
            .checked_sub(b'0')
            .filter(|digit| *digit <= 9)
            .ok_or(ParseError::InvalidNumber)?;
        let product = divisor
            .checked_mul(u128::from(digit))
            .and_then(|value| value.checked_add(carry))
            .ok_or(ParseError::Overflow)?;
        let remainder = product.checked_rem(10).ok_or(ParseError::Overflow)?;
        round_digit = u8::try_from(remainder).unwrap_or(0);
        carry = product.checked_div(10).ok_or(ParseError::Overflow)?;
    }
    if round_digit >= 5 {
        carry = carry.checked_add(1).ok_or(ParseError::Overflow)?;
    }
    Ok(carry)
}

/// Pick the highest ladder rung whose divisor does not exceed `value`.
///
/// Falls back to index 0 (the base rung, divisor 1) when nothing matches, which
/// covers `value == 0`.
fn select_rung(ladder: &[Unit], value: u128) -> usize {
    ladder
        .iter()
        .enumerate()
        .rev()
        .find(|(_, unit)| unit.divisor <= value)
        .map_or(0, |(index, _)| index)
}

/// `10^decimals` from the fixed table; `decimals` is always clamped to 18.
fn pow10(decimals: u8) -> u128 {
    POW10.get(usize::from(decimals)).copied().unwrap_or(1)
}

/// Compute `round_half_up((value * 10^decimals) / divisor)` in checked `u128`
/// arithmetic.
///
/// Decomposing `value` into `quotient * divisor + remainder` keeps the product
/// exact even when the naive `value * 10^decimals` would overflow, which is the
/// case for a large `Duration` at the top rung with many decimals.
fn round_scaled(value: u128, divisor: u128, decimals: u8) -> Option<u128> {
    let scale = pow10(decimals);
    let quotient = value.checked_div(divisor)?;
    let remainder = value.checked_rem(divisor)?;
    let scaled_quotient = quotient.checked_mul(scale)?;
    let half = divisor.checked_div(2)?;
    let rounded_remainder = remainder
        .checked_mul(scale)?
        .checked_add(half)?
        .checked_div(divisor)?;
    scaled_quotient.checked_add(rounded_remainder)
}

/// Render a scaled integer (representing `value * 10^decimals`) as a decimal
/// string, optionally trimming trailing zeros and a trailing decimal point.
fn render_scaled(scaled: u128, decimals: u8, trim: bool) -> String {
    let scale = pow10(decimals);
    let whole = scaled.checked_div(scale).unwrap_or(0);
    let fraction = scaled.checked_rem(scale).unwrap_or(0);
    if decimals == 0 {
        return whole.to_string();
    }
    let width = usize::from(decimals);
    let rendered = format!("{whole}.{fraction:0>width$}");
    if trim {
        return rendered
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
    }
    rendered
}

/// Render the base-rung form: the plain integer value with no decimal part.
fn render_plain(ladder: &[Unit], value: u128, separator: &str) -> String {
    let symbol = ladder.first().map_or("", |unit| unit.symbol);
    format!("{value}{separator}{symbol}")
}

/// Format `value` against a unit ladder with the module's shared decimals and
/// carry-promotion rules.
///
/// A non-base rung whose rounded value reaches the next rung is promoted and
/// recomputed from the original value at the new divisor, so rounding near a
/// boundary never prints a value like `1024.00 KiB`.
fn format_ladder(ladder: &[Unit], value: u128, decimals: Option<u8>, separator: &str) -> String {
    let (decimals, trim) = match decimals {
        Some(n) => (n.min(MAX_DECIMALS), false),
        None => (2, true),
    };
    let mut rung = select_rung(ladder, value);
    if rung == 0 {
        return render_plain(ladder, value, separator);
    }
    let scale = pow10(decimals);
    loop {
        let Some(unit) = ladder.get(rung).copied() else {
            return render_plain(ladder, value, separator);
        };
        let Some(scaled) = round_scaled(value, unit.divisor, decimals) else {
            return render_plain(ladder, value, separator);
        };
        let promoted = ladder
            .get(rung.saturating_add(1))
            .copied()
            .and_then(|next| {
                let ratio = next.divisor.checked_div(unit.divisor)?;
                let threshold = scale.checked_mul(ratio)?;
                Some(scaled >= threshold)
            })
            .unwrap_or(false);
        if promoted {
            rung = rung.saturating_add(1);
            continue;
        }
        let number = render_scaled(scaled, decimals, trim);
        return format!("{number}{separator}{}", unit.symbol);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_iec_automatic_rounding() {
        assert_eq!(format_bytes(0, None), "0 B");
        assert_eq!(format_bytes(1, None), "1 B");
        assert_eq!(format_bytes(1_023, None), "1023 B");
        assert_eq!(format_bytes(1_024, None), "1 KiB");
        assert_eq!(format_bytes(1_536, None), "1.5 KiB");
        assert_eq!(format_bytes(1_048_576, None), "1 MiB");
        assert_eq!(format_bytes(64 * 1_048_576, None), "64 MiB");
        assert_eq!(format_bytes(1_610_612_736, None), "1.5 GiB");
        assert_eq!(format_bytes(u64::MAX, None), "16 EiB");
    }

    #[test]
    fn format_bytes_iec_fixed_decimals() {
        // Values at the base rung ignore decimals.
        for decimals in 0..=3u8 {
            assert_eq!(format_bytes(0, Some(decimals)), "0 B");
            assert_eq!(format_bytes(1, Some(decimals)), "1 B");
            assert_eq!(format_bytes(1_023, Some(decimals)), "1023 B");
        }

        let cases: [(u64, [&str; 4]); 5] = [
            (1_024, ["1 KiB", "1.0 KiB", "1.00 KiB", "1.000 KiB"]),
            (1_536, ["2 KiB", "1.5 KiB", "1.50 KiB", "1.500 KiB"]),
            (1_048_576, ["1 MiB", "1.0 MiB", "1.00 MiB", "1.000 MiB"]),
            (
                64 * 1_048_576,
                ["64 MiB", "64.0 MiB", "64.00 MiB", "64.000 MiB"],
            ),
            (1_610_612_736, ["2 GiB", "1.5 GiB", "1.50 GiB", "1.500 GiB"]),
        ];
        for (value, expected) in cases {
            for (index, want) in expected.iter().enumerate() {
                let decimals = u8::try_from(index).expect("index fits u8");
                assert_eq!(
                    format_bytes(value, Some(decimals)),
                    *want,
                    "value={value} decimals={decimals}"
                );
            }
        }
        assert_eq!(format_bytes(u64::MAX, Some(0)), "16 EiB");
        assert_eq!(format_bytes(u64::MAX, Some(2)), "16.00 EiB");
    }

    #[test]
    fn format_bytes_promotes_across_rungs_on_rounding() {
        assert_eq!(format_bytes(1_048_575, Some(2)), "1.00 MiB");
        assert_eq!(format_bytes(1_048_575, None), "1 MiB");
        // At 3 decimals the value rounds to 1023.999 KiB, still below 1024,
        // so there is nothing to promote.
        assert_eq!(format_bytes(1_048_575, Some(3)), "1023.999 KiB");
    }

    #[test]
    fn format_bytes_top_rung_does_not_promote_past_it() {
        // The top rung is EiB; rounding to 16 does not overflow the ladder.
        assert_eq!(format_bytes(u64::MAX, Some(0)), "16 EiB");
        assert_eq!(format_bytes(u64::MAX, None), "16 EiB");
    }

    #[test]
    fn format_bytes_si_uses_lowercase_kilo() {
        assert_eq!(format_bytes_si(1_000, None), "1 kB");
        let rendered = format_bytes_si(1_000, None);
        assert!(
            rendered.contains('k'),
            "kilo prefix must be lowercase: {rendered}"
        );
        assert!(!rendered.contains('K'));
        assert_eq!(format_bytes_si(1_000_000, None), "1 MB");
        assert_eq!(format_bytes_si(1_500_000, Some(1)), "1.5 MB");
        assert_eq!(format_bytes_si(1_000, Some(2)), "1.00 kB");
        assert_eq!(format_bytes_si(512, Some(2)), "512 B");
    }

    #[test]
    fn parse_bytes_accepts_all_documented_forms() {
        assert_eq!(parse_bytes("64MiB"), Ok(67_108_864));
        assert_eq!(parse_bytes("64 MiB"), Ok(67_108_864));
        assert_eq!(parse_bytes("64mib"), Ok(67_108_864));
        assert_eq!(parse_bytes("1.5GiB"), Ok(1_610_612_736));
        assert_eq!(parse_bytes("512"), Ok(512));
        assert_eq!(parse_bytes("512B"), Ok(512));
        assert_eq!(parse_bytes("10kB"), Ok(10_000));
        assert_eq!(parse_bytes("1Ki"), Ok(1_024));
        assert_eq!(parse_bytes("+1MiB"), Ok(1_048_576));
        assert_eq!(parse_bytes("1K"), Ok(1_000));
        assert_eq!(parse_bytes("1KB"), Ok(1_000));
        assert_eq!(parse_bytes("  1.5 GiB  "), Ok(1_610_612_736));
    }

    #[test]
    fn parse_bytes_rejects_bad_input() {
        for bad in ["", " ", "-1MiB", "1.2.3MiB", "1MiBx", "1ZiB"] {
            assert!(parse_bytes(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(parse_bytes(""), Err(ParseError::Empty));
        assert_eq!(parse_bytes("   "), Err(ParseError::Empty));
        assert_eq!(parse_bytes("-1MiB"), Err(ParseError::InvalidNumber));
        assert_eq!(parse_bytes("1.2.3MiB"), Err(ParseError::InvalidNumber));
        assert_eq!(parse_bytes("1MiBx"), Err(ParseError::UnknownUnit));
        assert_eq!(parse_bytes("1ZiB"), Err(ParseError::UnknownUnit));
        assert_eq!(
            parse_bytes("18446744073709551616"),
            Err(ParseError::Overflow)
        );
        assert_eq!(
            parse_bytes("18446744073709551616B"),
            Err(ParseError::Overflow)
        );
    }

    #[test]
    fn parse_bytes_round_trips_exactly_representable_values() {
        for unit in BYTES_IEC {
            let base = unit.divisor;
            let one = u64::try_from(base).expect("one unit fits u64");
            for decimals in 0..=3u8 {
                let rendered = format_bytes(one, Some(decimals));
                assert_eq!(
                    parse_bytes(&rendered),
                    Ok(one),
                    "one {unit:?} at {decimals} decimals rendered {rendered}"
                );
            }
            // 1.5 units round-trips for any decimals >= 1 (at 0 decimals the
            // half-up rounding deliberately produces 2 units).
            let one_and_half = u64::try_from(base + base / 2).expect("1.5 units fits u64");
            for decimals in 1..=3u8 {
                let rendered = format_bytes(one_and_half, Some(decimals));
                assert_eq!(
                    parse_bytes(&rendered),
                    Ok(one_and_half),
                    "1.5 {unit:?} at {decimals} decimals rendered {rendered}"
                );
            }
        }
    }

    #[test]
    fn format_count_renders_metric_prefixes() {
        assert_eq!(format_count(0, None), "0");
        assert_eq!(format_count(999, None), "999");
        assert_eq!(format_count(1_000, None), "1k");
        assert_eq!(format_count(15_320, None), "15.32k");
        assert_eq!(format_count(1_280, None), "1.28k");
        assert_eq!(format_count(16_600, None), "16.6k");
        assert_eq!(format_count(10_000, None), "10k");
        assert_eq!(format_count(1_500_000, None), "1.5M");
        assert_eq!(format_count(u64::MAX, None), "18.45E");
        assert_eq!(format_count(1_000, Some(2)), "1.00k");
        assert_eq!(format_count(15_320, Some(2)), "15.32k");
        assert_eq!(format_count(999, Some(2)), "999");
        assert_eq!(format_count(0, Some(2)), "0");
    }

    #[test]
    fn format_percent_renders_whole_percents_half_up() {
        let nz = |n: u64| NonZeroU64::new(n).expect("nonzero test denominator");
        assert_eq!(format_percent(0, nz(200), Some(0)), "0%");
        // Exact half-percent ties round up in integer arithmetic, matching the
        // module's half-up rule (the float path would render 57% for 115/200).
        assert_eq!(format_percent(115, nz(200), Some(0)), "58%");
        assert_eq!(format_percent(23, nz(40), Some(0)), "58%");
        assert_eq!(format_percent(29, nz(200), Some(0)), "15%");
        assert_eq!(format_percent(1, nz(200), Some(0)), "1%");
        assert_eq!(format_percent(1, nz(201), Some(0)), "0%");
        assert_eq!(format_percent(200, nz(200), Some(0)), "100%");
        // A numerator above the denominator renders past 100%.
        assert_eq!(format_percent(300, nz(200), Some(0)), "150%");
    }

    #[test]
    fn format_percent_follows_the_shared_decimals_contract() {
        let nz = |n: u64| NonZeroU64::new(n).expect("nonzero test denominator");
        assert_eq!(format_percent(1, nz(3), None), "33.33%");
        assert_eq!(format_percent(1, nz(3), Some(1)), "33.3%");
        assert_eq!(format_percent(1, nz(3), Some(2)), "33.33%");
        assert_eq!(format_percent(2, nz(3), None), "66.67%");
        assert_eq!(format_percent(1, nz(2), Some(2)), "50.00%");
        // `None` trims trailing zeros and the trailing decimal point.
        assert_eq!(format_percent(1, nz(4), None), "25%");
        assert_eq!(format_percent(1, nz(4), Some(0)), "25%");
    }

    #[test]
    fn format_percent_degrades_to_whole_percent_on_scale_overflow() {
        // A near-u64::MAX numerator at the maximum decimal count overflows the
        // scaled u128 product; the renderer degrades to a whole percent rather
        // than panicking.
        let one = NonZeroU64::new(1).expect("nonzero test denominator");
        assert_eq!(
            format_percent(u64::MAX, one, Some(18)),
            "1844674407370955161500%"
        );
        // At 17 decimals the scaled product still fits u128 and keeps decimals.
        assert!(format_percent(u64::MAX, one, Some(17)).contains('.'));
    }

    #[test]
    fn parse_count_accepts_suffixes_and_rejects_bad_input() {
        assert_eq!(parse_count("15.32k"), Ok(15_320));
        assert_eq!(parse_count("1.5M"), Ok(1_500_000));
        assert_eq!(parse_count("1K"), Ok(1_000));
        assert_eq!(parse_count("847"), Ok(847));
        assert_eq!(parse_count("1.5 M"), Ok(1_500_000));
        for bad in ["", " ", "-5", "5x", "1.2.3k"] {
            assert!(parse_count(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(
            parse_count("18446744073709551616"),
            Err(ParseError::Overflow)
        );
        assert_eq!(
            parse_count("18446744073709551616k"),
            Err(ParseError::Overflow)
        );
    }

    #[test]
    fn format_duration_renders_a_single_unit() {
        assert_eq!(format_duration(Duration::ZERO, None), "0 s");
        assert_eq!(format_duration(Duration::from_secs(3), None), "3 s");
        assert_eq!(format_duration(Duration::from_millis(1_500), None), "1.5 s");
        assert_eq!(format_duration(Duration::from_millis(300), None), "300 ms");
        assert_eq!(format_duration(Duration::from_secs(90), None), "1.5 m");
        assert_eq!(format_duration(Duration::from_hours(1), None), "1 h");
        assert_eq!(format_duration(Duration::from_hours(36), None), "1.5 d");
        assert_eq!(format_duration(Duration::from_nanos(500), None), "500 ns");
        assert_eq!(
            format_duration(Duration::from_nanos(1_500), None),
            "1.5 \u{00B5}s"
        );
    }

    #[test]
    fn parse_duration_round_trips_and_rejects_bad_input() {
        for text in [
            "0 s",
            "3 s",
            "1.5 s",
            "300 ms",
            "1.5 m",
            "1 h",
            "1.5 d",
            "500 ns",
            "1.5 \u{00B5}s",
        ] {
            let duration = parse_duration(text).expect("valid duration");
            assert_eq!(format_duration(duration, None), text, "text={text:?}");
        }
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("1us"), Ok(Duration::from_nanos(1_000)));
        assert_eq!(
            parse_duration("1 \u{00B5}s"),
            Ok(Duration::from_nanos(1_000))
        );
        for bad in ["1h 30m", "5S", "5x", "-1s"] {
            assert!(parse_duration(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(
            parse_duration("18446744073709551616s"),
            Err(ParseError::Overflow)
        );
    }
}
