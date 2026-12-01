//! The look-up side of the tool system: the name-keyed [`ToolRegistry`] that owns
//! every type-erased handler, the [`ToolPolicy`] that decides which groups a
//! build registers at all, and the group catalog a registry advertises
//! ([`static_groups`], plus the protected and dynamic groups layered on top).
//!
//! Registration is the policy boundary: a tool filtered out at registration time
//! is never constructed, so no prompt or persisted group name can reach it. What
//! a call hands back lives in `output`; the traits a tool implements live in
//! `tool`.

use choreo_ai_protocols::ChatToolCall;
use choreo_ai_protocols::openai::ChatToolDefinition;
use choreo_keystore::ServiceCredential;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::context;
use super::error::ToolError;
use super::ios_bridge::IosToolBridge;
use super::output::{PreparedImage, ToolOutput, ToolOutputFormat};
use super::tool::{Tool, ToolDyn, ToolGroup};
use super::{ToolBudget, encode_outer};

// The tool modules a registry registers from. Each is named rather than imported
// type-by-type so the registration list below reads as the catalog it is.
#[cfg(feature = "content")]
use super::content;
#[cfg(feature = "pdf")]
use super::pdf;
use super::{
    admin, db, exec, find, fish, fs, git, grep, http, image, image_edit, image_gen, ios,
    load_tools, nu, random, read_file, read_image, retrieve_webpage, series, session_inspect,
    set_session_title, set_working_dir, sh, shell_util, subsession, time, unload_tools, vm, x,
};
#[cfg(feature = "blockchain")]
use super::{evm, subxt};
// Registered only on Windows (`new_for_policy`), so the module is imported only
// there; everywhere else the import would be dead.
#[cfg(target_os = "windows")]
use super::powershell;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::AllowedCaller;
    use crate::tools::DEFAULT_TOOL_BUDGET;
    use crate::tools::tool::tests::DefaultTool;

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
}
