//! The `choreographr` CLI: argument parsing and the process entry point.
//!
//! [`main`] is the binary's entry point — it parses the command line, installs
//! logging, opens the daemon state, and then either runs the server (the
//! default, no-subcommand case) or dispatches one of the offline utility
//! subcommands (`acl-add`, `pubkey`, `migrate`, `mcp`, `db`). The serve flags
//! (base-dir, listeners, log destination, auto-exit) live on the parent command
//! so `choreographr --tcp-addr …` keeps working without a subcommand.
//!
//! Every utility subcommand either prints ONE machine-readable line on stdout
//! (the value) or nothing at all; diagnostics go to stderr through `tracing`, so
//! a shell script can consume stdout directly.
//!
//! The utility implementations live in sibling modules by concern — `acl` for
//! `acl-add`, `db` for the `db` group, `mcp` for the `mcp` group, and `util`
//! for `pubkey` and `migrate` — so this module stays the argument surface and
//! the serve path.

mod acl;
mod db;
mod mcp;
mod util;

use crate::config::{DaemonConfig, load_daemon_config};
use crate::daemon::DaemonState;
use anyhow::Context;
use choreo_proto::socket_path;
use choreo_shared::clap_styles;
use choreo_shared::logging::{ConsoleSink, LogOptions, Verbosity};
use choreo_transport::key::{ensure_transport_keypair, pubkey_base64};
use clap::Parser;
use std::path::PathBuf;
use tracing::info;

#[derive(Parser)]
// `--version`/`-V` reports this crate's CARGO_PKG_VERSION (which the Homebrew
// formula test, installer, and smoke tests rely on) with the release name
// appended via `choreo_shared::release_name` — e.g. `0.2.0 (Lindy)`, or the
// bare version when the name file is empty. See `choreo-shared/release-name.txt`.
// `color` is explicitly `Auto` (clap's default) to document the intent that
// help/error output is colored only when stdout/stderr is a TTY.
#[command(
    name = "choreographr",
    version = choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION")),
    about = "Choreographr AI daemon",
    color = clap::ColorChoice::Auto,
    styles = clap_styles()
)]
struct Cli {
    // Increase logging verbosity (-v debug, -vv trace)
    #[command(flatten)]
    verbosity: Verbosity,

    /// Run the whole instance out of this base directory instead of the
    /// platform defaults: `{base}/config`, `{base}/data`, `{base}/run`
    /// (the socket), and `{base}/log`. Equivalent to exporting
    /// `CHOREOGRAPHR_BASE_DIR`. Global so it works before the CLI, the daemon
    /// (no subcommand), and the utility subcommands alike.
    #[arg(long = "base-dir", value_name = "PATH", global = true)]
    base_dir: Option<PathBuf>,

    /// Cap on the daemon's in-memory database page cache (redb). Accepts a byte
    /// size such as "64MiB" or "512kB" (IEC and SI suffixes); 0 disables the
    /// userspace cache, which is the default. `CHOREOGRAPHR_DB_CACHE_SIZE` is
    /// used when the flag is absent.
    #[arg(long = "db-cache-size", value_name = "SIZE", global = true, value_parser = parse_cache_size)]
    db_cache_size: Option<usize>,

    /// Enable Prometheus metrics HTTP server on this socket address
    /// (e.g. 127.0.0.1:9464).  When absent no metrics server is started.
    ///
    /// Requires the `metrics` cargo feature (off by default; rebuild with
    /// `--features metrics`).  When the binary is built without it, passing
    /// this flag is a startup error rather than a silent no-op.
    #[arg(long = "metrics-addr")]
    metrics_addr: Option<String>,

    /// Enable TCP Noise IK listener on this socket address
    /// (e.g. 0.0.0.0:9443).  When absent no TCP listener is started.
    #[arg(long = "tcp-addr")]
    tcp_addr: Option<String>,

    /// Write the daemon's log file to this path instead of the default
    /// (`{base}/log/daemon-<pid>.log`, else `$XDG_STATE_HOME/choreographr`,
    /// else the platform temp dir). Diagnostics are always ALSO mirrored to
    /// stderr (the console or journald) — this only chooses the file's path;
    /// it never affects RUST_LOG/-v/-q level selection and never mutes the
    /// console. A log file that cannot be created or opened degrades to stderr
    /// (with a warning) rather than preventing the daemon from starting.
    #[arg(long = "log-file")]
    log_file: Option<String>,

    /// Exit automatically when the last client disconnects (used by
    /// chor, which spawns a private daemon); without this flag the
    /// daemon runs until interrupted. A daemon with this flag that has never
    /// had a client still runs forever — there is no idle timeout.
    #[arg(long = "auto-exit")]
    auto_exit: bool,

    /// Optional utility subcommand. When absent (the overwhelmingly common
    /// case) the daemon runs — `choreographr --tcp-addr 0.0.0.0:9443` keeps
    /// working unchanged because the serve flags stay on the parent command.
    #[command(subcommand)]
    command: Option<Command>,
}

/// Utility subcommands. The daemon itself is the default (no subcommand).
#[derive(clap::Subcommand)]
enum Command {
    /// Enroll a client key in the ACL: appends a `[[client]]` entry to
    /// `authorized_clients.toml` under the advisory file lock; a running
    /// daemon hot-reloads it, so the client can connect immediately without
    /// a restart. Works while the daemon is locked and needs no socket.
    AclAdd {
        /// Base64 of the client's 32-byte transport public key — the client
        /// machine prints it with `choreographr pubkey`.
        pubkey: String,
    },
    /// Print this machine's transport public key as base64: one line on stdout,
    /// nothing else. Add it to a daemon's `authorized_clients.toml` (via
    /// `acl-add`) to authorize this client, or compare it against the entry a
    /// `known_servers.toml` pin holds. Read-only: with no identity in the config
    /// dir it reports that instead of generating one.
    Pubkey,
    /// Move an existing platform-default install (config + data) into a base
    /// dir, preserving the instance identity. Requires `--base-dir <PATH>`.
    Migrate {
        /// Move instead of copy (the default copy leaves the old layout in
        /// place, so the migration is reversible).
        #[arg(long = "move")]
        move_: bool,
        /// Report what would be transferred without touching the filesystem.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Merge into a non-empty destination instead of refusing.
        #[arg(long = "force")]
        force: bool,
    },
    /// Manage MCP (Model Context Protocol) servers: list the configured set,
    /// add or remove a server in the user config file, reconnect a running
    /// daemon's server, or reload its configuration over its local socket.
    Mcp {
        #[command(subcommand)]
        command: McpCliCommand,
    },
    /// Inspect or compact the database file offline (the daemon must be stopped).
    Db {
        #[command(subcommand)]
        command: DbCliCommand,
    },
}

/// The `db` subcommand group: offline maintenance on the redb store.
#[derive(clap::Subcommand)]
pub(super) enum DbCliCommand {
    /// Compact the database file, reclaiming free space (the daemon must be stopped).
    Compact {
        /// Which compaction mode to use.
        #[arg(long, value_enum, default_value_t = CompactionModeArg::Balanced)]
        mode: CompactionModeArg,
    },
    /// Report the database's size and per-table row and byte statistics (the daemon must be stopped).
    Stats,
}

/// The `--mode` choice of `db compact`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum CompactionModeArg {
    /// Move pages and truncate the free tail; keeps page contents.
    Balanced,
    /// Also pack entries into fewer pages (worth it for many small rows).
    Maximum,
}

impl CompactionModeArg {
    /// The lowercase name used in the compact report and in logs.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Maximum => "maximum",
        }
    }
}

impl From<CompactionModeArg> for redb::CompactionMode {
    fn from(mode: CompactionModeArg) -> Self {
        match mode {
            CompactionModeArg::Balanced => redb::CompactionMode::Balanced,
            CompactionModeArg::Maximum => redb::CompactionMode::Maximum,
        }
    }
}

/// The `mcp` subcommand group.
#[derive(clap::Subcommand)]
enum McpCliCommand {
    /// List the configured MCP servers (user + project layers). Offline — no
    /// daemon connection; tool counts are unknown without one.
    List,
    /// Add a server to the daemon-tier config file (`mcp.json`).
    Add {
        /// The server's slug (its config key and tool-name prefix).
        slug: String,
        /// The executable to launch (stdio transport).
        #[arg(long = "command", value_name = "CMD")]
        command: String,
        /// Arguments for the command, space-separated after `--args`.
        #[arg(long = "args", value_name = "ARG", num_args = 1.., allow_hyphen_values = true)]
        args: Vec<String>,
        /// Overwrite an existing entry for the same slug.
        #[arg(long = "force")]
        force: bool,
    },
    /// Remove a server from the user config file.
    Remove {
        /// The server's slug.
        slug: String,
    },
    /// Reconnect one MCP server on a running daemon over its local socket.
    Reconnect {
        /// The server's slug.
        slug: String,
    },
    /// Reload the MCP configuration on a running daemon over its local socket:
    /// re-read the daemon-tier `mcp.json` and the active session's project
    /// `.mcp.json`, connect added servers, disconnect removed ones, and
    /// reconnect changed ones — no restart.
    Reload,
}

const DEFAULT_MAX_TURNS: u32 = 0;

/// Resolve the tool-loop iteration limit.
///
/// Resolution chain: `CHOREOGRAPHR_MAX_TURNS` env var → `config.toml` → default 0 (unlimited).
/// A value of `0` means *unlimited* — the agent loop will run until the
/// model produces a final answer, is cancelled, or hits an error.
///
/// The already-loaded `[config.toml]` is passed in (the CLI loads it once and
/// also reads its `[cache_warming]` table) rather than re-reading the file here.
///
/// A `CHOREOGRAPHR_MAX_TURNS` that is set but not a valid `u32` is a
/// configuration error: failing startup beats silently running unbounded.
fn resolve_max_turns(config: &DaemonConfig) -> anyhow::Result<u32> {
    match std::env::var("CHOREOGRAPHR_MAX_TURNS") {
        Ok(val) => return parse_max_turns_env(&val),
        Err(std::env::VarError::NotPresent) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "failed to read CHOREOGRAPHR_MAX_TURNS: {e}"
            ));
        }
    }
    if let Some(n) = config.max_turns {
        return Ok(n);
    }
    Ok(DEFAULT_MAX_TURNS)
}

/// Parse the `CHOREOGRAPHR_MAX_TURNS` value. Kept as a pure function so the
/// parsing behavior is unit-testable without touching process-global env.
///
/// # Errors
///
/// Returns Err if the value is not a valid `u32`.
fn parse_max_turns_env(val: &str) -> anyhow::Result<u32> {
    val.parse::<u32>()
        .map_err(|e| anyhow::anyhow!("CHOREOGRAPHR_MAX_TURNS={val:?} is not a valid u32: {e}"))
}

/// Parse a `--db-cache-size` value: a byte size such as `64MiB` or `512kB`.
///
/// The shared quantity parser owns the grammar (bare bytes, decimal SI and IEC
/// binary suffixes, case-insensitive, optional space), so the flag accepts the
/// same forms as every other byte setting in the workspace; only the `usize`
/// conversion is ours.
///
/// # Errors
///
/// Returns the text clap shows when the value is not a byte size or exceeds
/// `usize` on this platform, naming the forms that are accepted.
fn parse_cache_size(s: &str) -> Result<usize, String> {
    const ACCEPTED: &str = "expected a byte size such as \"64MiB\" or \"512kB\"; \
                          IEC (KiB/MiB/GiB) and SI (kB/MB/GB) suffixes are accepted, 0 disables the cache";
    let bytes = choreo_shared::quantity::parse_bytes(s)
        .map_err(|e| format!("invalid database cache size {s:?}: {e}; {ACCEPTED}"))?;
    usize::try_from(bytes)
        .map_err(|_| format!("database cache size {s:?} is too large for this platform"))
}

/// Parse the `CHOREOGRAPHR_DB_CACHE_SIZE` value with the same grammar as the
/// flag. Kept pure so the env handling is unit-testable without touching
/// process-global state.
///
/// # Errors
///
/// Returns Err naming the variable and the parse error when the value is not a
/// byte size or does not fit `usize`.
fn parse_db_cache_size_env(val: &str) -> anyhow::Result<usize> {
    let bytes = choreo_shared::quantity::parse_bytes(val).map_err(|e| {
        anyhow::anyhow!("CHOREOGRAPHR_DB_CACHE_SIZE={val:?} is not a valid byte size: {e}")
    })?;
    usize::try_from(bytes).map_err(|_| {
        anyhow::anyhow!("CHOREOGRAPHR_DB_CACHE_SIZE={val:?} is too large for this platform")
    })
}

/// Resolve the database page-cache budget: `--db-cache-size` → environment →
/// default.
///
/// The flag wins over the environment (a command-line override beats an
/// inherited setting); `env` is the raw `CHOREOGRAPHR_DB_CACHE_SIZE` value when
/// set; with neither, the daemon's [`crate::db::DEFAULT_DB_CACHE_SIZE`] applies.
///
/// # Errors
///
/// Returns Err when an environment value is present but not a valid byte size —
/// a configured cap that silently fell back to the default would hide a typo.
fn resolve_db_cache_size(flag: Option<usize>, env: Option<&str>) -> anyhow::Result<usize> {
    if let Some(bytes) = flag {
        return Ok(bytes);
    }
    if let Some(raw) = env {
        return parse_db_cache_size_env(raw);
    }
    Ok(crate::db::DEFAULT_DB_CACHE_SIZE)
}

/// Resolve the page-cache budget from the flag and the process environment,
/// attaching the command-level context. Shared by the serve path and the `db`
/// subcommand group so the two cannot diverge.
fn resolve_db_cache_size_for_cli(flag: Option<usize>) -> anyhow::Result<usize> {
    resolve_db_cache_size(
        flag,
        std::env::var("CHOREOGRAPHR_DB_CACHE_SIZE").ok().as_deref(),
    )
    .context("failed to resolve the database page-cache budget")
}

/// Daemon entry point: parse CLI args, initialize logging, and run the
/// daemon.
///
/// # Errors
///
/// Returns Err if argument parsing, config loading, daemon startup, or the
/// run loop fails; the error is reported to stderr before exit.
pub fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Apply the `--base-dir` override FIRST: it must be in the environment
    // before any path (the log file, config.toml, the DB, the keystore, the
    // socket) is resolved. Single-threaded here, so the contained `set_var` is
    // sound.
    choreo_shared::paths::set_base_dir_from_cli(cli.base_dir.clone());

    // Logging init happens HERE — before any subcommand/state work — because
    // everything after it wants to log. The shared initializer writes a
    // hardened, pid-keyed file (`{base}/log/daemon-<pid>.log` under a base,
    // else the XDG state dir, else the platform temp dir) AND mirrors every
    // event to stderr unconditionally, so a `--base-dir` (or any file sink)
    // never silences the console or the platform log (journald/launchd).
    // `--log-file` chooses the file's path only. A file that cannot be opened
    // is never fatal: the daemon degrades to the stderr sink (with a warning)
    // rather than refusing to start, so an unwritable log directory — a
    // read-only `$XDG_STATE_HOME`, a bare container — cannot take the daemon
    // down. Diagnostics are never a startup precondition.
    let _ = choreo_shared::logging::init(LogOptions {
        binary: "daemon",
        verbosity: cli.verbosity,
        log_file: cli.log_file.as_deref(),
        console: ConsoleSink::Stderr,
        with_target: true,
        extra_directives: &[],
    });

    // Utility subcommands exit early — they are one-shot file operations and
    // never touch the providers or listeners below. The page-cache budget is
    // resolved only where the store is opened (the `db` group here, the serve
    // path below), so a malformed environment value cannot break a command
    // that never touches the database.
    match &cli.command {
        Some(Command::AclAdd { pubkey }) => {
            let path = choreo_keystore::paths::authorized_clients_path()
                .context("failed to resolve authorized_clients path")?;
            let count = acl::acl_add_to(&path, pubkey)?;
            println!("client key authorized ({count} client(s) now trusted)");
            return Ok(());
        }
        Some(Command::Pubkey) => {
            // Exactly one line on stdout — the value, nothing else — so a shell
            // script can capture it without filtering. Diagnostics travel on
            // stderr through tracing.
            println!("{}", util::pubkey_value()?);
            return Ok(());
        }
        Some(Command::Migrate {
            move_,
            dry_run,
            force,
        }) => return util::run_migrate(*move_, *dry_run, *force),
        Some(Command::Mcp { command }) => {
            return mcp::run_mcp_cli(command);
        }
        Some(Command::Db { command }) => {
            let db_cache_size = resolve_db_cache_size_for_cli(cli.db_cache_size)?;
            return db::run_db_cli(command, db_cache_size);
        }
        None => {}
    }

    // Serve path: resolve the redb page-cache budget now that every utility
    // subcommand has already returned. A malformed environment value is a hard
    // error here, not a silent fallback.
    let db_cache_size = resolve_db_cache_size_for_cli(cli.db_cache_size)?;

    // Serve path only: a fresh empty base that shadows an existing install is
    // almost certainly a mistake (a silent identity reset), so warn loudly
    // before opening state.
    choreo_shared::paths::warn_if_base_shadows_legacy_install();

    // The blockchain tools (EVM/Substrate) run on a tokio sidecar runtime owned
    // by the `choreo-blockchain` crate. Initialize it once at startup when the
    // `blockchain` feature is enabled (off by default); without the feature the
    // tools — and tokio itself — are compiled out entirely.
    #[cfg(feature = "blockchain")]
    choreo_blockchain::runtime::init()
        .map_err(|e| anyhow::anyhow!("failed to initialize blockchain tokio runtime: {e}"))?;

    // The Choreographr Coordination Platform tools also run on a tokio sidecar
    // runtime (owned by the `choreo-content` crate) used only for signed chain
    // writes via subxt. Initialize it once at startup when the `content`
    // feature is enabled (off by default); without the feature the tools — and
    // the sidecar — are compiled out entirely. A failure is NOT fatal: read
    // tools and IPFS/indexer still work, while content write tools would be unavailable
    // until the sidecar can be built.
    #[cfg(feature = "content")]
    match choreo_content::init() {
        Ok(()) => {}
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to initialize the coordination platform tokio runtime; \
                 content write tools will be unavailable"
            );
        }
    }

    // The state construction (DB open/migrate/backup dance, tombstone purge,
    // session index, accounts, tool registry, MCP) lives in
    // `DaemonState::open` so the embedded daemon can share the exact same
    // sequence. The CLI supplies the standard paths and the unrestricted tool
    // policy, so its behavior is unchanged.
    //
    // The daemon-level config.toml is loaded ONCE here: its `max_turns` feeds
    // the loop limit and its `[cache_warming]` table rides on `DaemonState` so
    // `spawn_session` resolves each session's warm policy without re-reading
    // the file. A read/parse error logs and falls back to defaults, matching
    // `load_daemon_config`'s tolerant contract elsewhere.
    let daemon_config = match load_daemon_config() {
        Ok(config) => config,
        Err(e) => {
            tracing::warn!(error = %e, "failed to load config.toml; using defaults");
            DaemonConfig::default()
        }
    };
    let max_turns =
        resolve_max_turns(&daemon_config).context("failed to resolve tool-loop iteration limit")?;
    info!(max_turns, "tool loop iteration limit");
    info!(db_cache_size, "database page cache cap");
    // The release name (choreo-shared/release-name.txt) is part of the startup
    // banner alongside the crate version, so logs identify the exact series.
    info!(
        version = %choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION")),
        "choreographr starting (locked)"
    );

    let state = DaemonState::open(crate::daemon::OpenOptions {
        db_path: crate::db::db_path().context("failed to resolve database path")?,
        db_cache_size,
        accounts_path: crate::accounts::accounts_config_path()
            .context("failed to resolve accounts config path")?,
        catalog_paths: crate::catalog::CatalogPaths::from_dirs(),
        tool_policy: crate::tools::ToolPolicy::Full,
        max_turns,
        cache_warming: daemon_config.cache_warming,
        // Desktop CLI: no platform-native tool host exists in this process.
        platform_tool_bridge: None,
    })
    .context("failed to open daemon state")?;

    // Load or generate the transport keypair for Noise IK.
    let (transport_sk, transport_pk) =
        ensure_transport_keypair().context("failed to load/generate transport keypair")?;
    // The public half is not secret, and operators need it to enroll a client
    // (`acl-add`) and to check a client's `known_servers.toml` pin — so it is
    // logged ONCE here, at startup, rather than per connection. The secret never
    // reaches a log line.
    info!(
        pubkey = %pubkey_base64(&transport_pk),
        "transport public key"
    );

    // Load the ACL of authorized client public keys.
    let acl_path = choreo_keystore::paths::authorized_clients_path()
        .context("failed to resolve authorized_clients path")?;
    let acl = crate::server::acl::SharedAcl::load(&acl_path);

    let socket_path = socket_path();
    crate::run_server(
        &socket_path,
        state,
        cli.metrics_addr.as_ref(),
        cli.tcp_addr.as_ref(),
        transport_sk,
        &acl,
        cli.auto_exit,
        // The CLI binds a fixed, operator-chosen port, so it never needs the
        // bound address reported back.
        None,
    )
    .context("failed to run server")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_db_cache_size_with_iec_and_si_suffixes() {
        let cli = Cli::try_parse_from(["choreographr", "--db-cache-size", "64MiB"]).unwrap();
        assert_eq!(cli.db_cache_size, Some(67_108_864));

        let cli = Cli::try_parse_from(["choreographr", "--db-cache-size", "512kB"]).unwrap();
        assert_eq!(cli.db_cache_size, Some(512_000));

        // The flag is global, so it also reaches `choreographr db stats`.
        let cli =
            Cli::try_parse_from(["choreographr", "db", "stats", "--db-cache-size", "0"]).unwrap();
        assert_eq!(cli.db_cache_size, Some(0));
    }

    #[test]
    fn cli_rejects_an_unparseable_db_cache_size() {
        assert!(Cli::try_parse_from(["choreographr", "--db-cache-size", "lots"]).is_err());
    }

    #[test]
    fn cli_parses_db_compact_and_stats() {
        let cli = Cli::try_parse_from(["choreographr", "db", "compact"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Db {
                command: DbCliCommand::Compact {
                    mode: CompactionModeArg::Balanced
                }
            })
        ));

        let cli =
            Cli::try_parse_from(["choreographr", "db", "compact", "--mode", "maximum"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Db {
                command: DbCliCommand::Compact {
                    mode: CompactionModeArg::Maximum
                }
            })
        ));

        let cli = Cli::try_parse_from(["choreographr", "db", "stats"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Db {
                command: DbCliCommand::Stats
            })
        ));
    }

    #[test]
    fn resolve_db_cache_size_prefers_the_flag_over_the_env() {
        let resolved = resolve_db_cache_size(Some(1024), Some("1GiB")).unwrap();
        assert_eq!(resolved, 1024);
    }

    #[test]
    fn resolve_db_cache_size_uses_the_env_when_the_flag_is_absent() {
        let resolved = resolve_db_cache_size(None, Some("1GiB")).unwrap();
        assert_eq!(resolved, 1_073_741_824);
    }

    #[test]
    fn resolve_db_cache_size_rejects_an_invalid_env_value() {
        let err = resolve_db_cache_size(None, Some("many")).unwrap_err();
        assert!(
            err.to_string().contains("CHOREOGRAPHR_DB_CACHE_SIZE"),
            "{err}"
        );
    }

    #[test]
    fn resolve_db_cache_size_falls_back_to_the_default() {
        assert_eq!(
            resolve_db_cache_size(None, None).unwrap(),
            crate::db::DEFAULT_DB_CACHE_SIZE
        );
    }

    /// The default disables redb's userspace page cache: the daemon's reads are
    /// one-shot and its turns live in `SessionState` once loaded, so the cache
    /// would retain pages the process does not re-read — and the OS page cache
    /// already holds the file. Pin it so raising the default is a deliberate
    /// decision rather than an accidental one.
    #[test]
    fn the_default_db_cache_size_disables_the_cache() {
        assert_eq!(crate::db::DEFAULT_DB_CACHE_SIZE, 0);
    }

    #[test]
    fn parse_max_turns_env_accepts_positive() {
        assert_eq!(parse_max_turns_env("42").unwrap(), 42);
    }

    #[test]
    fn parse_max_turns_env_accepts_zero() {
        assert_eq!(parse_max_turns_env("0").unwrap(), 0);
    }

    #[test]
    fn parse_max_turns_env_rejects_non_numeric() {
        assert!(parse_max_turns_env("abc").is_err());
    }

    #[test]
    fn parse_max_turns_env_rejects_negative() {
        assert!(parse_max_turns_env("-5").is_err());
    }

    #[test]
    fn parse_max_turns_env_rejects_empty() {
        assert!(parse_max_turns_env("").is_err());
    }

    /// `--version` is handled by clap before any real arg parsing: it exits
    /// with a `DisplayVersion` error whose message is the version string.
    /// Assert both so the flag stays wired to `CARGO_PKG_VERSION` (it breaks
    /// silently if the derive attribute loses the bare `version` marker).
    #[test]
    fn version_flag_displays_package_version() {
        // clap returns the version as a `DisplayVersion` error instead of a
        // value; match it out by hand (Cli doesn't derive Debug, so
        // `unwrap_err()`'s Debug bound doesn't apply).
        let Err(err) = Cli::try_parse_from(["choreographr", "--version"]) else {
            panic!("--version should short-circuit before arg validation")
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
        // And the release name (from choreo-shared/release-name.txt) rides along.
        let expected = choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION"));
        assert!(err.to_string().contains(&expected));
    }
}
