//! models.dev runtime refresh — conditional GET with etag support.
//!
//! This module owns the *fetch* half of the S4 runtime refresh: it is the
//! only place that talks to models.dev, and it lives in `choreo-ai-protocols`
//! because that crate already owns `ureq` + the normalization pipeline
//! ([`crate::catalog::normalize_modelsdev`]). The daemon's maintenance thread
//! calls [`fetch_modelsdev`] with the cached etag and hands the result to the
//! daemon command loop, which merges overlays, swaps the
//! [`PROVIDER_CATALOG`](crate::catalog::PROVIDER_CATALOG),
//! and persists the cache — so the fetch itself stays out of the command loop
//! (it can block for the whole timeout) and the pure normalization/merge stays
//! unit-testable here.
//!
//! models.dev serves `ETag` + `must-revalidate`, so a conditional GET with
//! `If-None-Match` returns `304 Not Modified` when the cache is current. A
//! `--force` refresh sends `Cache-Control: no-cache` and skips the etag,
//! forcing a fresh 200.

use std::io::Read;
use std::time::Duration;

use thiserror::Error;
use tracing::warn;

/// The models.dev API snapshot endpoint. Serves the full provider/model
/// catalog as a JSON object keyed by provider slug.
pub const MODELSDEV_URL: &str = "https://models.dev/api.json";

/// Total wall-clock budget for one refresh fetch (DNS → connect → headers →
/// body). models.dev serves a multi-MB JSON body; 30s is generous for that.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard cap on the response body. models.dev's snapshot is ~2–3 MB; the cap
/// bounds memory if the endpoint ever starts serving something pathological.
const MAX_BODY_BYTES: u64 = 32 * 1024 * 1024;

/// Result of a conditional GET against models.dev.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// `304 Not Modified` — the cached catalog is current.
    NotModified,
    /// `200 OK` — the remote changed. `etag` is the new entity tag (absent
    /// if the server did not send one) and must replace the cached value.
    Fetched {
        /// The raw models.dev JSON snapshot body.
        json: String,
        /// The new entity tag, absent when the server sent none.
        etag: Option<String>,
    },
}

/// Structured fetch errors — never a panic. The maintenance thread logs them
/// and retries later; a `/refresh-models` request surfaces them to the client
/// as `ModelsRefreshFailed`.
#[derive(Debug, Error)]
pub enum RefreshError {
    /// ureq transport failure (DNS, connect, TLS, timeout, …).
    #[error("network error: {0}")]
    Network(String),
    /// Non-200/304 HTTP status (the agent is configured with
    /// `http_status_as_error(false)`, so these arrive as responses, not
    /// errors).
    #[error("models.dev returned HTTP {status}")]
    HttpStatus {
        /// The non-200/304 HTTP status the server returned.
        status: u16,
    },
    /// Failed to read the response body.
    #[error("failed to read response body: {0}")]
    Body(#[from] std::io::Error),
    /// The body is not valid UTF-8 (it should be JSON).
    #[error("response body is not valid UTF-8")]
    InvalidUtf8,
    /// The body exceeded the cap.
    #[error("response body exceeded the {MAX_BODY_BYTES}-byte cap")]
    BodyTooLarge,
}

/// Fetch the models.dev snapshot from [`MODELSDEV_URL`] with a conditional
/// GET.
///
/// * `current_etag` — the cached etag, sent as `If-None-Match` (skipped when
///   `None`, and always skipped when `force` is set).
/// * `force` — send `Cache-Control: no-cache` and bypass the etag so the
///   server returns a fresh 200 even if nothing changed.
///
/// # Errors
///
/// Returns [`RefreshError`] on network failure, non-200/304 status, or body
/// parsing failures, and [`RefreshError::InvalidUtf8`] /
/// [`RefreshError::BodyTooLarge`] when the body is not usable. A 304 is a
/// normal outcome, not an error: it resolves to
/// [`RefreshOutcome::NotModified`], while a 200 resolves to
/// [`RefreshOutcome::Fetched`].
pub fn fetch_modelsdev(
    current_etag: Option<&str>,
    force: bool,
) -> Result<RefreshOutcome, RefreshError> {
    fetch_modelsdev_from(MODELSDEV_URL, current_etag, force)
}

/// Fetch a models.dev-shaped snapshot from `url` with a conditional GET.
///
/// The wire behaviour (request headers, status handling, body cap, empty-body
/// rejection) is identical to [`fetch_modelsdev`]; parameterising the URL is
/// what lets tests exercise a conditional GET — `If-None-Match`, `304 Not
/// Modified`, `ETag` — against a loopback mock instead of the live endpoint.
/// This is an integration-test seam, not part of the crate's stable API
/// surface (`#[doc(hidden)]`; production callers use [`fetch_modelsdev`]).
///
/// * `url` — the absolute snapshot endpoint to request.
/// * `current_etag` — the cached etag, sent as `If-None-Match` (skipped when
///   `None`, and always skipped when `force` is set).
/// * `force` — send `Cache-Control: no-cache` and bypass the etag so the
///   server returns a fresh 200 even if nothing changed.
///
/// # Errors
///
/// Returns [`RefreshError`] on network failure, non-200/304 status, or body
/// parsing failures, and [`RefreshError::InvalidUtf8`] /
/// [`RefreshError::BodyTooLarge`] when the body is not usable. A 304 is a
/// normal outcome, not an error: it resolves to
/// [`RefreshOutcome::NotModified`], while a 200 resolves to
/// [`RefreshOutcome::Fetched`].
#[doc(hidden)]
pub fn fetch_modelsdev_from(
    url: &str,
    current_etag: Option<&str>,
    force: bool,
) -> Result<RefreshOutcome, RefreshError> {
    // Status-match enum used below; hoisted per clippy::items_after_statements.
    use ureq::http::StatusCode;

    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(FETCH_TIMEOUT))
            // Status errors are handled explicitly below: 304 is a *normal*
            // outcome here, not an error.
            .http_status_as_error(false)
            .build(),
    );

    let mut request = agent.get(url);
    if force {
        // `--force`: tell any intermediate cache to revalidate too, and do
        // not send If-None-Match so the origin must produce a fresh body.
        request = request.header("Cache-Control", "no-cache");
    } else if should_send_if_none_match(current_etag) {
        request = request.header("If-None-Match", current_etag.unwrap_or_default());
    }

    let response = request
        .call()
        .map_err(|e| RefreshError::Network(e.to_string()))?;
    let status = response.status();

    match status {
        StatusCode::NOT_MODIFIED => Ok(RefreshOutcome::NotModified),
        StatusCode::OK => {
            // Capture the etag BEFORE consuming the body (headers are borrowed
            // from the response).
            let etag = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let json = read_body(response)?;
            if json.is_empty() {
                // A 200 with an empty body would normalize to an empty
                // catalog; treat it as a fetch failure so the caller keeps
                // the current catalog instead of swapping in nothing.
                warn!("models.dev returned an empty body");
                return Err(RefreshError::Body(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "models.dev returned an empty body",
                )));
            }
            Ok(RefreshOutcome::Fetched { json, etag })
        }
        other => Err(RefreshError::HttpStatus {
            status: other.as_u16(),
        }),
    }
}

/// Whether to attach an `If-None-Match` header for the given cached etag.
/// The value must be a **well-formed HTTP entity-tag** — an empty or
/// malformed value (e.g. a truncated sidecar) must NOT be sent: an invalid
/// header would break the conditional GET. Extracted as a pure function so
/// the header logic is unit-testable without a network round trip.
fn should_send_if_none_match(etag: Option<&str>) -> bool {
    matches!(etag, Some(e) if is_well_formed_etag(e))
}

/// A valid HTTP entity-tag: a quoted opaque string of at least one character,
/// optionally weak-prefixed (`W/"…"`). Everything else — empty, unquoted
/// garbage from a truncated sidecar, an unterminated quote, an empty `""`
/// (RFC 7232 requires a non-empty opaque-tag) — fails and is never sent on
/// the wire.
fn is_well_formed_etag(etag: &str) -> bool {
    let body = etag.trim_prefix("W/");
    // Two quotes plus at least one opaque-tag character between them.
    body.len() >= 3 && body.starts_with('"') && body.ends_with('"')
}

/// Read the full response body into a `String`, bounded by [`MAX_BODY_BYTES`].
///
/// The reader is capped at `MAX_BODY_BYTES + 1` so an exactly-at-cap body is
/// accepted: with a cap of exactly `MAX_BODY_BYTES`, a body of exactly that
/// size would be indistinguishable from one that was truncated at the cap, and
/// a legitimately-sized catalog would be refused. Only a body that actually
/// exceeds the cap trips the check (`len > MAX_BODY_BYTES`).
fn read_body(response: ureq::http::Response<ureq::Body>) -> Result<String, RefreshError> {
    let mut bytes = Vec::with_capacity(256 * 1024);
    // Read up to MAX+1 bytes: a body at or under the cap fits; anything over
    // it leaves a byte behind, which is how the truncation is detected.
    let mut reader = response.into_body().into_reader().take(MAX_BODY_BYTES + 1);
    reader.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BODY_BYTES {
        // The cap was exceeded: the body is pathological — refuse it rather
        // than feed a truncated catalog into normalization.
        return Err(RefreshError::BodyTooLarge);
    }
    String::from_utf8(bytes).map_err(|_| RefreshError::InvalidUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_is_the_models_dev_snapshot_endpoint() {
        // The endpoint is load-bearing: a typo here would silently refresh
        // against the wrong host forever. Pin it.
        assert_eq!(MODELSDEV_URL, "https://models.dev/api.json");
    }

    #[test]
    fn etag_guard_skips_empty_and_malformed_etags() {
        // The maintenance thread may hold an empty etag (e.g. a sidecar that
        // was truncated) or unquoted garbage. Sending those as If-None-Match
        // would be invalid — the guard must fall back to a plain GET. Only a
        // well-formed entity-tag (`"…"` or weak `W/"…"`) is sent.
        assert!(!should_send_if_none_match(None));
        assert!(!should_send_if_none_match(Some("")));
        assert!(!should_send_if_none_match(Some("garbage")));
        assert!(!should_send_if_none_match(Some("\"unterminated")));
        assert!(!should_send_if_none_match(Some("\"\""))); // empty quoted tag
        assert!(should_send_if_none_match(Some("\"abc123\"")));
        assert!(should_send_if_none_match(Some("W/\"abc123\"")));
    }
}
