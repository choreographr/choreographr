//! Value formatting shared by the status bar and the session-manager detail
//! pane: timestamps and the two cumulative-token readouts.
//!
//! Every counter here goes through the shared [`choreo_shared::quantity`]
//! count formatter so the token surfaces agree with each other and with the
//! context-window fill drawn beside them (which uses the same count formatter
//! and `humfmt::percent`): small values render verbatim, large ones gain
//! lowercase metric prefixes (`15.32k`), and trailing decimal zeros are trimmed.
//!
//! [`format_timestamp`] takes Unix **milliseconds**, not seconds, and always
//! produces ASCII — callers use its width to reserve columns, so a localized or
//! multi-byte rendering would misalign the row it labels.

use choreo_proto::TokenUsage;
use choreo_shared::quantity::format_count;
use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use std::fmt::Write as _;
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

/// The status bar's cumulative token readout, e.g. `↑15.32k ↓1.28k`.
///
/// Both counters pass through the shared count formatter so the readout stays
/// consistent with the context-window fill rendered beside it (which already
/// uses the same count formatter and `humfmt::percent`): small sessions
/// (< `1_000` tokens) render verbatim, large ones get lowercase metric
/// prefixes (`k`, `M`, …) with trimmed decimals.
pub(crate) fn status_token_readout(usage: &TokenUsage) -> String {
    format!(
        "↑{} ↓{}",
        format_count(u64::from(usage.input_tokens), None),
        format_count(u64::from(usage.output_tokens), None),
    )
}

/// The session-detail "Tokens:" line, e.g.
/// `Tokens:        15.32k in / 1.28k out (16.6k total)`.
///
/// Same shared count formatter treatment as the status bar's readout so the
/// two token surfaces agree; the `Tokens:        ` label keeps the column
/// aligned with its neighbours (`Working Dir:`, `Turn Count:`, …).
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
