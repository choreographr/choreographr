//! models.dev refresh integration tests, driven against a loopback mock.
//!
//! These exercise the *wire* half of the runtime refresh — the conditional
//! GET's `If-None-Match`, the `304 Not Modified` round trip, and `--force`'s
//! `Cache-Control: no-cache` — against [`MockProvider`] on a loopback port, so
//! they need no network access and no account, and their assertions are exact
//! rather than loosened to whatever a live endpoint happens to serve.
//!
//! Marked `#[ignore]` (run via `cargo test-integration`) because they bind a
//! socket: repo policy puts socket-binding tests in the integration suite.
//! Everything *deterministic* about the refresh pipeline (etag guard,
//! normalization, merge, fingerprint compare) is unit tested in `src/`.

use choreo_ai_protocols::catalog::refresh::{RefreshOutcome, fetch_modelsdev_from};
use choreo_ai_protocols::normalize_modelsdev;
use choreo_ai_protocols::test_utils::{CapturedRequest, MockProvider, MockReply};

/// A minimal models.dev-shaped snapshot: an object keyed by provider slug, each
/// provider carrying `name`, the AI SDK `npm` package, and a `models` map.
/// Small on purpose — the tests assert the refresh wire, not catalog breadth.
const BODY: &str = r#"{
    "openai": {
        "name": "OpenAI",
        "npm": "@ai-sdk/openai",
        "models": {
            "gpt-5.4": {"reasoning": true, "limit": {"context": 400000, "output": 131072}}
        }
    },
    "anthropic": {
        "name": "Anthropic",
        "npm": "@ai-sdk/anthropic",
        "models": {
            "claude-haiku-4-5": {"reasoning": true, "limit": {"context": 200000, "output": 131072}}
        }
    }
}"#;

/// The entity tag the mock serves on every 200.
const ETAG: &str = "\"v1\"";

/// A 200 carrying the snapshot body and its `ETag`.
fn ok_reply() -> MockReply {
    MockReply::new(200, "application/json", BODY).with_header("ETag", ETAG)
}

/// A `304 Not Modified` with an empty body.
fn not_modified_reply() -> MockReply {
    MockReply::new(304, "application/json", "")
}

/// A plain fetch (no cached etag) must return the body and its etag, send no
/// conditional header, and normalize into a non-empty catalog.
#[ignore = "integration"]
#[test]
fn fetch_normalizes_to_a_catalog() {
    let mock = MockProvider::start_replies(vec![ok_reply()]);

    let outcome = fetch_modelsdev_from(&mock.base_url("api.json"), None, false)
        .expect("models.dev fetch succeeds");
    let RefreshOutcome::Fetched { json, etag } = &outcome else {
        panic!("a plain GET (no etag) must never 304; got {outcome:?}");
    };
    assert_eq!(json.as_str(), BODY);
    assert_eq!(etag.as_deref(), Some(ETAG));

    let catalog = normalize_modelsdev(json);
    assert!(
        !catalog.is_empty(),
        "the snapshot must normalize to a catalog"
    );

    // No cached etag means no conditional request header goes on the wire.
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("if-none-match"), None);
}

/// A second fetch carrying the first fetch's etag must send it as
/// `If-None-Match` and receive `304 Not Modified`.
#[ignore = "integration"]
#[test]
fn conditional_round_trip_yields_not_modified() {
    // Answer by what the request asked: a matching `If-None-Match` is a 304,
    // anything else is a fresh 200 carrying the etag.
    let mock = MockProvider::start_responding_replies(|request: &CapturedRequest| {
        if request.header("if-none-match") == Some(ETAG) {
            not_modified_reply()
        } else {
            ok_reply()
        }
    });
    let url = mock.base_url("api.json");

    let first = fetch_modelsdev_from(&url, None, false).expect("first fetch succeeds");
    let RefreshOutcome::Fetched { etag, .. } = first else {
        panic!("a plain GET must be a 200; got {first:?}");
    };
    let etag = etag.expect("the 200 carries an etag");

    let second = fetch_modelsdev_from(&url, Some(&etag), false).expect("conditional GET succeeds");
    assert_eq!(second, RefreshOutcome::NotModified);

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("if-none-match"), Some(ETAG));
}

/// `--force` must send `Cache-Control: no-cache` and must *not* send
/// `If-None-Match`, so the server answers with a fresh 200 even though the
/// caller holds a valid etag.
#[ignore = "integration"]
#[test]
fn force_bypasses_the_etag() {
    let mock = MockProvider::start_replies(vec![ok_reply()]);

    let url = mock.base_url("api.json");
    let first = fetch_modelsdev_from(&url, None, false).expect("first fetch succeeds");
    let RefreshOutcome::Fetched { .. } = first else {
        panic!("a plain GET must be a 200; got {first:?}");
    };

    let forced = fetch_modelsdev_from(&url, Some(ETAG), true).expect("forced fetch succeeds");
    let RefreshOutcome::Fetched { json, .. } = forced else {
        panic!("a forced fetch must return a fresh body; got {forced:?}");
    };
    assert_eq!(json, BODY);

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("cache-control"), Some("no-cache"));
    assert_eq!(requests[1].header("if-none-match"), None);
}
