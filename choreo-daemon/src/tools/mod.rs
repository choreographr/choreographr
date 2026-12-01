//! The daemon's tool system: the typed [`Tool`] trait, its type-erased
//! [`ToolDyn`] counterpart, and the [`ToolRegistry`] that owns and dispatches
//! every tool.
//!
//! A tool is a typed, synchronous request handler. It declares its argument and
//! return types (both `serde`- and `schemars`-compatible, so the JSON schemas
//! are auto-derived), runs on a dedicated per-call thread, and may stream
//! incremental output over a channel. Tools are `Send + Sync`, are registered
//! once, and are shared across every session — so a tool must keep no
//! per-invocation state (see [`Tool::extract_image`]).
//!
//! The registry organizes tools into [`ToolGroup`]s the model discovers and
//! activates with `load_tools`/`unload_tools`; a [`ToolPolicy`] decides at
//! registration time which groups exist at all.

use choreo_ai_protocols::ChatToolCall;
pub(crate) use choreo_ai_protocols::openai::AllowedCaller;
use choreo_ai_protocols::openai::ChatToolDefinition;
use choreo_keystore::ServiceCredential;
use choreo_proto::ImageReference;
use crossbeam_channel;
use humfmt::{BytesOptions, bytes_with};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::tools::ios_bridge::IosToolBridge;
use std::sync::OnceLock;

/// Helper: encode Result<Result<R, E>, `ToolError`> as postcard bytes.
/// Used by `execute_postcard` to produce a single byte buffer containing
/// all possible outcomes for the VM guest:
///
///   Ok(Ok(ret))  → tool succeeded, `ret: R`
///   Ok(Err(e))   → tool failed, `e: E` (structured)
///   Err(e)       → infrastructure failure, `e: ToolError`
pub(crate) fn encode_outer<R: Serialize, E: Serialize>(
    result: &Result<Result<R, E>, ToolError>,
) -> Vec<u8> {
    postcard::to_allocvec(&result).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "failed to postcard-encode tool result");
        Vec::new()
    })
}

/// Simplified tool-definition macro.
///
/// Two forms. The plain form covers the common case (`Return = String`, no
/// credentials, no context):
///
/// ```text
/// define_tool!(ReadFile, "read_file", "…", ReadFileArgs, execute_read_file_tool,
///              "core", describe_read_file_invocation);
/// ```
///
/// The **`ctx` form** passes the call's
/// [`ToolContext`](context::ToolContext) to the exec function as a third
/// argument, for a tool that has to read its own budget or cancel signal — so it
/// can bound and stop a child it spawns:
///
/// ```text
/// define_tool!(ctx RunLongBuild, "run_long_build", "…", RunLongBuildArgs,
///              execute_run_long_build, "core", describe_run_long_build_invocation);
/// ```
///
/// Both forms generate the same `impl Tool` from one body (the internal `@impl`
/// arm); they differ only in the bridge that arm hands `execute` —
/// `tools::tool_call::with_ctx` for the ctx form, `without_ctx` for the plain
/// one — so a change to the generated impl is written once, and a form wired to
/// the wrong bridge does not compile, because the bridge's `fn` pointer type
/// demands the exec function's own arity. No built-in tool opts into the ctx form
/// yet; every tool these two forms fit is a plain one.
///
/// For tools that need a `ToolContext` plus something the forms do not wire —
/// custom `output_schema`, `allowed_callers`, non-`String` returns,
/// `use_credentials`, or a budget declared to the dispatcher — write `impl Tool`
/// manually.
macro_rules! define_tool {
    // The ctx form is listed first: the marker token can only be `ctx`, so the
    // plain arm's `$struct:ident` can never swallow it (the comma after the
    // struct name is what tells the two apart).
    (ctx $struct:ident, $name:literal, $desc:literal, $args_ty:ty,
     $exec_fn:path, $group:literal, $invoke_fn:path) => {
        define_tool!(@impl $struct, $name, $desc, $args_ty, $exec_fn, $group, $invoke_fn,
                     $crate::tools::tool_call::with_ctx);
    };
    ($struct:ident, $name:literal, $desc:literal, $args_ty:ty,
     $exec_fn:path, $group:literal, $invoke_fn:path) => {
        define_tool!(@impl $struct, $name, $desc, $args_ty, $exec_fn, $group, $invoke_fn,
                     $crate::tools::tool_call::without_ctx);
    };
    // The one `impl Tool` both forms generate. `$bridge` is the whole of the
    // difference: it receives the exec fn as a value and decides whether the
    // call's context reaches it.
    (@impl $struct:ident, $name:literal, $desc:literal, $args_ty:ty,
     $exec_fn:path, $group:literal, $invoke_fn:path, $bridge:path) => {
        impl $crate::tools::Tool for $struct {
            type Args = $args_ty;
            type Return = String;
            type Error = $crate::tools::ToolExecError;
            fn name(&self) -> &'static str {
                $name
            }
            fn group(&self) -> &'static str {
                $group
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn execute(
                &self,
                args: Self::Args,
                _x_credentials: Option<&$crate::tools::ServiceCredential>,
                working_dir: Option<&std::path::Path>,
                ctx: Option<&$crate::tools::context::ToolContext>,
            ) -> Result<Self::Return, Self::Error> {
                // The bridge forwards `args` and `working_dir` for both forms and
                // adds the context only for the ctx form; the trait's error type
                // is applied here, once, to whichever error the exec fn returns.
                $bridge(&args, working_dir, ctx, $exec_fn).map_err(Into::into)
            }
            fn return_string(ret: &Self::Return) -> String {
                ret.clone()
            }
            fn describe_invocation(&self, args: &Self::Args) -> String {
                $invoke_fn(args)
            }
        }
    };
}

pub(crate) mod admin;
mod error;
pub(crate) mod load_tools;
pub(crate) mod set_session_title;
pub(crate) mod set_working_dir;
pub(crate) mod unload_tools;
pub use error::ToolError;
pub use error::ToolExecError;
pub(crate) use error::{tool_err, tool_ok};

// The forwarding bridge `define_tool!`'s two forms expand to (see the module
// docs for why it is a submodule rather than a block beside the macro).
pub(crate) mod tool_call;

// The sanitization suite, streaming read helpers, and JSON-Schema sanitizers
// were split out of this module to keep it manageable. They are re-exported
// here so every existing `crate::tools::X` reference keeps resolving unchanged.
mod sanitize;
pub(crate) use sanitize::*;
mod schema;
pub(crate) use schema::*;
mod text_stream;
pub(crate) use text_stream::*;

#[cfg(feature = "blockchain")]
impl From<choreo_blockchain::BlockchainError> for ToolExecError {
    fn from(e: choreo_blockchain::BlockchainError) -> Self {
        ToolExecError(e.to_string())
    }
}

// Behind the `content` feature (off by default): every `?` on a `choreo_content`
// op in the `content` module maps its error into a [`ToolExecError`] without a
// per-site `.map_err`.
#[cfg(feature = "content")]
impl From<choreo_content::ContentError> for ToolExecError {
    fn from(e: choreo_content::ContentError) -> Self {
        ToolExecError(e.to_string())
    }
}

/// Capacity of the bounded channel between a tool's execution thread and its
/// forwarding thread (`requests.rs`'s `spawn_tool_execution`), and between a
/// `run_series` sub-tool and its relay thread (`series.rs`).
///
/// Bounding the channel applies backpressure: a tool that streams output
/// faster than the forwarder can broadcast to subscribers blocks on `send`
/// instead of buffering an unbounded number of chunks in memory. The
/// forwarder drains continuously and the session command channel it forwards
/// into is unbounded (an unbounded `send` never blocks), so this cannot
/// deadlock; on kill the forwarder exits and drops the receiver, failing any
/// blocked `send`. Matches the SSE reader's bounded-channel design
/// (`SSE_CHANNEL_CAPACITY` in choreo-ai-protocols).
pub(crate) const STREAMING_CHANNEL_CAPACITY: usize = 64;

/// The generic budget for a tool with no reason to run longer: the guard that
/// eventually stops a hanging tool instead of pinning its worker forever.
///
/// Like every tool budget it is a ceiling for the whole CALL, not one allowance
/// per child.
///
/// It is [`Tool::budget`]'s default, so a tool that declares nothing runs under
/// it, and it is also what the dispatcher answers for a call it cannot attribute
/// to a registered tool's declaration — a project MCP server's tool (which is
/// never the daemon's to budget) or a name nothing can run.
pub(crate) const DEFAULT_TOOL_BUDGET: Duration = Duration::from_secs(60);

/// What one name resolves to when the dispatcher asks a registry how long its call
/// may run.
///
/// Three cases, and all three are answers the dispatcher acts on: a name nothing
/// registered (the call will be refused before it is dispatched), a registered tool
/// that runs unbounded (a sub-session's own agent loop), and a registered tool under
/// a wall-clock ceiling. An `Option<Duration>` would collapse the first two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolBudget {
    /// No tool of that name is registered.
    Unregistered,
    /// Registered, and runs without a wall-clock ceiling.
    Unbounded,
    /// Registered, and may run for this long (the generic guard unless the tool
    /// declares otherwise).
    Budgeted(Duration),
}

/// Default wall-clock budget for a shell-group tool that requests no `timeout`,
/// in milliseconds.
///
/// The model-facing `timeout` argument (milliseconds) overrides it. Both halves
/// of a shell call read it from `shell_util::shell_budget`: the tool's
/// [`Tool::budget`] declares it to the dispatcher, and `shell_util::shell_run`
/// arms the command's own watchdog from the same number, so the inner kill and
/// the outer deadline cannot disagree about how long a command may run.
pub(crate) const SHELL_DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Tool arguments for tools that take no parameters.
///
/// Accepts both `null` and `{}` from JSON (`serde_json` deserializes `()` only
/// from `null`, but OpenAI-style tool schemas advertise `{"type": "object",
/// "properties": {}}`, leading the model to send `{}`). This wrapper accepts
/// both forms so the schema and the actual deserialization agree.
#[derive(Debug, Clone, Serialize)]
pub struct EmptyArgs {}

impl JsonSchema for EmptyArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("EmptyArgs")
    }

    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }
}

impl<'de> Deserialize<'de> for EmptyArgs {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Null => Ok(EmptyArgs {}),
            serde_json::Value::Object(m) if m.is_empty() => Ok(EmptyArgs {}),
            other => Err(D::Error::custom(format!(
                "expected null or empty object, got {other}"
            ))),
        }
    }
}

/// The per-call cancel signal: the wakeup a running tool's wait selects on,
/// alongside the cooperative `ToolContext.cancelled` flag.
pub mod cancel;
/// The one way a tool spawns a subprocess: child hardening, the platform
/// process-tree kill switches, bounded pipe drains, and the wait over
/// done/cancel/deadline (`run_child`).
pub mod child;
/// The session-level [`ToolContext`](context::ToolContext) and configuration
/// threaded through tool execution.
pub mod context;
// Choreographr Coordination Platform tools (blockchain content registry + IPFS
// + indexer) — behind the `content` feature (off by default). The
// implementations live in the `choreo-content` crate; these are thin `Tool`
// wrappers over its synchronous `execute_*` entry points.
#[cfg(feature = "content")]
pub(crate) mod content;
pub(crate) mod db;
pub(crate) mod exec;
// Blockchain tools (EVM + Substrate/Polkadot) — behind the `blockchain`
// feature (off by default). The implementations live in the `choreo-blockchain`
// crate (which owns the tokio sidecar runtime); these modules are thin `Tool`
// wrappers over its synchronous `execute_*` entry points.
#[cfg(feature = "blockchain")]
pub(crate) mod evm;
pub(crate) mod file_locks;
pub(crate) mod find;
pub(crate) mod fish;
pub(crate) mod fs;
pub(crate) mod git;
pub(crate) mod glob_util;
pub(crate) mod grep;
// iOS-native-tool bridge (clipboard_write/clipboard_read/open_url/notify →
// UIKit via a C-ABI bridge to the Swift host, ios/IosToolHost.swift).
// Compiled UNCONDITIONALLY on every target — the `powershell` precedent:
// modules compile everywhere, only tool REGISTRATION is platform-gated
// (see `register_platform_tools`; the bridge's presence is the gate). The
// concrete Swift-side impl lives in choreo-gui behind
// #[cfg(target_os = "ios")].
pub mod http;
/// The `display_image` tool plus the shared image preparation pipeline
/// (`prepare_image_from_bytes`).
pub mod image;
/// Shared spine of the `generate_image`/`edit_image` tools (provider
/// resolution, model pick, and the decode/prepare/return tail).
pub mod image_common;
pub mod image_edit;
pub mod image_gen;
pub mod ios;
pub mod ios_bridge;
pub(crate) mod nu;
#[cfg(feature = "blockchain")]
pub(crate) mod subxt;
// Native PDF tools (pdf_classify / pdf_to_markdown). Behind the `pdf`
// feature (on by default): the pdf-inspector dependency builds a C dylib
// its build script links for the Apple target, which the iOS GUI build's
// Linux compile-validation shim cannot do — the iOS embedded daemon opts out
// via `default-features = false`. See choreo-daemon/Cargo.toml.
#[cfg(feature = "pdf")]
pub(crate) mod pdf;
// The tool is only REGISTERED on Windows (see `new_for_policy`), so on other
// platforms everything here is construction-dead; keep the module compiled
// (its unit tests run on any dev box) but silence the dead-code analysis
// there.
#[cfg_attr(not(target_os = "windows"), expect(dead_code))]
pub(crate) mod powershell;
pub(crate) mod random;
pub(crate) mod read_file;
pub(crate) mod read_image;
pub(crate) mod retrieve_webpage;
/// One run control for every tool child: the call's budget, its cancel signal,
/// and the one vocabulary a stopped step is reported in ([`run::RunControl`]).
pub(crate) mod run;
pub(crate) mod series;
pub(crate) mod session_inspect;
pub(crate) mod sh;
// Startup POSIX-shell resolution for the `sh` tool (tier-major, cached).
pub(crate) mod shell_resolver;
/// The shell tools' own half of execution: shell records (framing, formatting,
/// byte budgeting) and their thin wrappers over [`child::run_child`].
pub mod shell_util;
pub mod subsession;
pub(crate) mod time;
pub(crate) mod vm;
pub(crate) mod x;

/// How a tool's return value is rendered into [`ToolOutput::content`]: `Text`
/// for the human/LLM-facing path (via [`Tool::return_string`]) and `Json` for
/// Programmatic Tool Calling (the return serialized with `serde_json`).
#[derive(Debug, Clone, Copy)]
pub enum ToolOutputFormat {
    /// Human-readable rendering, produced by [`Tool::return_string`].
    Text,
    /// JSON encoding of the typed return, for Programmatic Tool Calling.
    Json,
}

/// The framework-level outcome of one tool invocation: the content handed back
/// to the model, whether it is an error, the description of what the tool did,
/// and any structured or vision side data.
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    /// The result text (or error message) delivered to the model. For a `Text`
    /// tool this is [`Tool::return_string`]'s output; for a `Json` tool it is
    /// the serialized return value.
    pub content: String,
    /// Whether this outcome is a failure — set from the tool's `Err` path, a
    /// timeout, or a panic in the tool thread.
    pub is_error: bool,
    /// The human-readable sentence produced by [`Tool::describe_invocation`]
    /// before execution, rendered as the tool result's header. Empty when no
    /// description could be produced.
    pub invocation_description: String,
    /// A vision image reference this tool produced (e.g. `read_image`), fed
    /// back to a vision-capable model on the next request. Carried as a
    /// reference, not bytes — see [`Tool::extract_image_ref`].
    pub image_ref: Option<ImageReference>,
    /// The tool's structured return value, captured after a successful
    /// execution (`serde_json::to_value(ret)`). `None` for error/timeout
    /// outputs and for returns that fail to serialize.  The request worker
    /// reads this to mirror session-config mutations (e.g. the canonical
    /// path from `set_working_dir`) onto its config copy without
    /// re-executing or re-resolving the tool's logic.
    pub result_json: Option<serde_json::Value>,
}

/// A decoded, validated image ready for the client pipeline: its bytes, MIME
/// type, probed dimensions, and optional alt text.
///
/// Produced by the shared `prepare_image_from_bytes` pipeline (`display_image`,
/// `generate_image`, and `retrieve_webpage` screenshots) and carried on the
/// tool's typed return value, so no shared state is involved.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    pub(crate) mime_type: String,
    pub(crate) data: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alt: Option<String>,
}

impl PreparedImage {
    /// Public read accessors: integration tests (tests/ are a separate
    /// crate) and clients inspecting a [`ToolOutput`]'s image cannot see the
    /// `pub(crate)` fields, but must be able to assert on the prepared bytes.
    /// Read-only on purpose — construction stays crate-internal so the
    /// prepare pipeline (`prepare_image_from_bytes`) remains the only entry.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }
    /// The encoded image bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// The image's `(width, height)` in pixels, probed from the encoded bytes.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    /// The caller-supplied alt text, when present and non-empty.
    #[must_use]
    pub fn alt_text(&self) -> Option<&str> {
        self.alt.as_deref()
    }
}

/// A named bucket of tools the model can activate or deactivate as a unit via
/// `load_tools`/`unload_tools`.
#[derive(Debug, Clone)]
pub struct ToolGroup {
    /// The group's identifier (e.g. `"core"`, `"shell"`): a tool's `group()`
    /// value and the name used in the load/unload schema enum.
    pub name: String,
    /// The model-facing description shown in the system prompt's group listing.
    pub description: String,
}

/// Typed tool trait. Each tool declares its Args, Return, and Error types.
/// Args and Return must be serde-compatible (JSON path uses `serde_json`, binary path uses postcard).
/// Error must implement `std::error::Error` and be serializable (for the structured-error postcard path).
pub trait Tool: Send + Sync {
    /// Argument type — must be deserializable from both JSON and postcard.
    type Args: DeserializeOwned + JsonSchema + 'static;
    /// Return type — must be serializable to both JSON and postcard.
    type Return: Serialize + JsonSchema + 'static;
    /// Error type — each tool defines its own. Simple tools use `ToolExecError`;
    /// tools whose structured errors are consumed by VM guests define a `thiserror` enum.
    type Error: std::error::Error + Send + Sync + Serialize + DeserializeOwned + 'static;

    /// The tool's unique name — the key it is registered and dispatched under
    /// (the model-visible function name in the API `tools` array).
    fn name(&self) -> &'static str;
    /// The tool group that gates the tool's availability (which `load_tools`
    /// activation enables it). Defaults to `"core"`.
    fn group(&self) -> &'static str {
        "core"
    }
    /// The model-facing description. Returns `&str` (not `&'static str`) so a
    /// tool can carry a runtime-built description — the `sh` tool names the
    /// POSIX shell resolved at startup, which is not a compile-time constant.
    /// The `define_tool!` macro and every manual `&'static str` impl still
    /// satisfy this (a `&'static str` literal coerces to `&str`).
    fn description(&self) -> &str;

    /// Auto-derived JSON Schema for the tool's input arguments.
    fn schema(&self) -> serde_json::Value {
        sanitize_params_schema(
            serde_json::to_value(schemars::schema_for!(Self::Args)).unwrap_or_default(),
        )
    }

    /// JSON Schema for the tool's return value (for Programmatic Tool Calling).
    /// The default auto-derives the schema from the return type. Override this
    /// for tools with custom deserialization that schemars cannot represent.
    fn output_schema(&self) -> Option<serde_json::Value> {
        Some(sanitize_output_schema(
            serde_json::to_value(schemars::schema_for!(Self::Return)).unwrap_or_default(),
        ))
    }

    /// Controls which callers can invoke this tool.
    /// - `[AllowedCaller::Direct]` — model can call directly
    /// - `[AllowedCaller::Direct, AllowedCaller::Programmatic]` — model or JS program (default)
    ///
    ///   Return the list of allowed caller types.
    fn allowed_callers(&self) -> Vec<AllowedCaller> {
        vec![AllowedCaller::Direct, AllowedCaller::Programmatic]
    }

    /// How long ONE call to this tool may run, or `None` when it runs unbounded.
    ///
    /// The dispatcher reads this **before** dispatch (`resolve_tool_budget` is its
    /// only reader), so this number and the budget the tool itself arms its children
    /// from are the same number: the outer wait's deadline is this plus the
    /// dispatcher's `TOOL_TIMEOUT_GRACE` and nothing else.
    /// `args_json` is the call's raw arguments, for a tool whose budget the model
    /// can request (the shell group's `timeout`, in milliseconds).
    ///
    /// The default is the generic `DEFAULT_TOOL_BUDGET`, the guard that eventually
    /// stops a hanging tool instead of pinning its worker forever.
    ///
    /// A tool declares its own budget only when the generic guard is wrong for it —
    /// a call whose length is the model's to choose, a provider round-trip that is
    /// slow by contract, or a child process that reaches the network. A sub-session
    /// declares `None`: its own agent loop may need many turns across many LLM
    /// calls, so no wall-clock ceiling is honest.
    fn budget(&self, _args_json: &str) -> Option<Duration> {
        Some(DEFAULT_TOOL_BUDGET)
    }

    /// Describe the invocation in human-readable form for logging/presentation.
    fn describe_invocation(&self, args: &Self::Args) -> String;

    /// Execute the tool with typed arguments.
    ///
    /// # Errors
    ///
    /// Returns Err with the tool's own error type on invalid arguments,
    /// I/O failures, or any tool-specific failure condition.
    fn execute(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
    ) -> Result<Self::Return, Self::Error>;

    /// Execute with streaming output.
    ///
    /// The default implementation calls `execute()` and returns the result.
    /// Tools that produce incremental output (shell commands, VM execution)
    /// override this and send intermediate chunks through `output_tx`.
    ///
    /// # Errors
    ///
    /// Returns Err with the tool's own error type under the same conditions
    /// as [`Tool::execute`].
    fn execute_streaming(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        _output_tx: crossbeam_channel::Sender<Vec<u8>>,
        ctx: Option<&context::ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        // Non-streaming tools deliver their result via TurnAppended —
        // no ToolResultChunk traffic needed.
        tracing::trace!("non-streaming tool called via execute_streaming, delegating to execute");
        self.execute(args, x_credentials, working_dir, ctx)
    }

    /// Optional: extract a [`PreparedImage`] from the return value.
    ///
    /// Image-producing tools carry their image directly in their `Return`
    /// value (read from `ret`), with **no shared-state parking** — the tool is
    /// registered once and shared across sessions, so an image parked in a
    /// `Mutex` slot on `execute` could be overwritten by a concurrent session's
    /// invocation before this hook (called with the current invocation's `ret`)
    /// reads it back. Each image-bearing tool's `Return` struct holds its
    /// `PreparedImage` and `impl Serialize` emits only the text handle, so the
    /// JSON wire format is unchanged. Only `display_image` and
    /// `retrieve_webpage` (Screenshot action) override this.
    fn extract_image(&self, _ret: &Self::Return) -> Option<PreparedImage> {
        None
    }

    /// Optional: extract a vision image *reference* from the return value, so
    /// the daemon can feed it back to a vision-capable model on the next
    /// request (reference-based: the durable record stores the path + metadata,
    /// and the request builder re-reads + normalizes the bytes at request
    /// time). The reference is carried in the tool's `Return` value (read from
    /// `ret`) with **no shared-state parking** — same rationale as
    /// [`Tool::extract_image`]: the `read_image` tool is shared across sessions,
    /// so the per-invocation reference must travel with its `Return` rather
    /// than a `Mutex` slot that a concurrent session could overwrite. Only the
    /// `read_image` tool overrides this.
    fn extract_image_ref(&self, _ret: &Self::Return) -> Option<ImageReference> {
        None
    }

    /// Whether this tool produces streaming output via `execute_streaming`.
    ///
    /// Streaming tools forward their live output as `ToolResultChunk`s.  The
    /// invocation description is *not* sent as a chunk: it rides on the
    /// `ToolCallStarted` broadcast (queued before the tool even starts) and on
    /// the seeded placeholder result, so clients render the same header live
    /// and in the final record — a chunk can be dropped under load, and a
    /// no-output tool emits no chunks at all.  Non-streaming tools (the
    /// default, e.g. `read_file`) emit no chunks; their description arrives
    /// via `ToolOutput.invocation_description` in the `TurnAppended`.
    #[must_use]
    fn supports_streaming_output() -> bool {
        false
    }

    /// Produce a human-readable string from the return value.
    ///
    /// Every `impl Tool` must define this. The `define_tool!` macro generates
    /// a `ret.clone()` implementation automatically. For `Return = String`,
    /// implement `ret.clone()`. For structured types, format the value
    /// however is most readable.
    fn return_string(ret: &Self::Return) -> String;
}

/// Type-erased dispatch trait stored in `ToolRegistry`.
/// Converts between JSON/binary and the typed `Tool::execute()`.
pub trait ToolDyn: Send + Sync {
    /// Delegates to [`Tool::name`] via the blanket impl.
    fn name(&self) -> &str;
    /// Delegates to [`Tool::group`] via the blanket impl.
    fn group(&self) -> &str;
    /// Delegates to [`Tool::description`] via the blanket impl.
    fn description(&self) -> &str;
    /// Delegates to [`Tool::schema`] via the blanket impl.
    fn schema(&self) -> serde_json::Value;
    /// Delegates to [`Tool::output_schema`] via the blanket impl.
    fn output_schema(&self) -> Option<serde_json::Value>;
    /// Delegates to [`Tool::allowed_callers`] via the blanket impl.
    fn allowed_callers(&self) -> Vec<AllowedCaller>;

    /// Delegates to [`Tool::budget`] via the blanket impl. The default keeps a
    /// dynamically registered tool (an MCP server's) on the generic guard: a tool
    /// the session brought declares no budget of its own.
    fn budget_json(&self, _args_json: &str) -> Option<Duration> {
        Some(DEFAULT_TOOL_BUDGET)
    }

    /// Human-readable invocation description from JSON args. Delegates to
    /// [`Tool::describe_invocation`] via the blanket impl, falling back to the
    /// static [`Tool::description`] when the args fail to parse.
    fn describe_invocation_json(&self, args_json: &str) -> String;

    /// Whether this tool produces streaming output.
    /// Delegates to `Tool::supports_streaming_output()` in the blanket impl.
    fn supports_streaming_output(&self) -> bool;

    /// JSON path — takes JSON args, returns Result for the caller to handle.
    ///
    /// # Errors
    ///
    /// Returns Err if the arguments JSON cannot be deserialized, the tool
    /// is unknown, or the tool's execution fails.
    fn execute_json(
        &self,
        args_json: &str,
        format: ToolOutputFormat,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError>;

    #[expect(clippy::too_many_arguments)]
    /// Streaming JSON path.
    ///
    /// # Errors
    ///
    /// Returns Err if the arguments JSON cannot be deserialized, the tool
    /// is unknown, or the tool's execution fails.
    fn execute_streaming_json(
        &self,
        args_json: &str,
        format: ToolOutputFormat,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError>;

    /// Postcard binary path — args from postcard, returns bytes encoding
    /// `Result<Result<T::Return, T::Error>, ToolError>`. All outcomes (infra
    /// error, tool error, tool success) are contained in the byte buffer.
    fn execute_postcard(
        &self,
        args_bytes: &[u8],
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
    ) -> Vec<u8>;
}

/// Blanket impl: every `TypedTool` is also a `ToolDyn`.
impl<T: Tool + 'static> ToolDyn for T {
    fn name(&self) -> &'static str {
        Tool::name(self)
    }
    fn group(&self) -> &'static str {
        Tool::group(self)
    }
    fn description(&self) -> &str {
        Tool::description(self)
    }
    fn schema(&self) -> serde_json::Value {
        Tool::schema(self)
    }
    fn output_schema(&self) -> Option<serde_json::Value> {
        Tool::output_schema(self)
    }
    fn allowed_callers(&self) -> Vec<AllowedCaller> {
        Tool::allowed_callers(self)
    }

    fn budget_json(&self, args_json: &str) -> Option<Duration> {
        self.budget(args_json)
    }

    fn describe_invocation_json(&self, args_json: &str) -> String {
        match serde_json::from_str::<T::Args>(args_json) {
            Ok(args) => T::describe_invocation(self, &args),
            Err(_) => Tool::description(self).to_string(),
        }
    }

    fn supports_streaming_output(&self) -> bool {
        T::supports_streaming_output()
    }

    fn execute_json(
        &self,
        args_json: &str,
        format: ToolOutputFormat,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError> {
        let args = serde_json::from_str::<T::Args>(args_json)?;
        let desc = T::describe_invocation(self, &args);
        let ret = match self.execute(args, x_credentials, working_dir, ctx) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e.to_string(),
                    is_error: true,
                    invocation_description: desc,
                    ..Default::default()
                });
            }
        };
        if let Some(tx) = image_tx
            && let Some(image) = self.extract_image(&ret)
        {
            let _ = tx.send(image);
        }
        let image_ref = self.extract_image_ref(&ret);
        Ok(ToolOutput {
            content: match format {
                ToolOutputFormat::Text => T::return_string(&ret),
                ToolOutputFormat::Json => serde_json::to_string(&ret).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "failed to JSON-encode tool return");
                    String::new()
                }),
            },
            is_error: false,
            invocation_description: desc,
            image_ref,
            result_json: serde_json::to_value(&ret).ok(),
        })
    }

    fn execute_postcard(
        &self,
        args_bytes: &[u8],
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
    ) -> Vec<u8> {
        let args = match postcard::from_bytes::<T::Args>(args_bytes) {
            Ok(a) => a,
            Err(e) => {
                return encode_outer::<T::Return, T::Error>(&Err(ToolError::Postcard(
                    e.to_string(),
                )));
            }
        };
        let result: Result<T::Return, T::Error> =
            self.execute(args, x_credentials, working_dir, ctx);
        encode_outer::<T::Return, T::Error>(&Ok(result))
    }

    fn execute_streaming_json(
        &self,
        args_json: &str,
        format: ToolOutputFormat,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError> {
        let args = serde_json::from_str::<T::Args>(args_json)?;
        let desc = T::describe_invocation(self, &args);
        // The invocation description is deliberately NOT sent as a streaming
        // chunk: it would be mashed against the first output line (no trailing
        // newline), and a chunk can be dropped under load, leaving the live
        // view without the tool's context.  It is delivered reliably instead —
        // on the `ToolCallStarted` broadcast and on the seeded placeholder
        // result — so the client renders the header identically during
        // streaming and in the final record.
        let ret = match self.execute_streaming(args, x_credentials, working_dir, output_tx, ctx) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e.to_string(),
                    is_error: true,
                    invocation_description: desc,
                    ..Default::default()
                });
            }
        };
        if let Some(tx) = image_tx
            && let Some(image) = self.extract_image(&ret)
        {
            let _ = tx.send(image);
        }
        let image_ref = self.extract_image_ref(&ret);
        Ok(ToolOutput {
            content: match format {
                ToolOutputFormat::Text => T::return_string(&ret),
                ToolOutputFormat::Json => serde_json::to_string(&ret).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "failed to JSON-encode tool return");
                    String::new()
                }),
            },
            is_error: false,
            invocation_description: desc,
            image_ref,
            result_json: serde_json::to_value(&ret).ok(),
        })
    }
}

/// The process-wide catalog of statically-registered [`ToolGroup`]s, built once
/// and cached in a `OnceLock`.
///
/// The catalog is feature-conditional: the `blockchain` and `content` groups are
/// pushed only when their cargo feature is compiled in, so a build never
/// advertises a group whose tools are absent. The slice is shared by every
/// [`ToolRegistry`]; per-registry protected ("ios") and dynamic (MCP) groups are
/// layered on top by [`ToolRegistry::groups`].
pub fn static_groups() -> &'static [ToolGroup] {
    static GROUPS: OnceLock<Vec<ToolGroup>> = OnceLock::new();
    GROUPS.get_or_init(|| {
        // `mut` is only needed when the `blockchain` feature pushes its group.
        // With `--all-features` (the gate) the push happens, so `unused_mut`
        // does not fire and an `expect` would be unfulfilled; kept as an
        // `allow` with its `allow_attributes` exemption.
        #[allow(clippy::allow_attributes)]
        #[allow(unused_mut)]
        let mut groups = vec![
            ToolGroup {
                name: "core".into(),
                description: "File system operations, HTTP requests, image display, PDF classification and Markdown extraction, file search, random values, time queries, and series execution".into(),
            },
            ToolGroup {
                name: "db".into(),
                description: "Session-scoped key-value database (redb)".into(),
            },
            ToolGroup {
                name: "git".into(),
                description:                 "Local Git repository operations (status, diff, log, add, commit, push, show)".into(),
            },
            ToolGroup {
                name: "shell".into(),
                description: "Shell command execution (POSIX sh, nushell, fish, powershell, exec)".into(),
            },
            ToolGroup {
                name: "x".into(),
                description: "X/Twitter API (post, search, user lookup)".into(),
            },
            ToolGroup {
                name: "image".into(),
                description: "Image generation and editing (generate_image, edit_image)".into(),
            },
            ToolGroup {
                name: "vm".into(),
                description: "RISC-V sandboxed code execution".into(),
            },
            // Read-only diagnostics and request dry-runs; opt-in via load_tools.
            ToolGroup {
                name: "debug".into(),
                description: "Read-only diagnostics and request dry-runs (session_inspect)".into(),
            },
            // Choreographr Coordination Platform (blockchain content registry
            // + IPFS + indexer) — the group only exists when the `content`
            // feature is compiled in (the tools are registered conditionally
            // too), so `load_tools` never advertises a group whose tools
            // don't exist.
        ];
        // The blockchain group only exists when the `blockchain` feature is
        // compiled in (the tools are registered conditionally too), so
        // `load_tools` never advertises a group whose tools don't exist.
        #[cfg(feature = "blockchain")]
        groups.push(ToolGroup {
            name: "blockchain".into(),
            description: "EVM and Substrate/Polkadot blockchain queries (alloy/subxt)".into(),
        });
        // The content group only exists when the `content` feature is compiled
        // in (the tools are registered conditionally too), so `load_tools`
        // never advertises a group whose tools don't exist.
        #[cfg(feature = "content")]
        groups.push(ToolGroup {
            name: "content".into(),
            description: "Choreographr Coordination Platform (blockchain content registry + IPFS + indexer)".into(),
        });
        groups
    })
}

/// The daemon's owned collection of tools: a name-keyed map of type-erased
/// [`ToolDyn`] handlers plus the group metadata needed to advertise and
/// dispatch them.
///
/// A registry is built once at startup ([`ToolRegistry::new`] →
/// [`ToolRegistry::build`]) into a shared, atomically-swappable handle
/// ([`ToolRegistry::into_shared`]) that every session and request worker reads
/// lock-free; the daemon command loop is its sole writer, replacing it wholesale
/// when an MCP server's tool list changes.
pub struct ToolRegistry {
    tools: HashMap<String, Box<dyn ToolDyn>>,
    dynamic_groups: Vec<(String, String)>,
    /// Groups that cannot be unloaded and are ALWAYS active regardless of a
    /// session's persisted active set. Always contains "core"; gains "ios"
    /// when [`ToolRegistry::register_platform_tools`] runs. Protected groups
    /// are excluded from `group_names()` (so load/unload schema enums never
    /// offer them) and unioned into `available_definitions` (so their tools
    /// are enabled even for pre-existing sessions that never listed them).
    protected_groups: HashSet<String>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the daemon runs, deciding which tool groups are registered at all.
/// The filter is applied at REGISTRATION time (in [`ToolRegistry::new_for_policy`]
/// / [`ToolRegistry::build_for_policy`]), so a restricted policy never even
/// holds the tools — no schema advertisement, no dispatch surface, no chance
/// for a model to select one. This is deliberately stronger than a runtime
/// allow-list: an unregistered tool cannot be re-activated by any prompt or
/// persisted tool-group name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolPolicy {
    /// The shipped CLI daemon: every tool group registered. The default, so
    /// existing behavior is unchanged.
    #[default]
    Full,
    /// Embedded/mobile profile: shell execution (`sh`, `nu`, `fish`, `exec`),
    /// the RISC-V sandbox (`run_riscv`), and MCP dynamic tool groups are NOT
    /// registered. An embedded daemon runs inside a GUI process on a device
    /// the user carries — arbitrary subprocess spawning and sandbox escapes
    /// are exactly the surfaces that profile must not expose.
    Mobile,
}

impl ToolRegistry {
    /// Build a registry under the default [`ToolPolicy::Full`].
    #[must_use]
    pub fn new() -> Self {
        Self::new_for_policy(ToolPolicy::Full)
    }

    /// Build the registry under a [`ToolPolicy`]. `Mobile` simply skips the
    /// registrations for shell/exec and (in [`ToolRegistry::build_for_policy`]) the VM
    /// sandbox — see the policy docs for why registration-time filtering is
    /// the right granularity.
    #[must_use]
    pub fn new_for_policy(policy: ToolPolicy) -> Self {
        let mut reg = Self {
            tools: HashMap::new(),
            dynamic_groups: Vec::new(),
            // "core" is the original protected group: always active, never
            // unloadable. register_platform_tools adds "ios" at runtime.
            protected_groups: HashSet::from(["core".to_string()]),
        };
        reg.register(read_file::ReadFile);
        reg.register(fs::ListFiles);
        reg.register(fs::DeleteFiles);
        reg.register(fs::LineCount);
        reg.register(http::HttpRequest);
        reg.register(fs::WriteFile);
        reg.register(fs::EditFile);
        reg.register(image::DisplayImage::new());
        reg.register(image_gen::GenerateImage::new());
        reg.register(image_edit::EditImage::new());
        reg.register(git::GitStatus);
        reg.register(git::GitDiff);
        reg.register(git::GitLog);
        reg.register(git::GitAdd);
        reg.register(git::GitCommit);
        reg.register(git::GitPush);
        reg.register(git::GitShow);
        // Shell/exec tools — the group the Mobile policy exists to omit.
        if policy == ToolPolicy::Full {
            // `sh` runs under a POSIX shell resolved once at startup; when the
            // machine has no suitable shell (no bash>=4/zsh/ksh/dash/ash/busybox)
            // the tool is simply not registered, so the model is never offered a
            // tool that cannot spawn.
            if let Some(sh) = sh::Sh::resolve() {
                reg.register(sh);
            }
            if shell_util::binary_exists("nu") {
                reg.register(nu::NuShell);
            }
            if shell_util::binary_exists("fish") {
                reg.register(fish::FishShell);
            }
            reg.register(exec::Exec);
            // PowerShell tool — Windows-only registration, gated on a
            // PowerShell binary actually being on PATH (Windows PowerShell
            // 5.1 is always present on Windows; pwsh is the optional 7+).
            // The tool itself compiles everywhere so its unit tests run on
            // any dev box, but registering it where no PowerShell exists
            // would advertise a tool that can never spawn.
            #[cfg(target_os = "windows")]
            if shell_util::binary_exists("powershell") || shell_util::binary_exists("pwsh") {
                reg.register(powershell::PowerShell);
            }
        }
        reg.register(grep::Grep);
        reg.register(find::Find);
        // PDF tools — feature-gated (see the `mod pdf` comment above); the
        // feature is on by default, so only the iOS build compiles these out.
        #[cfg(feature = "pdf")]
        {
            reg.register(pdf::PdfClassify);
            reg.register(pdf::PdfToMarkdown);
        }
        reg.register(read_image::ReadImage::new());
        // Blockchain tools — registered only when the `blockchain` feature is
        // enabled; the tools themselves live in the `choreo-blockchain` crate.
        #[cfg(feature = "blockchain")]
        {
            reg.register(evm::EvmChain);
            reg.register(evm::EvmBalance);
            reg.register(evm::EvmTokenBalance);
            reg.register(evm::EvmBlock);
            reg.register(evm::EvmTransaction);
            reg.register(evm::EvmCall);
            reg.register(evm::EvmGas);
            reg.register(evm::EvmLogs);
            reg.register(evm::EvmNonce);
            reg.register(evm::EvmResolve);
            reg.register(subxt::SubxtChain);
            reg.register(subxt::SubxtBalance);
            reg.register(subxt::SubxtQuery);
            reg.register(subxt::SubxtBlock);
        }
        reg.register(random::Random);
        // Choreographr Coordination Platform tools — only when the `content`
        // feature is enabled. The implementations live in the `choreo-content`
        // crate; these are thin wrappers under the "content" group.
        #[cfg(feature = "content")]
        {
            reg.register(content::CoordItem);
            reg.register(content::CoordRevisions);
            reg.register(content::CoordEvents);
            reg.register(content::CoordAccountItems);
            reg.register(content::CoordProfile);
            reg.register(content::CoordDecodeContent);
            reg.register(content::CoordImage);
            reg.register(content::CoordStatus);
            reg.register(content::CoordPublishItem);
            reg.register(content::CoordPublishRevision);
            reg.register(content::CoordLifecycle);
            reg.register(content::CoordAccountLink);
            reg.register(content::CoordSetProfile);
        }
        reg.register(time::GetCurrentTime);
        reg.register(retrieve_webpage::RetrieveWebpage::default());
        reg.register(session_inspect::SessionInspect);
        reg.register(x::XPost);
        reg.register(x::XSearchRecent);
        reg.register(x::XUserLookup);
        reg.register(db::DbSet);
        reg.register(db::DbGet);
        reg.register(db::DbDelete);
        reg.register(db::DbDeleteRange);
        reg.register(db::DbGetRange);
        reg.register(db::DbList);
        reg.register(db::DbCount);
        reg.register(admin::ListSessions);
        reg.register(admin::GetSession);
        reg.register(admin::ReadSession);
        reg.register(admin::LoadSkill);
        reg.register(set_session_title::SetSessionTitle);
        reg.register(set_working_dir::SetWorkingDir);
        reg.register(subsession::SpawnSubsession);
        reg
    }

    /// Register the four iOS-native tools (`clipboard_write`,
    /// `clipboard_read`, `open_url`, `notify`) under the protected `"ios"`
    /// group.
    ///
    /// Called from `DaemonState::open` (between `new_for_policy` and
    /// `build_for_policy`) ONLY when the embedder supplies a
    /// `platform_tool_bridge` — the bridge's presence is the gate, not a
    /// `cfg`, so desktop daemons (which pass `None`) never register the
    /// group, while tests can register it on any platform. Marks `"ios"` as
    /// a PROTECTED group: always active (the definitions union rule makes
    /// pre-existing sessions pick it up too) and unloadable by no one — the
    /// tools touch the device's shared clipboard and system URL handler, and
    /// their constant availability on the hosting device is a platform
    /// property, not a per-session choice.
    pub fn register_platform_tools(&mut self, bridge: Arc<dyn IosToolBridge>) {
        self.register(ios::clipboard::ClipboardWrite::new(Arc::clone(&bridge)));
        self.register(ios::clipboard::ClipboardRead::new(Arc::clone(&bridge)));
        self.register(ios::open_url::OpenUrl::new(Arc::clone(&bridge)));
        self.register(ios::notify::Notify::new(bridge));
        self.protected_groups.insert(ios::IOS_GROUP.to_string());
        tracing::info!(
            group = ios::IOS_GROUP,
            "registered iOS platform tools (protected group)"
        );
    }

    /// The set of protected group names: always active and unloadable by no
    /// one (see [`ToolRegistry::register_platform_tools`]). Read by the
    /// unload path (`apply_unload_tools`) so the tool, the session handler,
    /// and the request worker's mirror all share one source of truth.
    #[must_use]
    pub fn protected_groups(&self) -> &HashSet<String> {
        &self.protected_groups
    }

    /// Build a shared registry with the `RunRiscV` tool registered.
    ///
    /// Uses `Arc::new_cyclic` to give the RISC-V sandbox a weak reference to
    /// the registry so guest tool calls can be dispatched without a global.
    /// `load_tools`/`unload_tools` also receive a weak reference so their
    /// JSON Schema enums can list the live group catalog at definition time.
    #[must_use]
    pub fn build(self) -> Arc<Self> {
        self.build_for_policy(ToolPolicy::Full)
    }

    /// Wrap a built registry in the daemon's process-wide, swappable holder.
    ///
    /// The daemon shares one `Arc<ArcSwap<ToolRegistry>>` with every session
    /// and request worker: readers load the current registry lock-free, and the
    /// daemon command loop is the sole writer that replaces it wholesale when an
    /// MCP server's tool list changes. Wrapping once at startup (rather than
    /// cloning a bare `Arc`) is what lets a live list change reach in-flight
    /// sessions without a restart.
    #[must_use]
    pub fn into_shared(self: Arc<Self>) -> Arc<arc_swap::ArcSwap<Self>> {
        Arc::new(arc_swap::ArcSwap::from(self))
    }

    /// Build a shared registry under a [`ToolPolicy`]. See [`ToolRegistry::build`] for the
    /// `Arc::new_cyclic` rationale; `Mobile` skips the RISC-V sandbox
    /// registration entirely (`run_series`/`load_tools`/`unload_tools` stay —
    /// they are session-surface tools, not execution sandboxes).
    #[must_use]
    pub fn build_for_policy(self, policy: ToolPolicy) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let mut reg = self;
            if policy == ToolPolicy::Full {
                reg.register(vm::RunRiscV::new(weak.clone()));
            }
            reg.register(series::RunSeries::new(weak.clone()));
            reg.register(load_tools::LoadTools::new(weak.clone()));
            reg.register(unload_tools::UnloadTools::new(weak.clone()));
            reg
        })
    }

    pub(crate) fn register(&mut self, tool: impl Tool + 'static) {
        let name = tool.name().to_string();
        self.tools.insert(name, Box::new(tool));
    }

    /// JSON path — caller picks Text (LLM) or Json (PTC).
    ///
    /// # Errors
    ///
    /// Returns Err if the tool name is unknown or the tool's execution
    /// fails.
    pub fn execute_json(
        &self,
        tool_call: &ChatToolCall,
        format: ToolOutputFormat,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError> {
        match self.tools.get(tool_call.name.as_str()) {
            Some(tool) => tool.execute_json(
                &tool_call.arguments_json,
                format,
                x_credentials,
                working_dir,
                ctx,
                image_tx,
            ),
            None => Err(ToolError::Other(format!(
                "unknown tool: {}",
                tool_call.name
            ))),
        }
    }

    #[expect(clippy::too_many_arguments)]
    /// Streaming JSON path.
    ///
    /// # Errors
    ///
    /// Returns Err if the tool name is unknown or the tool's execution
    /// fails.
    pub fn execute_streaming_json(
        &self,
        tool_call: &ChatToolCall,
        format: ToolOutputFormat,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
        image_tx: Option<crossbeam_channel::Sender<PreparedImage>>,
    ) -> Result<ToolOutput, ToolError> {
        match self.tools.get(tool_call.name.as_str()) {
            Some(tool) => tool.execute_streaming_json(
                &tool_call.arguments_json,
                format,
                x_credentials,
                working_dir,
                output_tx,
                ctx,
                image_tx,
            ),
            None => Err(ToolError::Other(format!(
                "unknown tool: {}",
                tool_call.name
            ))),
        }
    }

    /// The invocation description for a tool call by name + JSON args, falling
    /// back to the raw tool name for an unknown tool. Called before a tool
    /// thread is spawned so the description is available even on timeout and
    /// panic paths.
    #[must_use]
    pub fn describe_invocation(&self, tool_call: &ChatToolCall) -> String {
        match self.tools.get(tool_call.name.as_str()) {
            Some(tool) => tool.describe_invocation_json(&tool_call.arguments_json),
            None => tool_call.name.clone(),
        }
    }

    /// Like [`describe_invocation`](Self::describe_invocation) but keyed by an
    /// explicit `name`/`args_json` pair, returning `None` for an unknown tool
    /// (instead of the name fallback).
    #[must_use]
    pub fn describe_invocation_for(&self, name: &str, args_json: &str) -> Option<String> {
        self.tools
            .get(name)
            .map(|t| t.describe_invocation_json(args_json))
    }

    /// The budget the registered tool declares for one call, or [`ToolBudget::Unregistered`]
    /// when no tool of that name is registered.
    ///
    /// A dynamically registered tool (an MCP server's) answers through
    /// [`ToolDyn::budget_json`]'s default, so it stays on the generic guard: the
    /// daemon does not budget a tool it did not declare.
    #[must_use]
    pub(crate) fn budget(&self, name: &str, args_json: &str) -> ToolBudget {
        self.tools
            .get(name)
            .map_or(ToolBudget::Unregistered, |tool| {
                tool.budget_json(args_json)
                    .map_or(ToolBudget::Unbounded, ToolBudget::Budgeted)
            })
    }

    /// Postcard binary dispatch (VM path).
    #[must_use]
    pub fn execute_postcard(
        &self,
        name: &str,
        args_bytes: &[u8],
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
    ) -> Vec<u8> {
        match self.tools.get(name) {
            Some(tool) => tool.execute_postcard(args_bytes, x_credentials, working_dir, ctx),
            None => encode_outer::<(), ()>(&Err(ToolError::Other(format!("unknown tool: {name}")))),
        }
    }

    /// Register a dynamically-loaded tool (e.g. from an MCP server).
    /// The group name must already be registered via `register_dynamic_group`.
    pub fn register_dynamic(&mut self, name: String, group: &str, tool: Box<dyn ToolDyn>) {
        tracing::debug!(tool = %name, group = %group, "registered dynamic tool");
        self.tools.insert(name, tool);
    }

    /// Register a dynamic tool group name so it appears in group listings.
    pub fn register_dynamic_group(&mut self, name: String, description: String) {
        self.dynamic_groups.push((name, description));
    }

    /// Remove all tools belonging to a dynamic group and return their names.
    pub fn unregister_group(&mut self, group: &str) -> Vec<String> {
        let mut removed = Vec::new();
        self.tools.retain(|name, tool| {
            if tool.group() == group {
                removed.push(name.clone());
                false
            } else {
                true
            }
        });
        self.dynamic_groups.retain(|(g, _)| g != group);
        if !removed.is_empty() {
            tracing::debug!(group = %group, count = removed.len(), "unregistered dynamic group");
        }
        removed
    }

    /// The full group catalog for listings: the static groups ([`static_groups`])
    /// plus this registry's protected ("ios") and dynamic (MCP) groups.
    #[must_use]
    pub fn groups(&self) -> Vec<ToolGroup> {
        let mut groups: Vec<ToolGroup> = static_groups().to_vec();
        // Protected non-core groups ("ios") don't live in static_groups (it
        // is a OnceLock shared by registries that never registered them), so
        // surface them here — clients listing the group catalog should see
        // them even though they can never be loaded/unloaded.
        if self.protected_groups.contains(ios::IOS_GROUP) {
            groups.push(ToolGroup {
                name: ios::IOS_GROUP.into(),
                description:
                    "Device-native tools (clipboard, open_url, notify) — always active on iOS"
                        .into(),
            });
        }
        for (name, desc) in &self.dynamic_groups {
            groups.push(ToolGroup {
                name: name.clone(),
                description: desc.clone(),
            });
        }
        groups
    }

    /// Return group names suitable for a JSON Schema enum (excluding every
    /// PROTECTED group — "core" and, when registered, "ios" — which are
    /// always active and can be neither loaded nor unloaded, so the
    /// `load_tools/unload_tools` schemas must not offer them).
    #[must_use]
    pub fn group_names(&self) -> Vec<String> {
        self.groups()
            .into_iter()
            .filter(|g| !self.protected_groups.contains(&g.name))
            .map(|g| g.name)
            .collect()
    }

    /// The set of group names valid as `load_tools`/`unload_tools` arguments:
    /// every registry group plus the always-on "core" group (which is loadable
    /// as a no-op and protected from unload, but never appears in the schema
    /// enum).  Used by the tools and the session handlers to reject unknown
    /// group names before they can be persisted into a session's active set.
    pub(crate) fn known_group_names(&self) -> HashSet<String> {
        let mut s: HashSet<String> = self.group_names().into_iter().collect();
        // Protected groups are known names too ("core" loads as a no-op and
        // unload attempts produce the "cannot be unloaded" reply; "ios" —
        // when registered — behaves the same). Without this, an
        // unload_tools("ios") would be rejected as unknown instead of
        // reaching the protected-group message.
        s.extend(self.protected_groups.iter().cloned());
        s
    }

    /// Return tool definitions for groups in the active set.
    ///
    /// Uses plain `ChatToolDefinition::function()` — no `output_schema` or
    /// `allowed_callers` — so the definitions are compatible with both Chat
    /// Completions and Responses API paths.  The Responses API path should
    /// call [`ToolRegistry::available_definitions_for_responses`] instead when it needs
    /// those fields.
    #[must_use]
    pub fn available_definitions(&self, active: &HashSet<String>) -> Vec<ChatToolDefinition> {
        self.available_definitions_excluding(active, &HashSet::new())
    }

    /// Like [`available_definitions`](Self::available_definitions) but drops
    /// every tool whose group is in `excluded` — used by the request path to
    /// remove the daemon-tier `mcp/<slug>` groups a session's project servers
    /// shadow (a project server replaces the daemon-tier one BY GROUP, not by
    /// union).
    #[must_use]
    pub fn available_definitions_excluding(
        &self,
        active: &HashSet<String>,
        excluded: &HashSet<String>,
    ) -> Vec<ChatToolDefinition> {
        self.tools
            .values()
            // Union the session's active set with the protected groups: the
            // iOS tools are enabled by default even for pre-existing
            // persisted sessions whose stored active set predates the group
            // (the group is unloadable, so "not listed" can only mean
            // "session is older than the group", never "user opted out").
            .filter(|t| {
                (active.contains(t.group()) || self.protected_groups.contains(t.group()))
                    && !excluded.contains(t.group())
            })
            .map(|t| ChatToolDefinition::function(t.name(), t.description(), t.schema()))
            .collect()
    }

    /// Like [`ToolRegistry::available_definitions`] but includes `output_schema` and
    /// `allowed_callers` for the Responses API (programmatic tool calling).
    /// Only use this when sending requests to a Responses API endpoint.
    #[must_use]
    pub fn available_definitions_for_responses(
        &self,
        active: &HashSet<String>,
    ) -> Vec<ChatToolDefinition> {
        self.tools
            .values()
            // Same protected-group union as `available_definitions` (see it).
            .filter(|t| active.contains(t.group()) || self.protected_groups.contains(t.group()))
            .map(|t| {
                let callers = t.allowed_callers();
                ChatToolDefinition::function_with_options(
                    t.name(),
                    t.description(),
                    t.schema(),
                    t.output_schema(),
                    if callers.is_empty() {
                        None
                    } else {
                        Some(callers)
                    },
                )
            })
            .collect()
    }
}

/// Validate a `load_tools`/`unload_tools` group list against the known group
/// set.  Returns `Some(unknown)` with the offending names when any group is not
/// in `known`, or `None` when every name is valid.  Shared by the tools (primary
/// validation) and the session handlers (defense-in-depth) so the two can never
/// drift.
pub(crate) fn unknown_group_names(
    groups: &[String],
    known: &HashSet<String>,
) -> Option<Vec<String>> {
    let unknown: Vec<String> = groups
        .iter()
        .filter(|g| !known.contains(*g))
        .cloned()
        .collect();
    if unknown.is_empty() {
        None
    } else {
        Some(unknown)
    }
}

/// Build the JSON Schema for the `groups` argument of `load_tools`/`unload_tools`
/// from the live registry group catalog (including dynamic MCP groups).  The
/// schema enum is advisory — the tools validate at execution time — but keeping
/// the two schema builders in one place prevents drift.
pub(crate) fn groups_enum_schema(names: &[String], description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "groups": {
                "type": "array",
                "items": {
                    "type": "string",
                    "enum": names
                },
                "description": description
            }
        },
        "required": ["groups"]
    })
}

/// Expand a leading tilde (`~` or `~/...`) to the user's home directory.
///
/// Handles `~` alone (maps to home dir), `~/path` (prepends home dir),
/// and plain paths (returned unchanged).  Does **not** handle `~user`
/// forms — those are passed through unmodified.
pub(crate) fn expand_tilde(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy();
            if path == "~" {
                home_str.into_owned()
            } else {
                // path starts with "~/" — replace the tilde with the home dir.
                // Index 1 is a char boundary ('~' is ASCII); fallback keeps "~".
                format!("{home_str}{}", path.get(1..).unwrap_or(path))
            }
        } else {
            // No home directory known (unusual on Linux/macOS, but possible
            // in containerised or embedded environments).  Pass through.
            tracing::warn!(
                "expand_tilde: no home directory found, leaving '{}' unchanged",
                path
            );
            path.to_string()
        }
    } else {
        path.to_string()
    }
}

pub(crate) fn resolve_path(
    path: &str,
    working_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    // Expand leading tilde so callers can write `~/project` instead of the
    // full absolute path.  Only `~` and `~/...` are expanded; `~user` is
    // passed through unchanged.
    let expanded = expand_tilde(path);
    let p = std::path::Path::new(&expanded);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Some(working_dir) = working_dir {
        // Path::join(".") appends a literal `.` component, polluting paths
        // with `/.` separators that confuse glob matchers and walkers.
        if path == "." || path == "./" {
            working_dir.to_path_buf()
        } else {
            working_dir.join(p)
        }
    } else {
        p.to_path_buf()
    }
}

/// Display label for a resolved path: the path relative to `root` when it
/// lives inside it, else the path as written. Shared by the file-read/search
/// tools so a path printed by one (`read_file`'s header, `grep`'s
/// `path:line:content`) is accepted verbatim by another (`edit_file`,
/// `line_count`) — the caller passes its session `working_dir` as `root`.
pub(crate) fn display_path_label(path: &std::path::Path, root: Option<&std::path::Path>) -> String {
    if let Some(root) = root
        && let Ok(rel) = path.strip_prefix(root)
        && !rel.as_os_str().is_empty()
    {
        return rel.to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

pub(crate) fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    hex::encode(digest)
}

/// Formatting for byte sizes: binary (IEC) units with a separating space
/// (`"1.5 KiB"`). humfmt trims trailing fractional zeros by default, so
/// `1.0 KiB` renders as `1 KiB` and columns stay compact — exact `u128`
/// integer arithmetic throughout.
const BYTE_OPTIONS: BytesOptions = BytesOptions::new().binary().space(true);

/// Human-readable byte size: `"512 B"`, `"1.5 KiB"`, `"100 MiB"`. Delegates
/// to humfmt's byte formatter (binary units, separating space, trimmed
/// fractional zeros) so the exact integer math lives in a maintained crate.
pub(crate) fn human_size(bytes: u64) -> String {
    bytes_with(bytes, BYTE_OPTIONS).to_string()
}

/// Render a symlink's target for `name -> target` display, appending `/`
/// when the target resolves to a directory so dir-links are visually
/// distinct from file-links. Degrades to `<unreadable target>` instead of
/// failing the whole listing or tool call.
///
/// The returned label is sanitized: a target containing a control character
/// (a newline is legal in POSIX file names) would otherwise split the
/// line-oriented output, defeating the one-line-per-entry invariant that
/// `sanitize_name` enforces for the entry names themselves.
pub(crate) fn symlink_target_label(path: &Path) -> String {
    let target = match std::fs::read_link(path) {
        Ok(target) => target.to_string_lossy().into_owned(),
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "failed to resolve symlink target"
            );
            return "<unreadable target>".to_string();
        }
    };
    // std::fs::metadata follows the link; on failure (e.g. dangling link) we
    // keep the bare target rather than failing the whole listing.
    let label = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => format!("{target}/"),
        _ => target,
    };
    sanitize_name(&label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_group_registers_generate_image() {
        // The new "image" group must appear in the registry's group catalog
        // (so `load_tools image` works) and both image tools must be listed
        // under it; display_image stays in "core".
        let registry = ToolRegistry::new().build();
        let groups: Vec<String> = registry.groups().into_iter().map(|g| g.name).collect();
        assert!(groups.iter().any(|g| g == "image"), "groups: {groups:?}");
        assert!(registry.group_names().iter().any(|g| g == "image"));
        let active: HashSet<String> = ["image".into()].into_iter().collect();
        let defs = registry.available_definitions(&active);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(names.contains(&"generate_image"), "names: {names:?}");
        assert!(names.contains(&"edit_image"), "names: {names:?}");
        // Both tools belong to the "image" group; display_image stays in
        // "core" (protected, always unioned into the definitions), so absence
        // can't be asserted from the active-set listing — pin group membership
        // instead.
        assert_eq!(Tool::group(&image_gen::GenerateImage::new()), "image");
        assert_eq!(Tool::group(&image_edit::EditImage::new()), "image");
        assert_ne!("image", Tool::group(&image::DisplayImage::new()));
    }

    #[test]
    fn available_definitions_includes_session_config_tools() {
        // Regression guard: the session-config tools (formerly inline
        // meta-tools) must be registered as real tools so they appear in
        // the API tool definitions for the always-on core group.
        let registry = ToolRegistry::new().build();
        let active: HashSet<String> = ["core".into()].into_iter().collect();
        let defs = registry.available_definitions(&active);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        for tool in [
            "set_working_dir",
            "load_tools",
            "unload_tools",
            "set_session_title",
        ] {
            assert!(
                names.contains(&tool),
                "missing {tool} in core definitions: {names:?}"
            );
        }
    }

    #[cfg(feature = "blockchain")]
    #[test]
    fn blockchain_group_registers_all_tools() {
        // With the `blockchain` feature enabled, every EVM + Substrate tool
        // must be registered under the "blockchain" group and the group must
        // appear in the catalog (so `load_tools blockchain` works).
        let registry = ToolRegistry::new().build();
        let active: HashSet<String> = ["blockchain".into()].into_iter().collect();
        let defs = registry.available_definitions(&active);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        for tool in [
            "evm_chain",
            "evm_balance",
            "evm_token_balance",
            "evm_block",
            "evm_transaction",
            "evm_call",
            "evm_gas",
            "evm_logs",
            "evm_nonce",
            "evm_resolve",
            "subxt_chain",
            "subxt_balance",
            "subxt_query",
            "subxt_block",
        ] {
            assert!(
                names.contains(&tool),
                "missing {tool} in blockchain definitions: {names:?}"
            );
        }
        let groups: Vec<String> = registry.groups().into_iter().map(|g| g.name).collect();
        assert!(
            groups.iter().any(|g| g == "blockchain"),
            "blockchain group missing: {groups:?}"
        );
    }

    #[cfg(feature = "content")]
    #[test]
    fn content_group_registers_all_tools() {
        // With the `content` feature enabled, every Coordination Platform tool
        // must be registered under the "content" group and the group must
        // appear in the catalog (so `load_tools content` works). The old
        // pre-rename name "coord" must NOT be known — stale persisted group
        // names are silently ignored at startup (see sessions.rs), and the
        // runtime validation must treat "coord" as unknown so a typo'd or
        // stale name can never be re-activated via load_tools.
        let registry = ToolRegistry::new().build();
        let active: HashSet<String> = ["content".into()].into_iter().collect();
        let defs = registry.available_definitions(&active);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        for tool in [
            "coord_item",
            "coord_revisions",
            "coord_events",
            "coord_account_items",
            "coord_profile",
            "coord_decode_content",
            "coord_image",
            "coord_status",
            "coord_publish_item",
            "coord_publish_revision",
            "coord_lifecycle",
            "coord_account_link",
            "coord_set_profile",
        ] {
            assert!(
                names.contains(&tool),
                "missing {tool} in content definitions: {names:?}"
            );
        }
        let groups: Vec<String> = registry.groups().into_iter().map(|g| g.name).collect();
        assert!(
            groups.iter().any(|g| g == "content"),
            "content group missing: {groups:?}"
        );
        let known = registry.known_group_names();
        assert!(known.contains("content"), "content must be a known group");
        assert!(
            !known.contains("coord"),
            "the pre-rename group name \"coord\" must not be known"
        );
    }

    #[cfg(not(feature = "content"))]
    #[test]
    fn content_group_absent_without_feature() {
        // Without the `content` feature the group must not exist at all — not
        // even as a known-but-inactive name — so validation rejects it and no
        // tool definitions are produced for it.
        let registry = ToolRegistry::new().build();
        let known = registry.known_group_names();
        assert!(!known.contains("content"));
        assert!(!known.contains("coord"));
        let active: HashSet<String> = ["content".into(), "coord".into()].into_iter().collect();
        let defs = registry.available_definitions(&active);
        // The protected-groups union (core always) means core tools still
        // appear; the binding claim is that NO content/coord-group tool does.
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(
            !names.iter().any(|n| n.starts_with("coord_")),
            "content/coord groups must contribute no tools: {names:?}"
        );
    }

    #[test]
    fn available_definitions_responses_restricts_session_config_tools() {
        let registry = ToolRegistry::new().build();
        let active: HashSet<String> = ["core".into()].into_iter().collect();
        let defs = registry.available_definitions_for_responses(&active);

        // Session-config tools are Direct-only so programmatic callers
        // cannot silently redirect the session's working directory or
        // tool surface.
        let set_wd = defs
            .iter()
            .find(|d| d.function.name == "set_working_dir")
            .expect("set_working_dir should be defined");
        assert_eq!(
            set_wd.function.allowed_callers.as_deref(),
            Some(&[AllowedCaller::Direct][..])
        );

        // Ordinary tools keep the default (model or program).
        let read_file = defs
            .iter()
            .find(|d| d.function.name == "read_file")
            .expect("read_file should be defined");
        assert_eq!(
            read_file.function.allowed_callers.as_deref(),
            Some(&[AllowedCaller::Direct, AllowedCaller::Programmatic][..])
        );
    }

    // ── expand_tilde tests ────────────────────────────────────────────

    #[test]
    fn expand_tilde_plain_path_unchanged() {
        assert_eq!(expand_tilde("/absolute/path"), "/absolute/path");
        assert_eq!(expand_tilde("relative/path"), "relative/path");
        assert_eq!(expand_tilde("./dots"), "./dots");
        assert_eq!(expand_tilde(""), "");
    }

    #[test]
    fn expand_tilde_expands_to_home_dir() {
        let expanded = expand_tilde("~");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        assert_eq!(expanded, home.to_string_lossy());
    }

    #[test]
    fn expand_tilde_expands_with_slash() {
        let expanded = expand_tilde("~/choreographr");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        let expected = format!("{}/choreographr", home.to_string_lossy());
        assert_eq!(expanded, expected);
    }

    #[test]
    fn expand_tilde_expands_nested() {
        let expanded = expand_tilde("~/projects/foo/bar");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        let expected = format!("{}/projects/foo/bar", home.to_string_lossy());
        assert_eq!(expanded, expected);
    }

    #[test]
    fn expand_tilde_user_form_left_alone() {
        // ~user is intentionally not expanded.
        assert_eq!(expand_tilde("~other/project"), "~other/project");
        assert_eq!(expand_tilde("~other"), "~other");
    }

    #[test]
    fn expand_tilde_mid_path_left_alone() {
        // Tilde not at the start is not expanded.
        assert_eq!(expand_tilde("/path/~foo"), "/path/~foo");
    }

    // ── Tool trait default method tests ──────────────────────────────

    /// A minimal tool that uses all defaults for the new methods.
    struct DefaultTool;

    impl Tool for DefaultTool {
        type Args = ();
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "default_tool"
        }
        fn group(&self) -> &'static str {
            "test"
        }
        fn description(&self) -> &'static str {
            "A tool with default settings"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn execute(
            &self,
            _args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&std::path::Path>,
            _ctx: Option<&crate::tools::context::ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Ok("ok".to_string())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", Tool::description(self))
        }
    }

    #[test]
    fn default_output_schema_is_string() {
        let tool = DefaultTool;
        let schema = Tool::output_schema(&tool).expect("schema");
        assert_eq!(schema["type"], "string");
    }

    #[test]
    fn default_allowed_callers_includes_both() {
        let tool = DefaultTool;
        let callers = Tool::allowed_callers(&tool);
        assert_eq!(callers.len(), 2);
        assert!(callers.contains(&AllowedCaller::Direct));
        assert!(callers.contains(&AllowedCaller::Programmatic));
    }

    #[test]
    fn a_tool_that_declares_no_budget_gets_the_generic_guard() {
        // The trait default, the number the dispatcher turns into the outer wait
        // (budget + teardown grace). A tool has to opt out of it deliberately.
        let tool = DefaultTool;
        assert_eq!(Tool::budget(&tool, "{}"), Some(DEFAULT_TOOL_BUDGET));
        // Arguments are the tool's to read; a tool that ignores them answers the
        // same for any call, malformed JSON included.
        assert_eq!(Tool::budget(&tool, "oops"), Some(DEFAULT_TOOL_BUDGET));
    }

    #[test]
    fn a_dynamically_registered_tool_stays_on_the_generic_guard() {
        // An MCP server's tool arrives as a `dyn ToolDyn`, so it can only answer
        // through the trait's default method — the daemon never budgets a tool it
        // did not declare.
        let mut registry = ToolRegistry::new();
        let mcp_tool: Box<dyn ToolDyn> = Box::new(DefaultTool);
        registry.register_dynamic("mcp_probe".to_string(), "mcp/test", mcp_tool);
        assert_eq!(
            registry.budget("mcp_probe", r#"{"timeout": 999999999}"#),
            ToolBudget::Budgeted(DEFAULT_TOOL_BUDGET),
            "a dynamic tool must not inherit a budget from its arguments",
        );
    }

    #[test]
    fn registry_reports_each_tools_own_answer() {
        let mut registry = ToolRegistry::new();
        registry.register(DefaultTool);

        // A plain tool inherits the default; a sub-session declares none, which
        // the dispatcher reads as an unbounded call; an unknown name is
        // `Unregistered`, distinguishing "no such tool" from "registered and
        // unbounded".
        assert_eq!(
            registry.budget("default_tool", "{}"),
            ToolBudget::Budgeted(DEFAULT_TOOL_BUDGET),
        );
        assert_eq!(
            registry.budget("spawn_subsession", "{}"),
            ToolBudget::Unbounded,
        );
        assert_eq!(
            registry.budget("no_such_tool", "{}"),
            ToolBudget::Unregistered,
        );
    }

    #[test]
    fn default_tool_name_description_schema() {
        let tool = DefaultTool;
        assert_eq!(Tool::name(&tool), "default_tool");
        assert_eq!(Tool::group(&tool), "test");
        assert_eq!(Tool::description(&tool), "A tool with default settings");
    }

    // ── ToolDyn delegation tests ─────────────────────────────────────

    #[test]
    fn tooldyn_delegates_output_schema() {
        let tool: Box<dyn ToolDyn> = Box::new(DefaultTool);
        let schema = tool.output_schema().expect("schema");
        assert_eq!(schema["type"], "string");
    }

    #[test]
    fn tooldyn_delegates_allowed_callers() {
        let tool: Box<dyn ToolDyn> = Box::new(DefaultTool);
        let callers = tool.allowed_callers();
        assert!(callers.contains(&AllowedCaller::Direct));
        assert!(callers.contains(&AllowedCaller::Programmatic));
    }

    #[test]
    fn tooldyn_delegates_group() {
        let tool: Box<dyn ToolDyn> = Box::new(DefaultTool);
        assert_eq!(tool.group(), "test");
    }

    /// A tool that overrides `output_schema` and `allowed_callers`.
    struct RestrictedTool;

    impl Tool for RestrictedTool {
        type Args = ();
        type Return = u64;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "restricted_tool"
        }
        fn group(&self) -> &'static str {
            "test"
        }
        fn description(&self) -> &'static str {
            "A tool with restricted callers"
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.to_string()
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", Tool::description(self))
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn output_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type": "integer"}))
        }
        fn allowed_callers(&self) -> Vec<AllowedCaller> {
            vec![AllowedCaller::Direct]
        }
        fn execute(
            &self,
            _args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&std::path::Path>,
            _ctx: Option<&crate::tools::context::ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Ok(42)
        }
    }

    #[test]
    fn restricted_tool_uses_overridden_output_schema() {
        let tool = RestrictedTool;
        assert_eq!(
            Tool::output_schema(&tool),
            Some(serde_json::json!({"type": "integer"}))
        );
    }

    #[test]
    fn restricted_tool_uses_overridden_allowed_callers() {
        let tool = RestrictedTool;
        assert_eq!(Tool::allowed_callers(&tool), vec![AllowedCaller::Direct]);
        assert!(!Tool::allowed_callers(&tool).contains(&AllowedCaller::Programmatic));
    }

    #[test]
    fn tooldyn_delegates_restricted_output_schema() {
        let tool: Box<dyn ToolDyn> = Box::new(RestrictedTool);
        assert_eq!(
            tool.output_schema(),
            Some(serde_json::json!({"type": "integer"}))
        );
    }

    #[test]
    fn tooldyn_delegates_restricted_allowed_callers() {
        let tool: Box<dyn ToolDyn> = Box::new(RestrictedTool);
        assert_eq!(tool.allowed_callers(), vec![AllowedCaller::Direct]);
    }

    // ── Default schema from () args test ──────────────────────────────

    /// A tool with unit args that exercises the default `schema()` path.
    struct UnitArgsTool;

    impl Tool for UnitArgsTool {
        type Args = ();
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "unit_args_tool"
        }
        fn group(&self) -> &'static str {
            "test"
        }
        fn description(&self) -> &'static str {
            "Tool with unit args"
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", Tool::description(self))
        }
        fn execute(
            &self,
            _args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&std::path::Path>,
            _ctx: Option<&crate::tools::context::ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Ok("ok".to_string())
        }
    }

    #[test]
    fn unit_args_tool_schema_is_empty_object() {
        // () args should produce {"type": "object", "properties": {}, "additionalProperties": false}
        let schema = Tool::schema(&UnitArgsTool);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"], serde_json::json!({}));
        assert_eq!(schema["additionalProperties"], false);
    }

    // ── return_string tests ─────────────────────────────────────────

    /// A tool whose `Return` is `String` — the Display impl returns the raw string.
    struct RawOutputTool;

    impl Tool for RawOutputTool {
        type Args = ();
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "raw_output_tool"
        }
        fn group(&self) -> &'static str {
            "test"
        }
        fn description(&self) -> &'static str {
            "Tool with default return_string (Display)"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn execute(
            &self,
            _args: Self::Args,
            _credentials: Option<&ServiceCredential>,
            _working_dir: Option<&std::path::Path>,
            _ctx: Option<&context::ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Ok("raw\noutput".to_string())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", Tool::description(self))
        }
    }

    #[test]
    fn return_string_default_for_string_is_raw() {
        let content = <DefaultTool as Tool>::return_string(&"hello".to_string());
        assert_eq!(content, "hello");
    }

    #[test]
    fn return_string_default_for_integer_is_plain_number() {
        let content = <RestrictedTool as Tool>::return_string(&42u64);
        assert_eq!(content, "42");
    }

    #[test]
    fn return_string_through_execute_json_text_format() {
        // execute_json with Text format calls T::return_string.
        let tool = RawOutputTool;
        let result = tool
            .execute_json("null", ToolOutputFormat::Text, None, None, None, None)
            .unwrap();
        assert!(!result.is_error, "should succeed");
        assert_eq!(result.content, "raw\noutput");
        assert!(
            result
                .invocation_description
                .contains("Tool with default return_string")
        );
    }

    #[test]
    fn return_string_through_execute_json_json_format() {
        // execute_json with Json format calls serde_json::to_string.
        let tool = RawOutputTool;
        let result = tool
            .execute_json("null", ToolOutputFormat::Json, None, None, None, None)
            .unwrap();
        assert!(!result.is_error, "should succeed");
        assert_eq!(result.content, r#""raw\noutput""#);
    }

    // ── encode_outer tests ──────────────────────────────────────────

    #[test]
    fn encode_outer_ok_ok() {
        let bytes = encode_outer::<String, ToolExecError>(&Ok(Ok("hello".into())));
        let decoded: Result<Result<String, ToolExecError>, ToolError> =
            postcard::from_bytes(&bytes).unwrap();
        assert!(matches!(decoded, Ok(Ok(v)) if v == "hello"));
    }

    #[test]
    fn encode_outer_ok_err() {
        let bytes = encode_outer::<String, ToolExecError>(&Ok(Err(ToolExecError("fail".into()))));
        let decoded: Result<Result<String, ToolExecError>, ToolError> =
            postcard::from_bytes(&bytes).unwrap();
        assert!(matches!(decoded, Ok(Err(e)) if e.to_string() == "fail"));
    }

    #[test]
    fn encode_outer_err_infra() {
        let bytes =
            encode_outer::<String, ToolExecError>(&Err(ToolError::Other("infra fail".into())));
        let decoded: Result<Result<String, ToolExecError>, ToolError> =
            postcard::from_bytes(&bytes).unwrap();
        assert!(matches!(decoded, Err(e) if e.to_string() == "infra fail"));
    }

    // ── EmptyArgs deserialization tests ────────────────────────────

    #[test]
    fn empty_args_from_null() {
        let args: EmptyArgs = serde_json::from_str("null").unwrap();
        let _ = args;
    }

    #[test]
    fn empty_args_from_empty_object() {
        let args: EmptyArgs = serde_json::from_str("{}").unwrap();
        let _ = args;
    }

    #[test]
    fn empty_args_rejects_nonempty_object() {
        let result: Result<EmptyArgs, _> = serde_json::from_str(r#"{"key": "value"}"#);
        assert!(result.is_err());
    }

    #[test]
    fn empty_args_schema_is_empty_object() {
        let schema = serde_json::to_value(schemars::schema_for!(EmptyArgs)).unwrap();
        let schema = sanitize_params_schema(schema);
        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["additionalProperties"],
            serde_json::Value::Bool(false),
            "should forbid extra properties"
        );
    }

    #[test]
    fn describe_invocation_json_uses_tool_description_fallback_on_bad_args() {
        let tool = DefaultTool;
        let wrapper: Box<dyn ToolDyn> = Box::new(tool);
        // () deserializes from null, not from arbitrary strings or maps.
        let desc = wrapper.describe_invocation_json("\"this is a string\"");
        assert_eq!(desc, "A tool with default settings");
    }

    #[test]
    fn describe_invocation_json_returns_description_for_valid_args() {
        let tool = DefaultTool;
        let wrapper: Box<dyn ToolDyn> = Box::new(tool);
        // For type Args = (), valid JSON is "null".
        let desc = wrapper.describe_invocation_json("null");
        assert_eq!(desc, "A tool with default settings.");
    }

    #[test]
    fn describe_invocation_in_tool_output_is_populated_on_success() {
        let tool = DefaultTool;
        let wrapper: Box<dyn ToolDyn> = Box::new(tool);
        let (output_tx, _output_rx) = crossbeam_channel::unbounded();
        let result = wrapper
            .execute_streaming_json(
                "null",
                ToolOutputFormat::Text,
                None,
                None,
                output_tx,
                None,
                None,
            )
            .unwrap();
        assert!(
            !result.invocation_description.is_empty(),
            "invocation_description should be populated: {:?}",
            result.invocation_description,
        );
    }

    #[test]
    fn describe_invocation_in_tool_output_is_populated_on_execute_json() {
        let tool = DefaultTool;
        let wrapper: Box<dyn ToolDyn> = Box::new(tool);
        let result = wrapper
            .execute_json("null", ToolOutputFormat::Text, None, None, None, None)
            .unwrap();
        assert!(
            !result.invocation_description.is_empty(),
            "invocation_description should be populated: {:?}",
            result.invocation_description,
        );
    }

    #[test]
    fn non_streaming_tool_sends_no_chunk() {
        let tool = DefaultTool;
        let wrapper: Box<dyn ToolDyn> = Box::new(tool);
        let (output_tx, output_rx) = crossbeam_channel::unbounded();
        let result = wrapper
            .execute_streaming_json(
                "null",
                ToolOutputFormat::Text,
                None,
                None,
                output_tx,
                None,
                None,
            )
            .unwrap();
        assert!(
            !result.invocation_description.is_empty(),
            "invocation_description should be populated even for non-streaming tools: {:?}",
            result.invocation_description,
        );
        assert!(!result.is_error, "tool should succeed: {}", result.content);
        match output_rx.try_recv() {
            Err(
                crossbeam_channel::TryRecvError::Empty
                | crossbeam_channel::TryRecvError::Disconnected,
            ) => {
                // expected — no chunk sent (channel may already be closed)
            }
            Ok(chunk) => {
                panic!("non-streaming tool should NOT send streaming chunks, got: {chunk:?}");
            }
        }
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1 KiB");
        assert_eq!(human_size(1500), "1.5 KiB");
        assert_eq!(human_size(1024 * 1024), "1 MiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5 MiB");
        assert_eq!(human_size(100 * 1024 * 1024), "100 MiB");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_label_sanitizes_control_chars() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::TempDir::new().expect("temp dir");
        // A symlink whose *target* name contains a literal newline (legal on
        // POSIX) must render escaped so line-oriented output stays intact.
        let target_name = "evil\ntarget.txt";
        std::fs::write(dir.path().join(target_name), "hi").expect("write target");
        symlink(target_name, dir.path().join("link")).expect("symlink");
        let label = symlink_target_label(&dir.path().join("link"));
        assert_eq!(label, "evil\\ntarget.txt");
    }

    // ── the define_tool! arms ────────────────────────────────────────────

    /// A tool declared through the macro's `ctx` form.
    struct CtxArmProbe;

    /// A tool declared through the macro's plain form.
    struct PlainArmProbe;

    /// The `ctx` form's exec fn: it errors when it was not handed a context, so
    /// a macro arm that dropped the context could never pass for a working one.
    fn execute_ctx_probe(
        _args: &EmptyArgs,
        _working_dir: Option<&std::path::Path>,
        ctx: Option<&context::ToolContext>,
    ) -> Result<String, ToolError> {
        ctx.map(|ctx| format!("ctx:{}", ctx.session_id))
            .ok_or_else(|| ToolError::Other("no context".to_string()))
    }

    /// The plain form's exec fn: its signature has no context parameter at all,
    /// and it reads the working directory both forms forward.
    fn execute_plain_probe(
        _args: &EmptyArgs,
        working_dir: Option<&std::path::Path>,
    ) -> Result<String, ToolError> {
        working_dir
            .map(|dir| format!("plain:{}", dir.display()))
            .ok_or_else(|| ToolError::Other("no working dir".to_string()))
    }

    fn describe_probe(_args: &EmptyArgs) -> String {
        "probe".to_string()
    }

    define_tool!(
        ctx CtxArmProbe,
        "_test_ctx_arm",
        "ctx arm probe",
        EmptyArgs,
        execute_ctx_probe,
        "core",
        describe_probe
    );

    define_tool!(
        PlainArmProbe,
        "_test_plain_arm",
        "plain arm probe",
        EmptyArgs,
        execute_plain_probe,
        "core",
        describe_probe
    );

    /// A call context for the probes. They read `session_id` only; the db handle
    /// and command channel exist because `ToolContext` requires them. The
    /// returned temp dir owns the db file's directory for as long as the context
    /// lives, so the caller keeps it in scope.
    fn probe_context(session_id: u64) -> (tempfile::TempDir, context::ToolContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (daemon_tx, _daemon_rx) =
            crossbeam_channel::unbounded::<crate::daemon::DaemonCommand>();
        let db = Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        (dir, context::ToolContext::new(session_id, db, daemon_tx))
    }

    #[test]
    fn define_tool_ctx_arm_forwards_the_call_context() {
        // A tool declared through the ctx form reads its budget or cancel signal
        // inside its exec fn, so that arm must hand the call's context through.
        // The plain arm must keep ignoring one — a tool that never asked for a
        // context cannot start depending on it by accident.
        let (_dir, ctx) = probe_context(7);
        let work = std::path::Path::new("/tmp/probe-workdir");

        assert_eq!(
            Tool::execute(&CtxArmProbe, EmptyArgs {}, None, Some(work), Some(&ctx))
                .expect("the ctx probe succeeds"),
            "ctx:7",
        );
        assert_eq!(
            Tool::execute(&PlainArmProbe, EmptyArgs {}, None, Some(work), Some(&ctx))
                .expect("the plain probe succeeds"),
            "plain:/tmp/probe-workdir",
        );
    }

    #[test]
    fn define_tool_bridges_forward_the_context_only_from_the_ctx_form() {
        // The generated `impl Tool` is one body, so the *bridge* is the only
        // thing deciding whether a call's context reaches the exec fn. Drive the
        // bridges directly with the same exec fns the two forms wire, so that
        // decision is what this test pins: the ctx probe fails without a context
        // (a bridge that dropped it cannot pass for a working one), it is handed
        // exactly the context the caller passed (never a stand-in), and the
        // plain bridge still runs its exec fn when a context is present — it
        // drops the context rather than refusing to run under one.
        //
        // That last assertion is the plain form's real guarantee: its exec fn's
        // signature has nowhere to put a context, so a plain tool wired to the
        // ctx bridge is a compile error, not a runtime surprise. What a
        // regression *can* still get wrong is a bridge that invents a context
        // or rejects a call that has one, which is what is observed here.
        let (_dir, ctx) = probe_context(7);
        let work = std::path::Path::new("/tmp/probe-workdir");

        assert_eq!(
            tool_call::with_ctx(&EmptyArgs {}, Some(work), Some(&ctx), execute_ctx_probe)
                .expect("the ctx probe succeeds with a context"),
            "ctx:7",
        );
        assert!(
            tool_call::with_ctx(&EmptyArgs {}, Some(work), None, execute_ctx_probe).is_err(),
            "the ctx bridge must forward the context it was handed, not supply one",
        );
        assert_eq!(
            tool_call::without_ctx(&EmptyArgs {}, Some(work), Some(&ctx), execute_plain_probe)
                .expect("the plain probe runs even when the call has a context"),
            "plain:/tmp/probe-workdir",
        );
    }
}
