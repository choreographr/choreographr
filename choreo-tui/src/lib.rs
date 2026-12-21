//! Terminal user interface for the Choreographr daemon.
//!
//! `choreo-tui` renders an interactive chat client over `ratatui`/`crossterm`
//! on top of `choreo-client-core`'s daemon connection. All of the TUI's logic
//! lives in this library crate; the shipped `choreo-tui` binary (`src/main.rs`)
//! is a thin wrapper that calls [`main`], so the connection and session logic
//! stays unit-testable without a real terminal.
//!
//! The public surface is intentionally small: the entry point ([`main`]), the
//! background image-encoding [`image_worker`], the [`RenderedImage`] model
//! shared with the render path, its [`IMAGE_RESIZE`] filter, and
//! [`build_picker`]. Everything else — rendering, selection, syntax
//! highlighting, connection handling, and all direct-to-stdout terminal OSC
//! emission (the crate-private `terminal` module) — is crate-private.

// `pub`: the poll/dial helpers are exercised from tests/it/autostart_poll.rs
// (the integration suite — real waits and real sockets must not live in the
// unit-test module per AGENTS.md), which needs cross-crate visibility.
// `#[doc(hidden)]`: it is an implementation detail, not part of the public
// API contract — the re-exports exist only for that test target.
#[doc(hidden)]
pub mod autostart;

// `pub`: the hosting-workspace-manager reporter's command-line shape is
// exercised end-to-end from tests/it/host_report.rs (it spawns a stand-in host
// binary and reads what it recorded, so it belongs in the integration suite per
// AGENTS.md), which needs cross-crate visibility. `#[doc(hidden)]`: an
// implementation detail, not part of the public API contract.
#[doc(hidden)]
pub use state::host_report;
mod backend;
mod cache;
mod connection;
mod diff_render;
mod markdown_render;
mod render;
mod scrollbar;
mod selection;
mod state;
mod syntax;
mod terminal;
mod text_filter;

pub use choreo_client_core::{ClientError, Command, is_command_line, parse_input_line};
pub use choreo_markdown::{
    ListItem, MarkdownAlignment, MarkdownBlock, MarkdownDocument, MarkdownInline,
};
use choreo_proto::ImageMetadata;
use image::imageops::FilterType;
use ratatui::layout::Size;
#[cfg(not(target_os = "android"))]
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::{Resize, picker::Picker, protocol::StatefulProtocol};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Resize filter used for all image rendering and encoding jobs.
pub const IMAGE_RESIZE: Resize = Resize::Scale(Some(FilterType::Lanczos3));

pub use crate::image_worker::ImageId;
use crate::image_worker::ImageResult;

/// A rendered (or pending) image in the chat history.
///
/// Raw image bytes are stored behind an `Arc` so the same data can be sent
/// to the background worker thread for encoding at multiple sizes (inline
/// and fullscreen) without a deep copy of the byte buffer.
pub struct RenderedImage {
    /// Source image metadata (mime type, declared dimensions, alt text).
    pub metadata: ImageMetadata,
    /// Raw image bytes (SVG or raster).  Kept permanently so the image
    /// can be re-encoded at any display resolution via the worker thread.
    /// Shared via `Arc` to avoid cloning the buffer when submitting jobs.
    pub data: Arc<[u8]>,
    /// Encoded terminal protocols keyed by terminal cell size.
    /// Both inline and fullscreen encodings coexist so toggling between
    /// them is a hashmap lookup — no re-encoding needed.
    pub protocols: HashMap<Size, StatefulProtocol>,
    /// Sizes for which encoding previously failed.
    /// The render path will not re-submit jobs for these sizes.
    pub failed_sizes: HashSet<Size>,
    /// Job ID of a currently-pending encoding request, or `None` when
    /// no encoding is in flight (idle or cached).
    pub pending_job: Option<ImageId>,
    /// True while an on-demand `ClientMessageType::GetImage` for this image is in
    /// flight (bytes stripped from the turn snapshot, protocol v6). Dedupes
    /// the fetch so the per-frame render path cannot re-request the same image
    /// while a reply is pending.
    pub fetching: bool,
    /// True once a fetch came back `None` (not found — deleted/evicted). The
    /// render path then stops re-requesting, so a missing image cannot spin a
    /// fetch every frame; it renders as an empty placeholder.
    pub fetch_failed: bool,
}

impl RenderedImage {
    /// Create a placeholder image.  The render path will submit an encoding
    /// job to the background worker when the image becomes visible — no job
    /// is enqueued here so there is nothing to cancel.
    #[must_use]
    pub fn new_placeholder(metadata: ImageMetadata, data: Arc<[u8]>) -> Self {
        RenderedImage {
            metadata,
            data,
            protocols: HashMap::new(),
            failed_sizes: HashSet::new(),
            pending_job: None,
            fetching: false,
            fetch_failed: false,
        }
    }

    /// Apply a completed [`ImageResult`].
    ///
    /// On success the encoded protocol is inserted into the cache keyed by
    /// its cell size — old entries at other sizes are preserved so that
    /// switching between inline and fullscreen never requires re-encoding.
    /// On failure the size is recorded in `failed_sizes` so the render path
    /// does not re-submit a job for that size every frame, but other sizes
    /// remain eligible.
    pub fn apply_result(&mut self, result: ImageResult) {
        if let Some(protocol) = result.protocol {
            self.protocols.insert(result.cell_size, protocol);
        } else {
            self.failed_sizes.insert(result.cell_size);
        }
        self.pending_job = None;
    }
}

/// Options for [`Picker::from_query_stdio_with_options`].
///
/// On non-Windows this opts into Kitty's POSIX shared-memory-object (SMO)
/// image transmission by supplying a fresh `/rtui-…` object name for the
/// probe. The probe is harmless on terminals that do not answer it: the
/// [`Picker`] only enables the shared-memory path when the terminal proves
/// support with an `OK` reply, and where it does, Kitty transmits through a
/// shared-memory object instead of inline base64.
///
/// `stdio` stays `None` so the probe uses stdin/stdout as usual and the event
/// loop keeps reading stdin. On Windows no SMO capability can be reported, so
/// the defaults are used.
///
/// Android has no `ratatui-image` options struct: the Termux build pins the
/// dependency to 11.x because 12's Kitty protocol imports `rustix::shm`, which
/// rustix omits on Android (see `Cargo.toml`).
#[cfg(not(target_os = "android"))]
fn query_stdio_options() -> QueryStdioOptions {
    #[cfg(not(windows))]
    {
        QueryStdioOptions {
            kitty_shared_memory_object: QueryStdioOptions::probe_kitty_smo(),
            ..QueryStdioOptions::default()
        }
    }
    #[cfg(windows)]
    {
        QueryStdioOptions::default()
    }
}

/// Build the terminal image picker, probing the terminal's graphics
/// capabilities and falling back to half-block rendering when the query fails
/// (for example, when stdout is not a TTY).
///
/// Off Android the probe runs with `query_stdio_options`, which on non-Windows
/// opts into Kitty shared-memory transmission; the picker enables that path
/// only when the terminal answers the SMO probe with `OK`. On Android the
/// `ratatui-image` 11 dependency predates the options struct, so the default
/// query is used.
#[must_use]
pub fn build_picker() -> Picker {
    #[cfg(not(target_os = "android"))]
    {
        Picker::from_query_stdio_with_options(query_stdio_options())
            .unwrap_or_else(|_| Picker::halfblocks())
    }
    #[cfg(target_os = "android")]
    {
        Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks())
    }
}

pub mod image_worker;

use choreo_proto::ProtoError;

/// The quit message to print after the TUI exits with a connection error.
/// The only case that needs special wording is a protocol-version mismatch:
/// the daemon and the TUI were built against incompatible wire protocol
/// versions, and the actionable fix is restarting the daemon (an older build
/// is still running). Everything else keeps the generic `{error}` rendering.
pub(crate) fn connection_quit_message(error: &ClientError) -> String {
    match error {
        ClientError::Proto(ProtoError::UnsupportedVersion { .. }) => {
            "connection to the daemon failed: the daemon's protocol version is incompatible — \
             restart the daemon (it may be an older build)"
                .to_string()
        }
        _ => format!("connection to the daemon failed: {error}"),
    }
}

use anyhow::Context;
use choreo_shared::clap_styles;
use choreo_shared::logging::{ConsoleSink, LogOptions, Verbosity};
use clap::Parser;

#[derive(Parser)]
// `--version` prints the crate version (CARGO_PKG_VERSION) with the release
// name appended via `choreo_shared::release_name` — e.g. `0.2.0 (Lindy)`, or the
// bare version when the name file is empty. clap handles it before the app
// starts, so it works headless too.
// `color` is explicitly `Auto` (clap's default) to document the intent that
// help/error output is colored only when stdout/stderr is a TTY.
#[command(
    name = "choreo-tui",
    version = choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION")),
    about = "Choreographr terminal UI",
    color = clap::ColorChoice::Auto,
    styles = clap_styles()
)]
struct Cli {
    // Increase logging verbosity (-v debug, -vv trace)
    #[command(flatten)]
    verbosity: Verbosity,

    /// Run the instance out of this base directory instead of the platform
    /// defaults: `{base}/config`, `{base}/data`, `{base}/run` (the socket),
    /// and `{base}/log`. Equivalent to exporting `CHOREOGRAPHR_BASE_DIR`; the
    /// TUI-spawned daemon inherits it.
    #[arg(long = "base-dir", value_name = "PATH")]
    base_dir: Option<std::path::PathBuf>,

    /// Write the TUI's log file to this path instead of the default
    /// (`{base}/log/tui-<pid>.log`, else `$XDG_STATE_HOME/choreographr`, else
    /// the platform temp dir). The TUI owns the terminal, so it never mirrors
    /// to stderr — diagnostics are read from this file. This only chooses the
    /// path; it never affects RUST_LOG/-v/-q level selection.
    #[arg(long = "log-file")]
    log_file: Option<String>,

    /// Connect via TCP/Noise IK at this address (e.g. 127.0.0.1:9443)
    #[arg(long = "tcp-addr")]
    tcp_addr: Option<String>,

    /// The server's Noise IK transport public key as one base64 string (a
    /// 32-byte X25519 key; `choreographr pubkey` on the server prints exactly
    /// this value). Used directly for the IK connection. Without it, a
    /// `--tcp-addr` connection pins the key from `known_servers.toml`.
    #[arg(long = "server-pubkey")]
    server_pubkey: Option<String>,

    /// Pre-approve the server's transport public key for first contact
    /// (headless mode): the base64 value — with or without surrounding
    /// whitespace, but case-EXACT — must match the key the daemon presents
    /// during the XX probe. Copy it from `choreographr pubkey` on the daemon
    /// operator's machine. Ignored when --server-pubkey is given.
    #[arg(long = "trust-pubkey")]
    trust_pubkey: Option<String>,

    /// Open this session id at startup instead of waiting for one to be picked.
    /// Equivalent to running `/session switch <id>` once the initial session
    /// list has loaded.
    #[arg(long = "attach", value_name = "SESSION_ID")]
    attach: Option<u64>,
}

/// Resolve the connection mode for a TCP address, implementing the trust
/// flow. Resolution order:
///
/// 1. explicit `--server-pubkey` base64 — operator-provided pin, used directly
///    (IK against it; this is the original out-of-band mechanism and wins
///    over everything);
/// 2. a pin in `known_servers.toml` — IK against the pinned key, with the
///    loud re-pair guidance on handshake failure (`TcpPinned`);
/// 3. otherwise FIRST CONTACT: probe the daemon's key with the Noise XX
///    handshake and require the human to confirm its base64 public key (either
///    `expected_pubkey` for headless use, or an interactive y/N prompt
///    — this runs in `main()` while the terminal is still in cooked mode, so
///    the prompt is a plain stdout/stdin exchange, no TUI involved) before
///    pinning and connecting.
///
/// This runs BEFORE the TUI starts, so no `Unlock` — which carries the
/// daemon's private key — can ever flow over an unconfirmed channel.
///
/// Every TCP path here ALSO ends with an authorization preflight
/// ([`preflight_daemon_authorization`]): a full Noise IK handshake that the
/// daemon's ACL judges. This is what DENIES the TUI from starting when this
/// client's key is not enrolled — the XX probe used for first contact CANNOT
/// detect that (its handshake completes client-side before the daemon's ACL
/// check runs), so without the preflight an un-enrolled client used to get
/// all the way into the TUI and only fail later with a cryptic I/O error.
fn resolve_connect_mode(
    addr: &str,
    server_pubkey: Option<&str>,
    expected_pubkey: Option<&str>,
) -> anyhow::Result<choreo_client_core::ConnectionMode> {
    use choreo_client_core::ConnectionMode;

    // 1. Explicit operator-provided key wins over the store.
    if let Some(value) = server_pubkey {
        let pk = choreo_client_core::parse_pubkey_base64(value)
            .context("invalid --server-pubkey: expected 32 bytes as base64")?;
        tracing::info!(addr, "using explicitly provided server public key");
        preflight_daemon_authorization(addr, &pk)?;
        return Ok(ConnectionMode::Tcp {
            addr: addr.to_string(),
            server_pk: pk,
        });
    }

    // 2. A pinned key from a previous confirmed first contact.
    let mut known = choreo_client_core::KnownServers::load()?;
    if let Some(pk) = known.lookup(addr)? {
        tracing::info!(
            addr,
            pubkey = %choreo_client_core::pubkey_base64(&pk),
            "connecting with pinned server key"
        );
        preflight_daemon_authorization(addr, &pk)?;
        return Ok(ConnectionMode::TcpPinned(addr.to_string()));
    }

    // 3. First contact: learn the key, confirm its base64, pin.
    let learned = choreo_client_core::probe_server_key(addr)
        .context("first-contact probe failed (is the daemon running with --tcp-addr, and is this client's key enrolled in its ACL?)")?;
    let pk_b64 = choreo_client_core::pubkey_base64(&learned);

    let confirmed = if let Some(expected) = expected_pubkey {
        // Headless: confirm against the pre-approved key. The comparison is on
        // the KEY, not on its text, so any rendering of the real key confirms
        // while a value that is not a key is refused with its parse error
        // instead of a spurious mismatch (see `trusted_pubkey`).
        let expected_pk = trusted_pubkey(expected)?;
        let matches = expected_pk == learned;
        if !matches {
            tracing::error!(
                addr,
                expected = %choreo_client_core::pubkey_base64(&expected_pk),
                actual = %pk_b64,
                "--trust-pubkey does not match the server's key"
            );
        }
        matches
    } else {
        // Interactive: ask the human. The daemon operator should have sent
        // this public key out-of-band in the enrollment conversation.
        let mut stdin = std::io::stdin().lock();
        let mut stdout = std::io::stdout();
        confirm_first_contact(addr, &pk_b64, &mut stdin, &mut stdout)?
    };

    if !confirmed {
        anyhow::bail!(
            "first contact with {addr} not confirmed — refusing to connect; \
             verify the server's public key with its operator and retry"
        );
    }

    known
        .pin(addr, &learned)
        .context("failed to persist the confirmed server key")?;
    tracing::info!(addr, pubkey = %pk_b64, "server key confirmed and pinned");
    preflight_daemon_authorization(addr, &learned)?;
    Ok(ConnectionMode::Tcp {
        addr: addr.to_string(),
        server_pk: learned,
    })
}

/// Preflight the daemon's authorization decision: run a full Noise IK
/// handshake against the server key we are about to connect with, so the
/// daemon's ACL verdict is known BEFORE the TUI starts. On refusal this
/// exits with a remediation message instead of letting the TUI start and
/// die on its first prompt.
fn preflight_daemon_authorization(addr: &str, server_pk: &[u8; 32]) -> anyhow::Result<()> {
    if let Err(e) = choreo_client_core::verify_daemon_authorization(addr, server_pk) {
        // The enrollment-remediation message embeds THIS client's identity,
        // so a TUI-only user (who has no choreographr binary) can copy-paste
        // their key straight to the daemon operator. Reading the keypair is
        // best-effort: it exists whenever the preflight ran, and a failure
        // degrades to the generic wording rather than masking the real
        // error.
        let client_pk = choreo_client_core::own_transport_pubkey().ok();
        anyhow::bail!(preflight_failure_message(addr, &e, client_pk.as_ref()));
    }
    Ok(())
}

/// Render a preflight failure as a human-actionable message. Factored out
/// of [`preflight_daemon_authorization`] so tests can pin the wording.
fn preflight_failure_message(
    addr: &str,
    err: &choreo_client_core::PreflightError,
    client_pk: Option<&[u8; 32]>,
) -> String {
    match err {
        choreo_client_core::PreflightError::Unreachable(io) => format!(
            "cannot reach the daemon at {addr}: {io}\n\
             is the daemon running, and did it start with --tcp-addr?",
        ),
        // A local identity failure: the daemon was never contacted, so no
        // enrollment advice applies — the fix is on this machine's filesystem.
        choreo_client_core::PreflightError::Identity(io) => format!(
            "this client's transport keypair could not be loaded: {io}\n\
             check that the config directory is owned by you and writable, then reconnect.",
        ),
        choreo_client_core::PreflightError::Rejected(_) => {
            // The identity block: just this client's public key as base64 —
            // exactly what the operator's enrollment command consumes, nothing
            // the TUI-only user has to run on this machine.
            let identity = client_pk.map_or_else(
                || {
                    "your client key could not be read from this machine's config directory.\n"
                        .to_string()
                },
                |pk| {
                    let b64 = choreo_client_core::pubkey_base64(pk);
                    format!(
                        "your public key (send this to the daemon operator):\n\
                         {b64}\n\
                         the operator enrolls it on the daemon machine with:\n\
                         choreographr acl-add {b64}\n\
                         (or '/acl add {b64}' from a local TUI connection there)\n",
                    )
                },
            );
            format!(
                "the daemon at {addr} did not authorize this client's transport key.\n\
                 {identity}\
                 once enrolled, reconnect.\n\
                 if you pinned this server before and its key has since changed, remove the\n\
                 entry for {addr} from known_servers.toml and reconnect to re-confirm.\n\
                 ({err})",
            )
        }
    }
}

/// Decode the pre-approved `--trust-pubkey` value into the key it names.
///
/// Whitespace is insignificant (a pasted key may wrap across lines) and case is
/// EXACT: base64's standard alphabet is case-sensitive, and this comparison is
/// the only thing standing between a first-contact MITM and the daemon's
/// private key, so it must not widen the match — a case-folding compare would
/// let an attacker whose key differs from the real one only in letter case pass
/// after ~2^28 key-generation tries. Decoding first means the comparison is
/// between KEYS: every rendering of the real key (wrapped, grouped) confirms,
/// and a value that is not a key is refused with its parse error rather than
/// reported as a mismatch — which is what `--server-pubkey` does with the same
/// input, so the two flags cannot disagree about what a key is.
fn trusted_pubkey(value: &str) -> anyhow::Result<[u8; 32]> {
    let normalized = strip_whitespace(value);
    choreo_client_core::parse_pubkey_base64(&normalized)
        .context("invalid --trust-pubkey: expected a 32-byte transport public key as base64")
}

/// Drop whitespace from a pasted key value, keeping case exactly (see
/// [`trusted_pubkey`]).
fn strip_whitespace(pk: &str) -> String {
    pk.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Interactive first-contact confirmation: render the server's public key, ask
/// for y/N, read the answer. Factored with injected I/O so tests can drive it
/// without a real terminal.
fn confirm_first_contact(
    addr: &str,
    pubkey: &str,
    input: &mut dyn std::io::BufRead,
    output: &mut dyn std::io::Write,
) -> anyhow::Result<bool> {
    writeln!(output, "First contact with {addr}.")?;
    writeln!(output, "Server public key (base64):")?;
    writeln!(output, "  {pubkey}")?;
    writeln!(
        output,
        "Compare this with the public key the daemon operator sent you,"
    )?;
    writeln!(output, "then trust and pin this server? [y/N]")?;
    output.flush()?;

    let mut line = String::new();
    let n = input
        .read_line(&mut line)
        .context("failed to read the trust confirmation answer")?;
    if n == 0 {
        // EOF on stdin (piped/redirected input without an answer): treat as
        // a refusal — an absent human never confirms trust.
        tracing::warn!(
            addr,
            "stdin closed during first-contact confirmation; refusing"
        );
        return Ok(false);
    }
    let answer = line.trim().to_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Install a process-wide panic hook that keeps a panic from corrupting the
/// TUI and routes its diagnostic to the log file instead of stderr.
///
/// The TUI owns the terminal (alternate screen + raw mode), so the default
/// hook's stderr line (`thread '…' panicked at …`) sprays across the live UI,
/// where ratatui's diff renderer will not clear it. Worse, the image worker
/// *contains* encoder panics and keeps running (see
/// [`image_worker::guard`](image_worker::guard)), so a caught panic must neither
/// garble the display nor tear the terminal down under the surviving UI.
///
/// This hook therefore never writes to stderr. It logs every panic — message,
/// location, thread — through [`tracing`] to the per-process log file (the
/// crate's only diagnostic sink), and restores the terminal only for a panic on
/// the **UI loop's own thread**, which is fatal. A panic on any other thread
/// leaves the terminal alone so the UI keeps rendering.
///
/// The rule is enforced on thread *identity*: the thread that calls this
/// installer **is** the UI loop thread — [`main`] calls it before
/// [`connection::run_app`], which runs the UI loop on its calling thread — so
/// its [`std::thread::ThreadId`] is captured here and compared against the
/// panicking thread's. A thread *name* would not do: `"main"` is a convention
/// a runtime may or may not honour (a worker could carry it, and not every
/// first thread is reported under it), while the id is what the standard
/// library assigned and no naming choice can change.
fn install_panic_hook() {
    // Captured before `set_hook` from the installing thread, which is the UI
    // loop's (see above). `ThreadId` is `Copy` and comparable, so the closure
    // holds a plain value: no locking, no allocation at install time.
    let ui_thread = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        // The hook runs on the panicking thread, so `current()` here names that
        // thread — the fact the classification turns on. Reading the id (rather
        // than the name below) is what makes a contained panic on another
        // thread impossible to mistake for the UI loop, and the reverse.
        let panicking = std::thread::current();
        let (fatal, thread) = classify_panic(panicking.id(), ui_thread, panicking.name());
        let location = info
            .location()
            .map_or_else(|| "unknown".to_string(), std::string::ToString::to_string);
        let message = image_worker::panic_message(info.payload());
        // Restore the terminal BEFORE logging so even a fatal panic's log line
        // (and whatever the runtime prints afterwards) lands on a usable
        // screen, never inside the alternate buffer.
        if fatal {
            restore_terminal_after_panic();
        }
        tracing::error!(
            location = %location,
            thread = %thread,
            fatal,
            "panic: {message}"
        );
    }));
}

/// Whether a panic raised on `panicking` is fatal — it landed on the UI loop's
/// thread — together with the thread label to log for it.
///
/// Fatalness is judged by thread **identity**, never by the thread's name: a
/// name is a convention the platform or runtime sets for itself, so a worker
/// thread someone happened to call `main` would read as the UI loop (and tear
/// down a terminal that was still rendering), while a runtime that does not
/// report its first thread as `main` would read as a worker (and leave the
/// user's terminal in raw mode after a fatal panic).
///
/// The label is the panicking thread's name, or `<unnamed>` when it carries
/// none — the placeholder the log line uses for a nameless thread.
fn classify_panic(
    panicking: std::thread::ThreadId,
    ui_thread: std::thread::ThreadId,
    name: Option<&str>,
) -> (bool, String) {
    let fatal = panicking == ui_thread;
    let thread = name.unwrap_or("<unnamed>").to_string();
    (fatal, thread)
}

/// Best-effort return of the terminal to its normal state after a fatal panic.
///
/// Every step is deliberately infallible-in-practice and its error ignored: this
/// runs while the process is already unwinding, so a failed escape sequence must
/// not turn one panic into an abort. Mouse capture and bracketed paste are
/// disabled too, since a panic can land after they were enabled and leaving
/// either set would strand the user's shell in the wrong input mode.
fn restore_terminal_after_panic() {
    use std::io::Write as _;
    let _ = crossterm::terminal::disable_raw_mode();
    let mut stdout = std::io::stdout();
    let _ = crossterm::execute!(
        stdout,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture,
        crossterm::style::ResetColor,
        crossterm::cursor::Show,
    );
    let _ = stdout.flush();
}

/// Entry point for the `choreo-tui` binary wrapper.
///
/// The root `choreographr` package declares `choreo-tui` as a thin binary
/// that calls this function, so the TUI lives entirely in this library crate.
///
/// # Errors
///
/// Returns an error when CLI argument parsing fails, the TCP connection
/// mode cannot be resolved (server-key probe, base64 confirmation, or
/// daemon-authorization preflight), or the TUI application itself fails
/// while running.
pub fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Apply the `--base-dir` override before ANY path is resolved (the log file
    // and, for a TCP connect, the transport keypair + known_servers). Setting
    // the process env also propagates it to the daemon this TUI autostarts, so
    // the child shares the instance root.
    choreo_shared::paths::set_base_dir_from_cli(cli.base_dir.clone());

    // Logging is initialized FIRST — before the TCP trust flow below, which
    // emits `tracing` events (this mirrors the daemon, whose logging init is
    // its very first act). The TUI owns the terminal (the alternate screen), so
    // it installs NO console mirror — diagnostics go to a hardened, pid-keyed
    // file only, through the shared initializer (the same level policy every
    // binary uses: `-v`/`-q` flags win over `RUST_LOG`).
    let _ = choreo_shared::logging::init(LogOptions {
        binary: "tui",
        verbosity: cli.verbosity,
        log_file: cli.log_file.as_deref(),
        console: ConsoleSink::None,
        with_target: true,
        extra_directives: &[],
    });

    // Install the panic hook now that the log sink exists: every panic this
    // process takes (a contained image-encode panic, or a fatal UI panic) is
    // reported to the log file and kept off the terminal (see
    // `install_panic_hook`).
    install_panic_hook();

    // Log this machine's OWN transport public key once, up front, so a
    // client-only machine learns its identity without having to fail a
    // connection first — the operator can enroll it in the daemon's ACL from
    // this one line. Best-effort: reading/generating the keypair cannot stop
    // the TUI from starting, so a failure is logged and startup continues.
    match choreo_client_core::own_transport_pubkey() {
        Ok(pk) => tracing::info!(
            pubkey = %choreo_client_core::pubkey_base64(&pk),
            "client transport public key"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "could not read this client's transport public key"
        ),
    }

    let mode = if let Some(addr) = cli.tcp_addr {
        resolve_connect_mode(
            &addr,
            cli.server_pubkey.as_deref(),
            cli.trust_pubkey.as_deref(),
        )?
    } else {
        // Unix-socket mode: NO pre-flight probe. The TUI connects directly;
        // when the dial itself finds nothing listening, the connection task
        // (connection::run_app) autostarts a daemon via autostart::start_daemon
        // and retries. The TCP branch above never autostarts — a remote daemon
        // is not launchable from the client machine, by definition.
        choreo_client_core::ConnectionMode::UnixSocket(choreo_proto::socket_path())
    };

    // Best-effort startup banner carrying the release name
    // (choreo-shared/release-name.txt) alongside the crate version. Logging here
    // is deliberately best-effort: when the shared initializer found no writable
    // log file (and the console sink is `None`), no subscriber is installed and
    // this event is simply dropped.
    tracing::info!(
        version = %choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION")),
        "choreo-tui starting"
    );

    connection::run_app(mode, cli.attach)?;
    Ok(())
}

#[cfg(test)]
mod tests;
