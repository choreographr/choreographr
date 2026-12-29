//! Value formatting shared by the status bar and the session-manager detail
//! pane: timestamps and the two cumulative-token readouts.
//!
//! Every counter here goes through the shared [`choreo_shared::quantity`]
//! count formatter so the token surfaces agree with each other and with the
//! context-window fill drawn beside them (which uses the same count formatter
//! and [`context_percent`]): small values render verbatim and large
//! ones gain lowercase metric prefixes (`15k`, `1.28k`). The status-bar token
//! counts round to whole numbers with no decimal places (`15k`, not `15.32k`),
//! while the session-manager detail pane keeps the formatter's trimmed decimals
//! (`15.32k`).
//!
//! [`format_timestamp`] takes Unix **milliseconds**, not seconds, and always
//! produces ASCII — callers use its width to reserve columns, so a localized or
//! multi-byte rendering would misalign the row it labels.

use choreo_proto::TokenUsage;
use choreo_shared::quantity::{format_count, format_percent};
use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::sync::LazyLock;

/// The process's local time zone, resolved once for the whole run.
///
/// [`format_timestamp`] is called for every timestamp row drawn, and
/// `TimeZone::system` re-reads the host's `/etc/localtime` (or the `TZ`
/// variable) on each call, so resolving it per render would repeat that file
/// work per row. `TimeZone::system` is infallible: when the system zone cannot
/// be discovered it falls back to a zone that behaves like UTC. That is the
/// right degradation for a display formatter — an offset timestamp is far
/// better than a TUI that cannot draw, and either way the output keeps its
/// fixed ASCII width.
static LOCAL_TZ: LazyLock<TimeZone> = LazyLock::new(TimeZone::system);

/// Format a Unix-epoch-milliseconds timestamp as simplified absolute time.
///
/// - today → "14:32" (time only)
/// - this calendar year → "Mar 5"
/// - older → "Mar 5 2024"
///
/// A non-positive timestamp, and one outside jiff's representable range, render
/// as "-" so callers keep their reserved width.
pub(crate) fn format_timestamp(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "-".to_string();
    }

    // Milliseconds far outside jiff's ±9999-year span are the only failure
    // here; they are as unrenderable as a zero timestamp.
    let Ok(ts) = Timestamp::from_millisecond(ts_ms) else {
        return "-".to_string();
    };

    // "Today" is decided against the same zone the timestamp is rendered in,
    // so the two dates are never compared across zones.
    let dt = ZonedDateTime::new(ts, LOCAL_TZ.clone());
    let now = ZonedDateTime::new(Timestamp::now(), LOCAL_TZ.clone());
    if dt.date() == now.date() {
        dt.strftime("%H:%M").to_string()
    } else if dt.year() == now.year() {
        dt.strftime("%b %d").to_string()
    } else {
        dt.strftime("%b %d %Y").to_string()
    }
}

/// Format the context-window fill percentage with **no decimal places**,
/// e.g. `8%` rather than `8.3%`, or `None` when the context window is zero
/// (there is no ratio to show).
///
/// The ratio is `current / limit`, rendered by the shared
/// [`choreo_shared::quantity::format_percent`], so the rounding is exact
/// half-up in integer arithmetic rather than a float product.
pub(crate) fn context_percent(current: u32, limit: u32) -> Option<String> {
    NonZeroU64::new(u64::from(limit))
        .map(|denominator| format_percent(u64::from(current), denominator, Some(0)))
}

/// Format a status-bar token count with **no decimal places**, e.g. `15k`.
///
/// The status bar is a single clipped line, so its token counters round to a
/// whole metric-prefixed unit (and render verbatim below `1_000`) instead of
/// carrying fractional digits like `15.32k`. Every token number the status bar
/// draws — the `↑in ↓out` readout and the context-window fill — goes through
/// this helper so they stay consistent with each other.
pub(crate) fn status_token_count(count: u32) -> String {
    format_count(u64::from(count), Some(0))
}

/// The status bar's cumulative token readout, e.g. `↑15k ↓1k`.
///
/// Both counters pass through [`status_token_count`], so they render verbatim
/// below `1_000` and otherwise round to a whole lowercase metric-prefixed unit
/// with no decimal places (matching the context-window fill beside them).
pub(crate) fn status_token_readout(usage: &TokenUsage) -> String {
    format!(
        "↑{} ↓{}",
        status_token_count(usage.input_tokens),
        status_token_count(usage.output_tokens),
    )
}

/// The session-detail "Tokens:" line, e.g.
/// `Tokens:        15.32k in / 1.28k out (16.6k total)`.
///
/// Uses the shared count formatter's trimmed decimals (`15.32k`) — the detail
/// pane has room for the precision the single-line status bar rounds away — and
/// the `Tokens:        ` label keeps the column aligned with its neighbours
/// (`Working Dir:`, `Turn Count:`, …).
pub(crate) fn session_detail_tokens_line(usage: &TokenUsage) -> String {
    let mut line = format!(
        "Tokens:        {} in / {} out ({} total)",
        format_count(u64::from(usage.input_tokens), None),
        format_count(u64::from(usage.output_tokens), None),
        format_count(u64::from(usage.total_tokens), None),
    );
    // Cached prompt tokens are a subset of the input count; annotate only
    // when the provider actually reported them so the common case is unchanged.
    if usage.cached_tokens > 0 {
        // `String`'s `fmt::Write` impl is infallible; the `Result` is
        // discarded on purpose (write! to a String can never fail).
        let _ = write!(
            line,
            " ({} cached)",
            format_count(u64::from(usage.cached_tokens), None)
        );
    }
    line
}
