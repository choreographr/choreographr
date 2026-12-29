use crate::render::*;
use choreo_proto::{SessionStatus, TokenUsage};

// ── format_status tests ──

#[test]
fn format_status_retrying() {
    let status = SessionStatus::Retrying {
        attempt: 2,
        max_attempts: 5,
        delay_ms: 3000,
    };
    assert_eq!(format_status(&status), "retrying (2/5, 3 s)");
}

#[test]
fn format_status_retrying_first_attempt() {
    let status = SessionStatus::Retrying {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 1500,
    };
    assert_eq!(format_status(&status), "retrying (1/3, 1.5 s)");
}

#[test]
fn format_status_retrying_second() {
    let status = SessionStatus::Retrying {
        attempt: 2,
        max_attempts: 3,
        delay_ms: 2000,
    };
    assert_eq!(format_status(&status), "retrying (2/3, 2 s)");
}

// ── Cumulative token readouts (status bar + session detail) ──

#[test]
fn status_token_readout_small_counts_pass_through() {
    // Below the 1_000 compact threshold the shared count formatter renders
    // verbatim, so small sessions show their exact token counts.
    let usage = TokenUsage {
        input_tokens: 847,
        output_tokens: 23,
        total_tokens: 870,
        cached_tokens: 0,
        cache_write_tokens: 0,
    };
    assert_eq!(status_token_readout(&usage), "↑847 ↓23");
}

#[test]
fn status_token_readout_compacts_large_counts_without_decimals() {
    // Above the threshold the status bar rounds to a whole metric-prefixed
    // unit with no decimal places: 15_320 -> "15k", 1_280 -> "1k". The detail
    // pane (see below) keeps the formatter's trimmed decimals.
    let usage = TokenUsage {
        input_tokens: 15_320,
        output_tokens: 1_280,
        total_tokens: 16_600,
        cached_tokens: 0,
        cache_write_tokens: 0,
    };
    assert_eq!(status_token_readout(&usage), "↑15k ↓1k");
}

#[test]
fn status_token_count_has_no_decimals() {
    assert_eq!(status_token_count(847), "847");
    assert_eq!(status_token_count(15_320), "15k");
    assert_eq!(status_token_count(1_280), "1k");
    assert_eq!(status_token_count(16_600), "17k");
    assert_eq!(status_token_count(1_500_000), "2M");
}

#[test]
fn context_percent_has_no_decimals() {
    // Whole-percent rendering with exact integer half-up rounding, so the
    // 57.5% tie lands on 58% (the float path previously rendered 57%).
    assert_eq!(context_percent(0, 200).as_deref(), Some("0%"));
    assert_eq!(context_percent(16, 200).as_deref(), Some("8%"));
    assert_eq!(context_percent(17, 200).as_deref(), Some("9%"));
    assert_eq!(context_percent(115, 200).as_deref(), Some("58%"));
    assert_eq!(context_percent(200, 200).as_deref(), Some("100%"));
}

#[test]
fn context_percent_is_none_for_a_zero_window() {
    assert_eq!(context_percent(0, 0), None);
    assert_eq!(context_percent(1, 0), None);
}

#[test]
fn status_token_readout_zero() {
    assert_eq!(status_token_readout(&TokenUsage::default()), "↑0 ↓0");
}

#[test]
fn session_detail_tokens_line_compacts_and_keeps_label_alignment() {
    let usage = TokenUsage {
        input_tokens: 15_320,
        output_tokens: 1_280,
        total_tokens: 16_600,
        cached_tokens: 0,
        cache_write_tokens: 0,
    };
    assert_eq!(
        session_detail_tokens_line(&usage),
        "Tokens:        15.32k in / 1.28k out (16.6k total)"
    );
}

#[test]
fn session_detail_tokens_line_annotates_cached_tokens_when_reported() {
    // z.ai reports cached prompt tokens; the detail line annotates them as a
    // subset of the input count. Zero cached stays silent (see the test above).
    let usage = TokenUsage {
        input_tokens: 15_320,
        output_tokens: 1_280,
        total_tokens: 16_600,
        cached_tokens: 10_000,
        cache_write_tokens: 0,
    };
    assert_eq!(
        session_detail_tokens_line(&usage),
        "Tokens:        15.32k in / 1.28k out (16.6k total) (10k cached)"
    );
}

#[test]
fn session_detail_tokens_line_small_counts_pass_through() {
    let usage = TokenUsage {
        input_tokens: 42,
        output_tokens: 7,
        total_tokens: 49,
        cached_tokens: 0,
        cache_write_tokens: 0,
    };
    assert_eq!(
        session_detail_tokens_line(&usage),
        "Tokens:        42 in / 7 out (49 total)"
    );
}

// ── format_timestamp ──────────────────────────────────────────────────

#[test]
fn format_timestamp_zero_or_negative_is_dash() {
    assert_eq!(format_timestamp(0), "-");
    assert_eq!(format_timestamp(-5), "-");
}

#[test]
fn format_timestamp_today_shows_time_only() {
    let now = jiff::Timestamp::now();
    let s = format_timestamp(now.as_millisecond());
    assert!(
        s.len() == 5 && s.contains(':'),
        "today renders as HH:MM, got {s}"
    );
}

#[test]
fn format_timestamp_same_year_shows_month_and_day() {
    let tz = jiff::tz::TimeZone::system();
    let now = jiff::ZonedDateTime::now();
    // A fixed mid-year date is always in the current calendar year; if it
    // happens to be today, nudge to a neighbouring date that still can't be
    // today and is guaranteed to stay in the same year.
    let mut dt = tz
        .to_zoned_datetime(jiff::civil::date(now.year(), 6, 15).at(12, 0, 0, 0))
        .expect("valid date");
    if dt.date() == now.date() {
        dt = tz
            .to_zoned_datetime(jiff::civil::date(now.year(), 6, 16).at(12, 0, 0, 0))
            .expect("valid date");
    }
    let s = format_timestamp(dt.timestamp().as_millisecond());
    assert_eq!(
        s,
        dt.strftime("%b %d").to_string(),
        "same-year date shows month+day"
    );
    assert!(!s.contains(':'), "no time for non-today same-year dates");
}

#[test]
fn format_timestamp_older_year_shows_full_date() {
    let tz = jiff::tz::TimeZone::system();
    let year = jiff::ZonedDateTime::now().year() - 2;
    let dt = tz
        .to_zoned_datetime(jiff::civil::date(year, 6, 15).at(12, 0, 0, 0))
        .expect("valid date");
    let s = format_timestamp(dt.timestamp().as_millisecond());
    assert_eq!(
        s,
        dt.strftime("%b %d %Y").to_string(),
        "older dates include the year"
    );
}
