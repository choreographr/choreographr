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
//!
//! The concerns sit one per module beneath this one: `tool` holds the typed and
//! type-erased traits, `output` the values a call hands back, and `registry` the
//! name-keyed collection with its group catalog and policy. This module keeps
//! what every tool module reaches for directly — the `define_tool!` macro and the
//! `without_ctx` helper its expansions call into, [`EmptyArgs`], the error
//! conversions, and the budget/streaming constants the dispatcher and the tools
//! share.

use choreo_keystore::ServiceCredential;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

pub(crate) use choreo_ai_protocols::openai::AllowedCaller;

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

/// The tool-definition macro: the whole `impl Tool` for a tool that returns a
/// `String` and overrides nothing else.
///
/// ```text
/// define_tool!(ReadFile, "read_file", "…", ReadFileArgs, execute_read_file_tool,
///              "core", describe_read_file_invocation);
/// ```
///
/// The six arguments after the struct are the model-facing name and description,
/// the argument type, the exec function, the tool group, and the invocation
/// describer. The impl it generates sets `Return = String` and
/// `Error = ToolExecError`, forwards the call's arguments and working directory
/// to the exec function, and applies the trait's error type to whatever that
/// function returns.
///
/// A generated `execute` is handed the call's `x_credentials` and
/// [`ToolContext`](context::ToolContext) because [`Tool::execute`] requires them,
/// and drops both: [`without_ctx`] is the one place that discards the context, and
/// the exec function's two-parameter signature is what keeps a generated tool from
/// reaching for either. Write `impl Tool` by hand for anything else — a tool that
/// reads the call's [`ToolContext`](context::ToolContext) to bound and stop a child
/// it spawns (its budget or its cancel signal), one that needs the call's
/// credentials, a non-`String` return, or a custom
/// [`output_schema`](Tool::output_schema),
/// [`allowed_callers`](Tool::allowed_callers) or [`budget`](Tool::budget). `GitPush`
/// in `tools/git/push.rs` is the worked example: it declares a budget, so the
/// dispatcher's outer wait and the child its push spawns count down from one
/// ceiling.
macro_rules! define_tool {
    ($struct:ident, $name:literal, $desc:literal, $args_ty:ty,
     $exec_fn:path, $group:literal, $invoke_fn:path) => {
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
                // The exec function is handed the arguments and the working
                // directory only; the trait's error type is applied here, once,
                // to whichever error it returns.
                $crate::tools::without_ctx(&args, working_dir, ctx, $exec_fn).map_err(Into::into)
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

/// Call a [`define_tool!`] exec function, forwarding the call's arguments and
/// working directory and discarding its context.
///
/// The macro hands the exec function over as a value, so the `fn`-pointer
/// parameter here is what type-checks the shape every generated tool's exec
/// function must have: one that wants the call's
/// [`ToolContext`](context::ToolContext) does not fit, and a tool needing it
/// writes `impl Tool` itself. `ctx` is accepted only because [`Tool::execute`] is
/// handed one; nothing in this function can pass it on, which is the property a
/// generated tool depends on.
pub(crate) fn without_ctx<A, E>(
    args: &A,
    working_dir: Option<&Path>,
    _ctx: Option<&context::ToolContext>,
    exec: fn(&A, Option<&Path>) -> Result<String, E>,
) -> Result<String, E> {
    exec(args, working_dir)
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

/// The tool-facing path and size helpers: the one place a model-supplied path
/// becomes a real one, and the one place a path or a byte size is rendered.
pub(crate) mod paths;
pub(crate) use paths::*;

// The sanitization suite, streaming read helpers, and JSON-Schema sanitizers
// were split out of this module to keep it manageable. They are re-exported
// here so every existing `crate::tools::X` reference keeps resolving unchanged.
mod sanitize;
pub(crate) use sanitize::*;
mod schema;
pub(crate) use schema::*;
mod text_stream;
pub(crate) use text_stream::*;

// The traits a tool implements, the values a call hands back, and the registry
// that dispatches them are one concern per module; each is re-exported here so
// `crate::tools::X` stays the one path every tool module and the rest of the
// daemon already uses.
mod output;
pub use output::{PreparedImage, ToolOutput, ToolOutputFormat};
mod registry;
pub use registry::{ToolPolicy, ToolRegistry, static_groups};
pub(crate) use registry::{groups_enum_schema, unknown_group_names};
mod tool;
pub use tool::{Tool, ToolDyn, ToolGroup};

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
///
/// Crate-private: a call's cancel signal is an implementation detail of the
/// tools in this module, not something an embedder drives — a tool's own spawn
/// helper is what waits on it, and `ToolContext::is_cancelled()` is the public
/// question a caller asks instead. The integration suite — the one consumer
/// outside the crate — reaches the pair through the feature-gated `test_support`
/// seam re-exported below.
pub(crate) mod cancel;
/// The one way a tool spawns a subprocess: child hardening, the platform
/// process-tree kill switches, bounded pipe drains, and the wait over
/// done/cancel/deadline (`run_child`).
///
/// Crate-private: spawning a tool child is an implementation detail of the
/// tools in this module, not something an embedder drives. The integration
/// suite — the one consumer outside the crate — reaches the primitive through
/// the feature-gated `test_support` seam re-exported below.
mod child;
/// The integration suite's seam into the parts of the tool stack that are
/// crate-private: the spawn primitive (`run_child`, the spec it takes, the kill
/// policy it arms, the platform helpers a test observes them with), the per-call
/// cancel pair (`cancel_pair`, the `CancelSignal` it returns, and the setter that
/// puts one on a context), and the git group's push, whose kill policy is a value
/// so a case can arm a grace of its own.
///
/// The modules it draws on are crate-private (`child`, `cancel`, `git::push`),
/// and the `pub` items such a module holds are reachable from outside only
/// through an explicit re-export. This one exists only under the crate's
/// `test-utils` feature (its own dev-dependency enables it for test builds) and
/// is hidden from the published docs, the same shape as `vm`'s
/// `format_rust_source_for_test`.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub mod test_support {
    use super::context::ToolContext;

    // The pair is what a case needs to drive a stop through a real call: the
    // signal it installs on the context, and the factory that builds a connected
    // one. `CancelHandle` is deliberately absent — the suite binds it from
    // `cancel_pair`'s tuple rather than naming the type.
    pub use super::cancel::{CancelSignal, cancel_pair};
    pub use super::child::test_support::*;
    // The push spawns the real `git` binary, so its escalation case belongs in
    // the subprocess suite; that case supplies its own grace rather than the git
    // group's production one, which is why this entry point exists at all.
    pub use super::git::push::git_push_with_policy_for_test;

    /// Install one call's cancel signal on a context built for a test.
    ///
    /// [`ToolContext`]'s `cancel` field is crate-private because the signal type
    /// is an implementation detail of the tools in this module, so a case that
    /// wants a real call's stop to reach the tool it drives installs the receiving
    /// half here — the same value the dispatcher's `for_call` puts on the context,
    /// with the case keeping the `CancelHandle` that fires it.
    pub fn install_cancel_signal(ctx: &mut ToolContext, signal: CancelSignal) {
        ctx.cancel = Some(signal);
    }
}

/// The session-level [`ToolContext`](context::ToolContext) and configuration
/// threaded through tool execution.
pub mod context;
/// Bridge a tool call's cancellation state into a `heifer` `DecodeControl` for
/// HEIC decode cancellation.
pub(crate) mod decode_control;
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
/// byte budgeting) and their thin wrappers over `child::run_child`.
///
/// Crate-private for the same reason as `child`: the shell group is one of the
/// tools in this module, and its spawn wrappers hand over the same
/// process-management types that module keeps internal.
pub(crate) mod shell_util;
pub mod subsession;
pub(crate) mod time;
pub(crate) mod vm;
pub(crate) mod x;

#[cfg(test)]
mod tests {
    use super::*;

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

    // ── the define_tool! expansion ───────────────────────────────────────

    /// A tool declared through `define_tool!`, so these tests run against the
    /// `impl Tool` the macro actually generates rather than a stand-in.
    struct MacroProbe;

    /// Its exec fn: the two-parameter shape the macro accepts — the arguments and
    /// the working directory, with no context and no credentials — returning the
    /// directory it was handed, so a generated `execute` that dropped it is
    /// visible in the result.
    fn execute_probe(
        _args: &EmptyArgs,
        working_dir: Option<&std::path::Path>,
    ) -> Result<String, ToolError> {
        working_dir
            .map(|dir| format!("probe:{}", dir.display()))
            .ok_or_else(|| ToolError::Other("no working dir".to_string()))
    }

    fn describe_probe(_args: &EmptyArgs) -> String {
        "probe".to_string()
    }

    define_tool!(
        MacroProbe,
        "_test_define_tool",
        "define_tool probe",
        EmptyArgs,
        execute_probe,
        "core",
        describe_probe
    );

    #[test]
    fn define_tool_forwards_the_arguments_and_the_working_directory() {
        // The generated `execute` must reach the exec fn the macro was handed,
        // with the call's working directory intact, and return what that fn
        // returns. The call's context is `None`, the shape of a direct call; the
        // exec fn's signature has no parameter to receive one, so a generated
        // tool cannot start depending on it.
        let work = std::path::Path::new("/tmp/probe-workdir");
        assert_eq!(
            Tool::execute(&MacroProbe, EmptyArgs {}, None, Some(work), None)
                .expect("the generated execute runs the probe"),
            "probe:/tmp/probe-workdir",
        );
    }
}
