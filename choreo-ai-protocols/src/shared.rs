use std::io;

use choreo_proto::InferenceError;
use choreo_sockreg::{RegisteringTcpConnector, SocketRegistry};
use serde::{Deserialize, Serialize};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{ConnectProxyConnector, Connector, RustlsConnector};
use zeroize::Zeroizing;

use crate::types::{ChatTurnResult, StreamEvent};

/// Maximum number of tool calls we accept in a single streaming response.
/// Prevents OOM from a provider sending a maliciously large index.
pub const MAX_TOOL_CALLS: usize = 128;

/// Determines which JSON field carries the token limit in a chat
/// completions request body.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// Use the `max_tokens` field.
    MaxTokens,
    /// Use the `max_completion_tokens` field.
    MaxCompletionTokens,
}

/// The request auth a provider client consumes: the bearer material plus any
/// credential-derived extra headers. No refresh token here.
///
/// This is the client-side projection of the daemon's auth grant. The daemon
/// owns the durable grant (the refresh token) and any refresh machinery; a
/// client is handed only the already-derived request material, so the refresh
/// token never enters this crate. `Zeroizing` wipes the bearer bytes when the
/// value drops, and [`Debug`](std::fmt::Debug) is hand-written to redact them.
#[derive(Clone)]
pub enum RequestAuth {
    /// A plain API key, sent as `Authorization: Bearer <key>`.
    ApiKey(Zeroizing<String>),
    /// An OAuth access token plus the credential-derived extra headers its
    /// provider requires (e.g. the `ChatGPT` account id and originator
    /// headers).
    OAuth {
        /// The ephemeral bearer access token.
        access_token: Zeroizing<String>,
        /// Extra request headers the credential's provider requires. Empty when
        /// the credential derives none.
        extra_headers: Vec<(String, String)>,
    },
}

impl RequestAuth {
    /// Convenience constructor for an API-key client.
    #[must_use]
    pub fn api_key(key: impl Into<String>) -> Self {
        RequestAuth::ApiKey(Zeroizing::new(key.into()))
    }

    /// The bearer token value, without the `Bearer ` scheme prefix.
    #[must_use]
    pub fn bearer_token(&self) -> &str {
        match self {
            RequestAuth::ApiKey(key) => key.as_str(),
            RequestAuth::OAuth { access_token, .. } => access_token.as_str(),
        }
    }

    /// Build the `Authorization: Bearer <...>` header value. Wrapped in
    /// `Zeroizing` so the temporary string is wiped when it drops.
    #[must_use]
    pub fn authorization_header(&self) -> Zeroizing<String> {
        Zeroizing::new(format!("Bearer {}", self.bearer_token().trim()))
    }

    /// The credential-derived extra headers (empty for an API key).
    #[must_use]
    pub fn extra_headers(&self) -> &[(String, String)] {
        match self {
            RequestAuth::ApiKey(_) => &[],
            RequestAuth::OAuth { extra_headers, .. } => extra_headers,
        }
    }
}

/// Hand-written so a logged request auth cannot expose the bearer token
/// (`Zeroizing<String>`'s own `Debug` would print the secret inside).
impl std::fmt::Debug for RequestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestAuth::ApiKey(_) => f.write_str("RequestAuth::ApiKey(***)"),
            RequestAuth::OAuth { extra_headers, .. } => f
                .debug_struct("RequestAuth::OAuth")
                .field("access_token", &"***")
                .field("extra_headers", extra_headers)
                .finish(),
        }
    }
}

/// Unified error type for all API providers.
/// Each provider module re-exports this as its own error type.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Authentication/authorization failure (HTTP 401/403).
    #[error("unauthorized ({status}): {detail}")]
    Unauthorized {
        /// HTTP status code.
        status: u16,
        /// Provider's human-readable error detail.
        detail: String,
    },
    /// Rate limited (HTTP 429); the provider may name a cooldown.
    #[error("rate limited ({status}): {detail}")]
    RateLimited {
        /// HTTP status code.
        status: u16,
        /// Parsed `Retry-After` cooldown, when the provider sent one.
        retry_after_secs: Option<u64>,
        /// Provider's human-readable error detail.
        detail: String,
    },
    /// Server-side failure (HTTP 5xx).
    #[error("server error ({status}): {detail}")]
    ServerError {
        /// HTTP status code.
        status: u16,
        /// Provider's human-readable error detail.
        detail: String,
    },
    /// Non-retryable client error (4xx other than 401/403/429).
    #[error("client error ({status}): {detail}")]
    ClientError {
        /// HTTP status code.
        status: u16,
        /// Provider's human-readable error detail.
        detail: String,
    },
    /// The provider returned a success status but an empty body.
    #[error("provider returned an empty response")]
    EmptyResponse,
    /// The provider accepted the request but the referenced artifact is not
    /// available yet (e.g. z.ai's CDN has not published a generated image
    /// when the generation response already names its URL). This is a
    /// propagation race the adapter's own retry loop can ride out — it must
    /// never be conflated with [`ProviderError::EmptyResponse`], which means
    /// a genuinely empty body and is terminal on the download path.
    #[error("provider artifact not ready yet: {detail}")]
    NotReady {
        /// Provider's detail describing the pending artifact.
        detail: String,
    },
    /// The provider's content filter blocked the generation. The HTTP
    /// response itself was a success code, so this variant carries NO status:
    /// policy denial is not a 4xx and must not be reported as one.
    #[error("provider content filter blocked the generation: {detail}")]
    ContentFiltered {
        /// Provider's detail describing the policy block.
        detail: String,
    },
    /// The prompt exceeded the model's context window (e.g. z.ai's
    /// `finish_reason: "model_context_window_exceeded"`). Terminal: retrying
    /// the same prompt cannot succeed, and the distinct variant signals a
    /// compaction bug rather than an ordinary provider failure. Mirrors the
    /// `InferenceError` variant of the same name in `choreo-proto`.
    #[error("prompt exceeded the model's context window: {detail}")]
    ContextWindowExceeded {
        /// Provider's detail (often the raw finish reason).
        detail: String,
    },
    /// The request was cancelled (during a retry backoff or an inter-poll
    /// wait).
    #[error("request cancelled during retry backoff")]
    Cancelled,
    /// The total request deadline was exceeded while reading a streaming body.
    #[error("total request deadline exceeded while reading streaming response")]
    DeadlineExceeded,
    /// The provider truncated one or more tool call argument strings (e.g. cut
    /// off mid-stream); the affected calls were discarded.
    #[error("tool call arguments truncated by provider: {}", .discarded.iter().map(std::string::ToString::to_string).collect::<Vec<_>>().join(", "))]
    TruncatedToolCall {
        /// The tool calls discarded because their arguments were not valid
        /// JSON.
        discarded: Vec<choreo_proto::DiscardedToolCall>,
        /// How the provider said the turn ended, so "the provider cut us off at
        /// its output limit" stays distinguishable from "the arguments were
        /// malformed for some other reason".
        finish: choreo_proto::FinishOutcome,
    },
    /// The provider streamed one or more tool calls this client could not
    /// identify — the Responses adapter names a call from its `function_call`
    /// output item, and such a stream never sent one — while the turn carried
    /// no visible text either. Nothing about the turn can be run or shown, so
    /// it fails instead of being reported as an empty answer that hides what
    /// the model actually did.
    #[error(
        "provider streamed {count} tool call(s) with no identifiable function; \
         they cannot be run"
    )]
    UnidentifiedToolCalls {
        /// How many calls the stream mentioned without naming.
        count: usize,
    },
    /// An underlying I/O failure.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<crate::retry::ProviderHttpError> for ProviderError {
    fn from(err: crate::retry::ProviderHttpError) -> Self {
        match err {
            crate::retry::ProviderHttpError::Unauthorized { status, detail } => {
                ProviderError::Unauthorized { status, detail }
            }
            crate::retry::ProviderHttpError::RateLimited {
                status,
                retry_after_secs,
                detail,
            } => ProviderError::RateLimited {
                status,
                retry_after_secs,
                detail,
            },
            crate::retry::ProviderHttpError::ServerError { status, detail } => {
                ProviderError::ServerError { status, detail }
            }
            crate::retry::ProviderHttpError::ClientError { status, detail } => {
                ProviderError::ClientError { status, detail }
            }
            crate::retry::ProviderHttpError::EmptyResponse => ProviderError::EmptyResponse,
            crate::retry::ProviderHttpError::Cancelled => ProviderError::Cancelled,
            crate::retry::ProviderHttpError::Io(e) => ProviderError::Io(e),
        }
    }
}

impl From<ProviderError> for io::Error {
    fn from(err: ProviderError) -> Self {
        io::Error::other(err.to_string())
    }
}

/// Slice `buf[..n]` for a `Read::read` result.
///
/// `Read::read` guarantees `Ok(n)` with `n <= buf.len()`, so this is
/// infallible for any correctly-obtained `n`; the empty fallback exists only
/// to keep the slicing family of lints satisfied and is unreachable unless a
/// call site passes an `n` that did not come from a `read` on `buf`.
/// Shared by the SSE readers and the image-CDN download loop so each site
/// doesn't repeat the same `get(..n).unwrap_or(&[])` boilerplate.
pub(crate) fn read_slice(buf: &[u8], n: usize) -> &[u8] {
    buf.get(..n).unwrap_or(&[])
}

/// Whether a catalog provider slug is one of the fal.ai provider slugs.
///
/// The canonical allowlist — `"fal"` (the platform slug) and `"fal-ai"` (the
/// models.dev display alias some catalogs use) — lives here so the image
/// (`images::is_fal_image_provider_slug`) and video
/// (`videos::is_fal_video_provider_slug`) dispatch helpers cannot drift apart.
#[must_use]
pub(crate) fn is_fal_provider_slug(slug: &str) -> bool {
    matches!(slug, "fal" | "fal-ai")
}

/// Map a `ProviderError` variant to a stable label string.
///
/// Test-only helper. Delegates to [`InferenceError::metric_label`] so the
/// mapping cannot drift from the canonical variant list that owns it in
/// `choreo-proto` — `ProviderError` and `InferenceError` are a 1:1
/// conversion, so converting first then labeling is always correct.
#[cfg(test)]
pub(crate) fn error_type_label(e: ProviderError) -> &'static str {
    provider_error_to_inference(e).metric_label()
}

/// One recognizable family of provider tool-call rejections: the phrasings a
/// provider uses for it, the short clause naming what actually went wrong, and
/// the stable tag that identifies it on a log line.
///
/// The phrases are lowercase substrings of the provider's own detail text —
/// providers word the same defect differently, so a family collects every
/// wording we have seen rather than guessing at one canonical message.
struct ToolCallRejectionClass {
    /// Lowercase substrings that identify this family.
    phrases: &'static [&'static str],
    /// Operator-facing clause appended to the provider's own detail.
    clause: &'static str,
    /// Stable short label naming this family on the log line, so an operator
    /// can tell an unusable replayed name from an unpaired call/result without
    /// the provider's body — request-adjacent content — reaching the log.
    /// `&'static str` keeps it a bounded label set rather than free text.
    tag: &'static str,
}

/// The known tool-call rejection families, in match-priority order.
///
/// A rejected request names no field and no cause (a bare
/// `invalid function name`, or even a bodyless `400`), so the funnel below is
/// the one place that can say what the provider is objecting to. This is a
/// deliberately small, closed list of *known* classes: an unrecognized body
/// gets no clause at all, and nothing here feeds retries or adaptivity.
const TOOL_CALL_REJECTION_CLASSES: &[ToolCallRejectionClass] = &[
    ToolCallRejectionClass {
        phrases: &["invalid function name", "invalid tool name"],
        clause: "the request replayed a tool call whose name the provider rejects",
        tag: "name",
    },
    ToolCallRejectionClass {
        phrases: &["tool_call_id", "tool call id", "insufficient tool messages"],
        clause: "a tool result and its call are not paired in the request",
        tag: "pairing",
    },
    ToolCallRejectionClass {
        phrases: &["number of function response parts"],
        clause: "a turn's tool responses do not match its tool calls",
        tag: "count",
    },
    ToolCallRejectionClass {
        phrases: &[
            "must match the name of the functioncall",
            "functionresponse name",
        ],
        clause: "a tool result is named after a different call than the one it answers",
        tag: "name_mismatch",
    },
    ToolCallRejectionClass {
        phrases: &["roles must alternate", "must be followed by tool messages"],
        clause: "the message order around a tool call is invalid",
        tag: "order",
    },
];

/// Classify a provider error detail as a known tool-call rejection.
///
/// Matching is a case-insensitive substring test (no regex) against a closed
/// phrase table, first match wins, so a detail that fits no family yields
/// `None` and the caller leaves it untouched. The returned class carries both
/// the clause to append and the tag to log, so a caller never has to classify
/// the same detail twice.
fn tool_call_rejection_class(detail: &str) -> Option<&'static ToolCallRejectionClass> {
    // Provider messages are short; one lowercase copy is cheaper than lowering
    // every phrase on every request. Only a detail that reaches this classifier
    // pays it, and the search below stays allocation-free.
    let lowered = detail.to_lowercase();
    TOOL_CALL_REJECTION_CLASSES
        .iter()
        .find(|class| class.phrases.iter().any(|phrase| lowered.contains(phrase)))
}

/// The result of classifying a provider detail: the detail to hand on, plus the
/// family that matched when *this* call added the clause.
///
/// Carrying both in one value is what lets
/// [`provider_error_to_inference`] stay a pure mapping: the annotation returns
/// the very class it matched, so the `ClientError` arm can log that family's
/// tag without re-classifying the detail and without the mapping itself
/// touching `tracing`.
struct ToolCallRejectionAnnotation {
    /// The detail to publish: the input, with the family's clause appended
    /// when this call determined one applies.
    detail: String,
    /// The family whose clause this call appended; `None` when nothing was
    /// added, which is the signal that there is no fresh rejection to log.
    family: Option<&'static ToolCallRejectionClass>,
}

/// Append the tool-call-rejection clause to a provider detail, when one applies.
///
/// The provider's own wording stays as the **prefix** so operators can keep
/// grepping for it; the clause only ever trail-appends, at most once, and a
/// detail that already carries it (a re-entry through the funnel) comes back
/// unchanged. A detail matching no known family is returned byte-identical.
///
/// This is a pure function on purpose: no logging, no state. The one production
/// caller ([`provider_error_to_inference`]) owns the log line, so the mapping
/// stays reusable and a rejected request is reported exactly once.
fn annotate_tool_call_rejection(detail: String) -> ToolCallRejectionAnnotation {
    let Some(class) = tool_call_rejection_class(&detail) else {
        return ToolCallRejectionAnnotation {
            detail,
            family: None,
        };
    };
    // A detail that already carries the clause was annotated on an earlier pass
    // through the funnel and its rejection was logged then. Returning it
    // unchanged and without a family keeps annotation idempotent *and* keeps one
    // rejected request to one log line.
    if detail.contains(class.clause) {
        return ToolCallRejectionAnnotation {
            detail,
            family: None,
        };
    }
    ToolCallRejectionAnnotation {
        detail: format!("{detail} — {}", class.clause),
        family: Some(class),
    }
}

/// Convert a `ProviderError` into the shared `InferenceError` type used
/// across the `ProviderClient` trait boundary.
pub(crate) fn provider_error_to_inference(e: ProviderError) -> InferenceError {
    match e {
        ProviderError::Unauthorized { status, detail } => {
            InferenceError::Unauthorized { status, detail }
        }
        ProviderError::RateLimited {
            status,
            retry_after_secs,
            detail,
        } => InferenceError::RateLimited {
            status,
            retry_after_secs,
            detail,
        },
        ProviderError::ServerError { status, detail } => {
            InferenceError::ServerError { status, detail }
        }
        ProviderError::ClientError { status, detail } => {
            let annotation = annotate_tool_call_rejection(detail);
            if let Some(class) = annotation.family {
                // The single production log site for a tool-call rejection. A
                // line carries the status and the family tag only — never the
                // provider body, which is request-adjacent content.
                tracing::warn!(
                    status,
                    family = class.tag,
                    "provider rejected a request over a tool call"
                );
            }
            InferenceError::ClientError {
                status,
                detail: annotation.detail,
            }
        }
        ProviderError::EmptyResponse => InferenceError::EmptyResponse,
        ProviderError::NotReady { detail } => InferenceError::NotReady { detail },
        ProviderError::ContentFiltered { detail } => InferenceError::ContentFiltered { detail },
        ProviderError::ContextWindowExceeded { detail } => {
            InferenceError::ContextWindowExceeded { detail }
        }
        ProviderError::Cancelled => InferenceError::Cancelled,
        ProviderError::DeadlineExceeded => InferenceError::DeadlineExceeded,
        ProviderError::TruncatedToolCall { discarded, finish } => {
            InferenceError::TruncatedToolCall { discarded, finish }
        }
        ProviderError::UnidentifiedToolCalls { count } => {
            InferenceError::UnidentifiedToolCalls { count }
        }
        ProviderError::Io(e) => InferenceError::Io(e),
    }
}

/// Build a ureq agent with connect, idle-read, and total-deadline timeouts.
///
/// Three timeouts are applied:
///
/// - `connect_timeout_secs` bounds each individual connection attempt.
/// - `idle_timeout_secs` is a genuine *no-progress* timeout: the socket read
///   timeout is capped at it (via the connector's `idle_timeout`), and because
///   a socket read timeout resets on every received byte, it fires only when
///   the provider sends nothing for that long.  It never aborts a steadily
///   streaming response, however long.  A value of `0` disables it.
///
///   It deliberately does NOT use ureq's `timeout_recv_body`: that is a
///   *whole-body total* (its own docs say "the budget is not restarted for
///   each read"), so mapping this idle bound to it would abort any stream
///   longer than the bound even while bytes flow.
/// - `total_timeout_secs` is a hard wall-clock deadline for a single HTTP
///   attempt, from DNS lookup through the last byte of the body read.  ureq's
///   `timeout_global` is the only timeout that fires even when keep-alive data
///   trickles in, so it is the backstop that prevents a stream from hanging
///   the worker forever (it also bounds the non-streaming request/response
///   paths).  A value of `0` means no limit.  It covers one attempt: each
///   retry restarts the deadline, so retries plus their backoff can exceed
///   this value in aggregate.
pub(crate) fn build_agent(
    registry: &SocketRegistry,
    connect_timeout_secs: u64,
    idle_timeout_secs: u64,
    total_timeout_secs: u64,
    user_agent: Option<&str>,
) -> ureq::Agent {
    let mut cfg = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(connect_timeout_secs)))
        // Left disabled on purpose: `timeout_recv_body` is a whole-body total,
        // not an idle timeout, so it would cut long streams short.  The idle
        // bound is enforced at the socket level instead (the connector caps
        // the per-read socket timeout, which resets on every byte).
        .timeout_recv_body(None)
        .timeout_global(if total_timeout_secs > 0 {
            Some(std::time::Duration::from_secs(total_timeout_secs))
        } else {
            None
        })
        .http_status_as_error(false);
    // Identify every inference request as choreographr, not ureq's default
    // "ureq/x.y.z": providers use the User-Agent for metrics and some
    // gateways treat unknown agents worse than named ones. The daemon
    // supplies its version; `None` (e.g. tests) keeps ureq's default.
    if let Some(ua) = user_agent {
        cfg = cfg.user_agent(ua);
    }

    // Connector chain mirroring ureq 3.5's `DefaultConnector` for OUR feature
    // set (rustls enabled via ureq's default features; `socks-proxy` NOT
    // enabled anywhere in the workspace, so `SocksConnector` was never part
    // of the pre-change default chain either — no proxy regression). The only
    // difference from the default chain is that the plain `TcpConnector`
    // stage is replaced by `RegisteringTcpConnector`, which dials identically
    // but additionally applies keepalive tuning and hands a duplicate fd to
    // the registry so a control thread can force-close hung connections.
    //
    // Stage order matches `DefaultConnector::default()`:
    //   1. `ConnectProxyConnector` — runs FIRST (before TCP, exactly like the
    //      default): when chained is empty and an HTTP CONNECT proxy is
    //      configured it dials the proxy itself via ureq's `run_connector`
    //      and tunnels; otherwise it declines (returns `None`) and the next
    //      stage dials directly. Passing it through unchanged keeps CONNECT
    //      proxy support identical to the default agent.
    //   2. `RegisteringTcpConnector` — the replaced TCP stage. When an
    //      earlier stage produced a transport (the CONNECT tunnel), it passes
    //      it through untouched and does NOT register the socket (documented
    //      in choreo-sockreg: ureq does not expose the proxy connector's fd).
    //   3. `RustlsConnector` — wraps in TLS for `https`, passes `http`
    //      through, using the same rustls config ureq's default chain uses.
    //
    // `RustlsConnector::default()` carries ureq's default `TlsConfig`, which
    // pins no crypto provider. ureq 3.6's default `rustls` feature enables
    // aws-lc-rs, and with no process-wide or configured provider ureq's rustls
    // config falls back to `rustls::crypto::aws_lc_rs::default_provider()`, whose
    // `DEFAULT_KX_GROUPS` offers `X25519MLKEM768` first — hybrid post-quantum
    // key exchange on every provider HTTPS connection. Do not set a `TlsConfig`
    // crypto provider or switch TLS providers here: pinning a provider (or
    // choosing `native-tls`) would drop the hybrid group.
    let connector = ()
        .chain(ConnectProxyConnector::default())
        .chain(RegisteringTcpConnector::new(
            registry.clone(),
            // Zero disables the idle cap; otherwise the socket read timeout
            // is capped here so a silent peer surfaces as a timeout.
            if idle_timeout_secs > 0 {
                Some(std::time::Duration::from_secs(idle_timeout_secs))
            } else {
                None
            },
        ))
        .chain(RustlsConnector::default());
    ureq::Agent::with_parts(cfg.build(), connector, DefaultResolver::default())
}

/// `x-opencode-client` value sent to the opencode.ai zen/go gateway: names
/// the calling client.
pub(crate) const OPENCODE_CLIENT_ID: &str = "choreographr";

/// Gateway routing headers for the opencode.ai zen/go providers.
///
/// The gateway picks one weighted upstream per request from the providers
/// that are *currently healthy* (it filters out disabled, over-budget,
/// rate-limited and underperforming-tps upstreams, then keeps only the top
/// priority tier) by hashing the **last 4 characters** of a sticky id: the
/// `x-opencode-session` header when present, else the workspace id, else the
/// caller IP. A sticky tracker then prefers the last provider that returned
/// 200 for that (model, session) pair while it stays healthy. Sending the
/// REAL per-session id spreads sessions
/// across buckets and lets the gateway's own health machinery route around
/// broken upstreams; a fixed constant would pin every choreographr session
/// to one bucket forever.
///
/// Only the known gateway slugs get headers (exact match, so an unrelated
/// `opencode-*` slug is never given routing behavior it wasn't configured
/// for); every other slug gets an empty list. Used by both the `OpenAI` client
/// path and the Anthropic Messages path — the gateway reads the header
/// before protocol dispatch, so both wire formats route identically.
///
/// [`is_opencode_gateway_slug`] is the single source of truth for the slug set:
/// this header gate and the gateway-specific retry policy (`crate::retry`) both
/// consult it, so the two can never drift.
pub(crate) fn opencode_gateway_headers(
    provider_slug: &str,
    session_id: &str,
    request_id: &str,
) -> Vec<(&'static str, String)> {
    if !is_opencode_gateway_slug(provider_slug) {
        return Vec::new();
    }
    vec![
        ("x-opencode-session", session_id.to_string()),
        ("x-opencode-request", request_id.to_string()),
        ("x-opencode-client", OPENCODE_CLIENT_ID.to_string()),
    ]
}

/// Whether `provider_slug` names the known opencode.ai zen/go gateway
/// (exact match only — a merely `opencode-*`-prefixed slug is never treated as a
/// gateway). The gateway is the one backend that validates message *content* on
/// only some routes, so this predicate also gates the transient-400 retry in
/// `crate::retry` (see `is_transient_gateway_400`): every other provider keeps
/// the status-only "a 4xx is a deterministic rejection" policy.
pub(crate) fn is_opencode_gateway_slug(provider_slug: &str) -> bool {
    matches!(
        provider_slug,
        "opencode" | "opencode-go" | "opencode-go-anthropic-compatible"
    )
}

/// Try to list models via the API; fall back to the static known list on any
/// error.  Used by provider implementations to gracefully degrade when the
/// models endpoint is unreachable or the API key lacks permission.
pub(crate) fn list_models_with_fallback<F, E>(
    fetch: F,
    static_list: &[&str],
    provider_name: &str,
) -> Vec<String>
where
    F: FnOnce() -> Result<Vec<String>, E>,
    E: std::fmt::Display,
{
    match fetch() {
        Ok(models) => {
            tracing::info!("{provider_name} models returned: {}", models.len());
            models
        }
        Err(e) => {
            tracing::warn!(
                "failed to list models from {provider_name} API, using static list: {e}"
            );
            static_list
                .iter()
                .map(std::string::ToString::to_string)
                .collect()
        }
    }
}

/// When a provider is configured for non-streaming mode, emit the result
/// through the streaming callback so the caller's event-driven path stays
/// uniform regardless of the streaming setting.
///
/// Consumes `result` and returns it back so the caller still owns the value
/// after emitting events.  Strings that must go to both the callback and the
/// returned result are still cloned (the event path gets the clone, the
/// returned result keeps the original).
pub(crate) fn emit_non_streaming_events(
    result: ChatTurnResult,
    on_event: &mut dyn FnMut(StreamEvent) -> io::Result<()>,
) -> io::Result<ChatTurnResult> {
    match result {
        ChatTurnResult::FinalText(final_text) => {
            if !final_text.content.is_empty() {
                on_event(StreamEvent::Answer(final_text.content.clone()))?;
            }
            if let Some(ref reasoning) = final_text.reasoning
                && !reasoning.is_empty()
            {
                on_event(StreamEvent::Reasoning(reasoning.clone()))?;
            }
            Ok(ChatTurnResult::FinalText(final_text))
        }
        ChatTurnResult::ToolUse(tool_use) => {
            if let Some(ref content) = tool_use.content
                && !content.is_empty()
            {
                on_event(StreamEvent::Answer(content.clone()))?;
            }
            if let Some(ref reasoning) = tool_use.reasoning
                && !reasoning.is_empty()
            {
                on_event(StreamEvent::Reasoning(reasoning.clone()))?;
            }
            Ok(ChatTurnResult::ToolUse(tool_use))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChatAssistantToolUse, ChatToolCall, FinalTextResult, FinishOutcome};

    /// Collect emitted events from a call to [`emit_non_streaming_events`].
    fn collect_events(result: ChatTurnResult) -> Vec<StreamEvent> {
        let e = std::cell::RefCell::new(Vec::new());
        let mut cb = |ev: StreamEvent| {
            e.borrow_mut().push(ev);
            Ok(())
        };
        emit_non_streaming_events(result, &mut cb).unwrap();
        e.into_inner()
    }

    // ── FinalText ──────────────────────────────────────────────────────────

    #[test]
    fn final_text_with_content_emits_answer() {
        let result = ChatTurnResult::FinalText(FinalTextResult {
            content: "hello".into(),
            finish: FinishOutcome::Stop,
            discarded_tool_calls: Vec::new(),
            reasoning: None,
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        assert_eq!(
            collect_events(result),
            vec![StreamEvent::Answer("hello".into())]
        );
    }

    #[test]
    fn final_text_with_content_and_reasoning_emits_both() {
        let result = ChatTurnResult::FinalText(FinalTextResult {
            content: "hello".into(),
            finish: FinishOutcome::Stop,
            discarded_tool_calls: Vec::new(),
            reasoning: Some("thinking...".into()),
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        assert_eq!(
            collect_events(result),
            vec![
                StreamEvent::Answer("hello".into()),
                StreamEvent::Reasoning("thinking...".into()),
            ]
        );
    }

    #[test]
    fn final_text_empty_content_emits_nothing() {
        let result = ChatTurnResult::FinalText(FinalTextResult {
            content: String::new(),
            finish: FinishOutcome::Stop,
            discarded_tool_calls: Vec::new(),
            reasoning: None,
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        assert_eq!(collect_events(result), [] as [StreamEvent; 0]);
    }

    #[test]
    fn final_text_empty_reasoning_is_skipped() {
        let result = ChatTurnResult::FinalText(FinalTextResult {
            content: "hi".into(),
            finish: FinishOutcome::Stop,
            discarded_tool_calls: Vec::new(),
            reasoning: Some(String::new()),
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        assert_eq!(
            collect_events(result),
            vec![StreamEvent::Answer("hi".into())]
        );
    }

    // ── ToolUse ───────────────────────────────────────────────────────────

    fn make_tool_use(content: Option<&str>, reasoning: Option<&str>) -> ChatTurnResult {
        ChatTurnResult::ToolUse(ChatAssistantToolUse {
            content: content.map(String::from),
            tool_calls: vec![],
            // These fixtures exercise stream-event emission, not the discard path.
            discarded_tool_calls: Vec::new(),
            finish: FinishOutcome::Stop,
            reasoning: reasoning.map(String::from),
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        })
    }

    #[test]
    fn tool_use_with_content_emits_answer() {
        let result = make_tool_use(Some("tool text"), None);
        assert_eq!(
            collect_events(result),
            vec![StreamEvent::Answer("tool text".into())]
        );
    }

    #[test]
    fn tool_use_with_content_and_reasoning_emits_both() {
        let result = make_tool_use(Some("tool text"), Some("tool reasoning"));
        assert_eq!(
            collect_events(result),
            vec![
                StreamEvent::Answer("tool text".into()),
                StreamEvent::Reasoning("tool reasoning".into()),
            ]
        );
    }

    #[test]
    fn tool_use_empty_content_emits_reasoning_only() {
        let result = make_tool_use(None, Some("reasoning"));
        assert_eq!(
            collect_events(result),
            vec![StreamEvent::Reasoning("reasoning".into())]
        );
    }

    #[test]
    fn tool_use_empty_content_empty_reasoning_emits_nothing() {
        let result = make_tool_use(None, None);
        assert_eq!(collect_events(result), [] as [StreamEvent; 0]);
    }

    #[test]
    fn tool_use_empty_reasoning_is_skipped() {
        let result = make_tool_use(Some("text"), Some(String::new()).as_deref());
        assert_eq!(
            collect_events(result),
            vec![StreamEvent::Answer("text".into())]
        );
    }

    // ── Provider error mapping: tool-call rejections ───────────────────────

    /// Every phrase in the table, embedded in a sentence, must classify to its
    /// own family — both as-is and upper-cased.
    #[test]
    fn every_rejection_phrase_classifies_to_its_clause() {
        for class in TOOL_CALL_REJECTION_CLASSES {
            for phrase in class.phrases {
                let detail =
                    format!("Upstream request failed: [invalid_request_error] {phrase} here");
                assert_eq!(
                    tool_call_rejection_class(&detail).map(|c| (c.tag, c.clause)),
                    Some((class.tag, class.clause)),
                    "phrase {phrase:?} must classify to its own family"
                );
                let shouted = detail.to_uppercase();
                assert_eq!(
                    tool_call_rejection_class(&shouted).map(|c| c.tag),
                    Some(class.tag),
                    "phrase {phrase:?} must classify case-insensitively"
                );
            }
        }
    }

    /// Every family's tag is a distinct, non-empty label: two families sharing a
    /// tag would make the log line unable to say which defect was objected to.
    #[test]
    fn rejection_family_tags_are_distinct_and_non_empty() {
        for (i, class) in TOOL_CALL_REJECTION_CLASSES.iter().enumerate() {
            assert!(!class.tag.is_empty(), "family {} tag is empty", class.tag);
            for other in &TOOL_CALL_REJECTION_CLASSES[i + 1..] {
                assert_ne!(
                    class.tag, other.tag,
                    "families sharing tag {:?} are indistinguishable in the log",
                    class.tag
                );
            }
        }
    }

    #[test]
    fn rejection_clauses_are_distinct_and_ordered() {
        // Overlapping wordings resolve to the first family, never to two
        // clauses: a detail carrying two families' phrases gets exactly one.
        let detail = "invalid function name; tool call id mismatch";
        assert_eq!(
            tool_call_rejection_class(detail).map(|c| c.tag),
            Some("name")
        );
    }

    #[test]
    fn client_error_rejection_keeps_provider_wording_as_prefix() {
        let original = "Upstream request failed: [invalid_request_error] invalid function name";
        let mapped = provider_error_to_inference(ProviderError::ClientError {
            status: 400,
            detail: original.to_string(),
        });
        let InferenceError::ClientError { status, detail } = mapped else {
            panic!("expected ClientError, got {mapped:?}");
        };
        assert_eq!(status, 400);
        assert!(
            detail.starts_with(original),
            "provider wording must stay the prefix, got {detail:?}"
        );
        assert!(
            detail.ends_with("the request replayed a tool call whose name the provider rejects"),
            "the clause must trail-append, got {detail:?}"
        );
    }

    #[test]
    fn unrelated_client_error_is_byte_identical() {
        let original = "model does not exist";
        assert!(tool_call_rejection_class(original).is_none());
        let mapped = provider_error_to_inference(ProviderError::ClientError {
            status: 400,
            detail: original.to_string(),
        });
        let InferenceError::ClientError { detail, .. } = mapped else {
            panic!("expected ClientError, got {mapped:?}");
        };
        assert_eq!(detail, original);
    }

    #[test]
    fn rejection_wordings_outside_the_client_error_arm_are_untouched() {
        // Only a rejected request (the `ClientError` arm) is annotated; the same
        // words in a 5xx detail must come through verbatim.
        let original = "upstream died: invalid tool name";
        let mapped = provider_error_to_inference(ProviderError::ServerError {
            status: 500,
            detail: original.to_string(),
        });
        let InferenceError::ServerError { status, detail } = mapped else {
            panic!("expected ServerError, got {mapped:?}");
        };
        assert_eq!(status, 500);
        assert_eq!(detail, original);
    }

    #[test]
    fn already_annotated_detail_is_not_annotated_twice() {
        let clause = "a tool result and its call are not paired in the request";
        let once = provider_error_to_inference(ProviderError::ClientError {
            status: 400,
            detail: "invalid tool call id".to_string(),
        });
        let InferenceError::ClientError { detail: once, .. } = once else {
            panic!("expected ClientError");
        };
        assert!(once.contains(clause));
        // Re-entering the funnel with the annotated detail must be a no-op —
        // and must report no family, so a request that already logged its
        // rejection is not logged again.
        let twice = annotate_tool_call_rejection(once.clone());
        assert_eq!(twice.detail, once);
        assert!(twice.family.is_none());
    }

    /// The mapping is a pure conversion: it can run with no subscriber
    /// installed (a stray `tracing` call inside it would be a side effect the
    /// mapping is not allowed to have), it produces identical bytes on every
    /// call, and feeding its own output back through it is a fixed point.
    #[test]
    fn provider_error_mapping_is_a_pure_fixed_point() {
        let original = "Upstream request failed: [invalid_request_error] invalid function name";
        let map = || {
            let mapped = provider_error_to_inference(ProviderError::ClientError {
                status: 400,
                detail: original.to_string(),
            });
            let InferenceError::ClientError { detail, .. } = mapped else {
                panic!("expected ClientError, got {mapped:?}");
            };
            detail
        };
        let once = map();
        assert_eq!(map(), once, "the mapping must not accumulate state");

        let remapped = provider_error_to_inference(ProviderError::ClientError {
            status: 400,
            detail: once.clone(),
        });
        let InferenceError::ClientError { detail: twice, .. } = remapped else {
            panic!("expected ClientError");
        };
        assert_eq!(twice, once, "an already-annotated detail must pass through");
    }

    // ── Callback error propagation ────────────────────────────────────────

    #[test]
    fn callback_error_propagates_final_text() {
        let result = ChatTurnResult::FinalText(FinalTextResult {
            content: "boom".into(),
            finish: FinishOutcome::Stop,
            discarded_tool_calls: Vec::new(),
            reasoning: None,
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        let mut cb = |_: StreamEvent| Err(io::Error::other("oops"));
        let err = emit_non_streaming_events(result, &mut cb).unwrap_err();
        assert_eq!(err.to_string(), "oops");
    }

    #[test]
    fn callback_error_propagates_tool_use() {
        let result = ChatTurnResult::ToolUse(ChatAssistantToolUse {
            content: Some("text".into()),
            tool_calls: vec![ChatToolCall {
                id: "c1".into(),
                name: "tool".into(),
                arguments_json: "{}".into(),
                caller: None,
            }],
            // These fixtures exercise stream-event emission, not the discard path.
            discarded_tool_calls: Vec::new(),
            finish: FinishOutcome::Stop,
            reasoning: None,
            usage: None,
            response_id: None,
            reasoning_artifact: None,
        });
        let mut cb = |_: StreamEvent| Err(io::Error::other("oops"));
        let err = emit_non_streaming_events(result, &mut cb).unwrap_err();
        assert_eq!(err.to_string(), "oops");
    }

    /// A built agent must stay on ureq's default rustls provider path: the
    /// `Rustls` provider with no pinned `CryptoProvider` means ureq falls back
    /// to `aws_lc_rs::default_provider()`, whose `DEFAULT_KX_GROUPS` offers
    /// `X25519MLKEM768` (hybrid post-quantum key exchange). Pinning a provider
    /// in [`build_agent`] would silently drop that group from every HTTPS
    /// connection, so this pins the invariant.
    #[test]
    fn build_agent_keeps_default_rustls_provider_for_hybrid_pqc() {
        let agent = build_agent(&SocketRegistry::new(), 1, 1, 0, None);
        let tls = agent.config().tls_config();
        assert_eq!(tls.provider(), ureq::tls::TlsProvider::Rustls);
        assert!(
            tls.unversioned_rustls_crypto_provider().is_none(),
            "no pinned rustls crypto provider: the aws-lc-rs default offers X25519MLKEM768"
        );
    }

    #[test]
    fn opencode_gateway_headers_carry_real_session_identity() {
        // The gateway hashes the last 4 chars of the sticky id and keys its
        // sticky provider tracker on it — the values must be the turn's real
        // ids, never a fixed constant.
        for slug in [
            "opencode",
            "opencode-go",
            "opencode-go-anthropic-compatible",
        ] {
            let headers = opencode_gateway_headers(slug, "18446744073709551615", "7");
            assert_eq!(
                headers,
                vec![
                    ("x-opencode-session", "18446744073709551615".to_string()),
                    ("x-opencode-request", "7".to_string()),
                    ("x-opencode-client", OPENCODE_CLIENT_ID.to_string()),
                ],
                "slug {slug} must send the full gateway header set"
            );
        }
    }

    #[test]
    fn opencode_gateway_headers_exact_slug_allowlist() {
        // Prefix matches (e.g. a hypothetical `opencode-mirror`) and slugs
        // merely *containing* "opencode" must not get gateway headers — an
        // unknown opencode-* slug is not known to be a gateway and must not be
        // given routing behavior it wasn't configured for.
        for slug in [
            "opencode-future-tier",
            "not-opencode-gateway",
            "my-opencode-proxy",
            "openai",
            "deepseek",
            "anthropic",
        ] {
            assert!(
                opencode_gateway_headers(slug, "1", "1").is_empty(),
                "slug {slug} must not send opencode headers"
            );
        }
    }
}
