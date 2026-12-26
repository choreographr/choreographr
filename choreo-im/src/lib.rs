//! Library logic for the `choreo-im` IM-platform bridge binary.
//!
//! The `choreo-im` package owns a single binary whose `src/main.rs` is a thin
//! wrapper that calls [`main`] here; all of the bridge's behaviour lives in this
//! crate. It connects to the daemon over the platform socket (a Unix socket, or
//! a named pipe on Windows via `uds_windows`, because std's Windows
//! `UnixStream` is still unstable), runs the connect-time keystore handshake,
//! requests the platform credential named by the command-line positional, and
//! runs the selected platform bridge — currently Telegram.
//!
//! - [`establish_keystore()`] — the connect-time unlock / auto-bind / probe-bind
//!   handshake, generic over the socket halves so it is exercisable over any
//!   read/write pair.
//! - [`bridge`] — the daemon-facing read/write threads and the
//!   platform-agnostic [`BridgeEvent`](bridge::BridgeEvent) stream.
//! - [`telegram`] — the Telegram bot: admin-only filtering, command dispatch,
//!   and event rendering.
//! - [`tg_api`] — the minimal Telegram Bot API client ([`Bot`](tg_api::Bot))
//!   that [`telegram`] drives.

use anyhow::{Context, bail};
use choreo_proto::{
    ClientMessage, ClientMessageType, DaemonMessage, DaemonMessageType, read_message, socket_path,
    write_message,
};
use choreo_shared::clap_styles;
use choreo_shared::logging::{ConsoleSink, LogOptions, Verbosity};
use clap::Parser;
use std::env;
use std::io::{BufReader, BufWriter, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use tracing::{error, info};
// Windows: std::os::windows::net::UnixStream is unstable (E0658, feature
// `windows_unix_domain_sockets`, rust-lang/rust#150487), so uds_windows provides
// the same connect/try_clone/shutdown API over named pipes.
#[cfg(windows)]
use uds_windows::UnixStream;

pub mod bridge;
pub mod telegram;
pub mod tg_api;

#[derive(Parser)]
// `--version`/`-V` reports CARGO_PKG_VERSION with the release name appended via
// `choreo_shared::release_name`, matching the rest of the suite. ColorChoice is
// explicitly Auto (clap's default): color only on a TTY, never forced into
// pipes.
#[command(
    name = "choreo-im",
    version = choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION")),
    about = "IM platform bridge for Choreographr",
    color = clap::ColorChoice::Auto,
    styles = clap_styles()
)]
struct Cli {
    /// IM platform to bridge (e.g. telegram)
    platform: String,

    /// Run the instance out of this base directory instead of the platform
    /// defaults: `{base}/run` (the socket) and `{base}/log`. Equivalent to
    /// exporting `CHOREOGRAPHR_BASE_DIR`.
    #[arg(long = "base-dir", value_name = "PATH")]
    base_dir: Option<std::path::PathBuf>,

    /// Write the bridge's log file to this path instead of the default
    /// (`{base}/log/im-<pid>.log` under a base, else `$XDG_STATE_HOME/choreographr`,
    /// else the platform temp dir). Diagnostics are always ALSO mirrored to
    /// stderr (a bridge is often run detached, where stderr is the only live
    /// sink) — this only chooses the file's path; it never affects
    /// RUST_LOG/-v/-q level selection and never mutes the console.
    #[arg(long = "log-file")]
    log_file: Option<String>,

    // Increase logging verbosity (-v debug, -vv trace)
    #[command(flatten)]
    verbosity: Verbosity,
}

/// Entry point for the `choreo-im` platform bridge binary.
///
/// The workspace root declares this crate's binary as a thin wrapper that
/// simply calls this function, so the actual logic lives here in the lib.
///
/// # Errors
///
/// Returns an error when tracing initialization fails or the daemon
/// connection/bridge loop surfaces an unrecoverable error.
pub fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let platform = cli.platform;

    // Apply the base-dir override before any path (socket, log) is resolved.
    choreo_shared::paths::set_base_dir_from_cli(cli.base_dir.clone());

    // Logging init AFTER arg parsing so the `-v`/`-q` flags can be honored
    // (flags win over RUST_LOG); the shared initializer keeps every binary's
    // policy identical. The bridge writes a hardened, pid-keyed file AND
    // mirrors to stderr unconditionally (a bridge is often run detached).
    // `.with_target(false)` keeps the log lines terse.
    let _ = choreo_shared::logging::init(LogOptions {
        binary: "im",
        verbosity: cli.verbosity,
        log_file: cli.log_file.as_deref(),
        console: ConsoleSink::Stderr,
        with_target: false,
        extra_directives: &[],
    });

    let path = socket_path();
    let stream = UnixStream::connect(&path).context("failed to connect to daemon")?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);

    // Establish the keystore (auto-unlock / auto-bind / probe-bind) before
    // asking for a credential; extracted verbatim from this function so the
    // flow is testable over any socket pair.
    establish_keystore(&path, &mut reader, &mut writer)?;

    info!(%platform, "requesting credential from daemon");
    write_message(
        &mut writer,
        &ClientMessage::request(
            0,
            ClientMessageType::GetCredential {
                service: platform.clone(),
            },
        ),
    )
    .context("failed to send credential request")?;
    writer
        .flush()
        .context("failed to flush credential request")?;
    match read_message::<_, DaemonMessage>(&mut reader).map(|m| m.inner) {
        Ok(DaemonMessageType::Credential {
            key: Some(bot_token),
            ..
        }) => {
            info!(%platform, "got credential, starting platform bridge");
            run_platform(&platform, bot_token, reader, writer).context("platform bridge failed")?;
        }
        Ok(DaemonMessageType::Credential { key: None, .. }) => {
            bail!(
                "daemon keystore is locked (or unbound with no client key), or no '{platform}' \
                 credential found — unlock it via the TUI (/unlock); a fresh (unbound) daemon \
                 binds automatically on connect"
            );
        }
        Ok(_) => {
            error!("unexpected response to GetCredential");
            bail!("unexpected response to GetCredential");
        }
        Err(e) => {
            error!(%e, "failed to read credential response");
            bail!("failed to read credential response: {e}");
        }
    }

    Ok(())
}

/// Connect-time keystore establishment: auto-unlock with the stored/legacy
/// key (verify-only), auto-bind on `KeystoreUnbound`, probe-bind when no key
/// resolves. Returns once the daemon is unlocked or the probe fell through.
///
/// Generic over the socket's read/write halves so both std and `uds_windows`
/// Unix streams fit (they implement the same std traits); this keeps the code
/// cfg-independent instead of forking on `#[cfg(windows)]`.
///
/// # Errors
///
/// Returns an error when the keystore unlock/bind handshake fails at any
/// step (I/O, protocol, or daemon-reported failure).
pub fn establish_keystore<R: std::io::Read, W: std::io::Write>(
    addr: &str,
    reader: &mut BufReader<R>,
    writer: &mut BufWriter<W>,
) -> anyhow::Result<()> {
    // Auto-unlock with the key ALREADY associated with this daemon: the
    // stored known_servers unlock_key (falling back to the legacy raw
    // identity.pk file, whose key is presented but recorded only once the
    // daemon confirms). There is no
    // passphrase unlock here — identity.pk.enc decryption was removed.
    //
    // Unlock is VERIFY-ONLY: on an unbound daemon it answers
    // `KeystoreUnbound` (a supplied key can never create the binding), and
    // this bridge then AUTO-BINDS — `bind_fresh_daemon` mints a fresh key,
    // records it into known_servers PRE-SEND, and the daemon replies `Bound`
    // once it adopted the key and unlocked.
    //
    // With NO key available we still PROBE with a fresh bind: `BindKeystore`
    // on an already-bound keystore is verify-only (a mismatch is rejected
    // with `LockedError`, the binding is never overwritten), so this is safe
    // — it only ever creates a binding that did not exist, and pre-send
    // recording cannot clobber a key that does not resolve anyway.
    // One-time unlock-key migration for the default-socket-path change: the
    // key is stored under the socket path, so a key recorded under the legacy
    // default path is re-addressed here before the auto-unlock lookup below.
    // The helper skips the migration for a non-unix dial (TCP, embedded).
    match choreo_client_core::migrate_legacy_unlock_key_addr(addr) {
        Ok(true) => info!("migrated known_servers unlock key to the current socket path"),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "known-servers unlock-key migration failed");
        }
    }
    if let Some(unlock) = choreo_client_core::prepare_auto_unlock(addr) {
        info!("unlocking daemon with stored unlock key");
        write_message(writer, &ClientMessage::request(0, unlock.message))
            .context("failed to send unlock message")?;
        writer.flush().context("failed to flush unlock message")?;
        match read_message::<_, DaemonMessage>(&mut *reader).map(|m| m.inner) {
            Ok(DaemonMessageType::Unlocked) => {
                // Confirm-and-record: the daemon accepted the presented key, so
                // persist it per-daemon. This is what moves a legacy
                // identity.pk fallback into known_servers.toml.
                choreo_client_core::record_unlock_key(addr, &unlock.key)
                    .context("failed to record the confirmed unlock key")?;
                info!("daemon unlocked");
            }
            Ok(DaemonMessageType::KeystoreUnbound { error }) => {
                // Unbound daemon: the stored key was a verify attempt that
                // cannot succeed. Mint a fresh binding key and send it.
                info!(%error, "daemon keystore unbound — auto-binding with a fresh key");
                let (_key, bind_msg) = choreo_client_core::bind_fresh_daemon(addr)
                    .context("failed to mint and record a fresh bind key")?;
                write_message(writer, &ClientMessage::request(0, bind_msg))
                    .context("failed to send bind message")?;
                writer.flush().context("failed to flush bind message")?;
                match read_message::<_, DaemonMessage>(&mut *reader).map(|m| m.inner) {
                    // `Bound` is the unlock confirmation for a bind (the
                    // daemon ran the shared unlock tail after adopting the
                    // key) — accept it exactly like `Unlocked`.
                    Ok(DaemonMessageType::Bound) => {
                        info!("daemon keystore bound and unlocked");
                    }
                    Ok(DaemonMessageType::KeystoreUnbound { error: bind_err }) => {
                        error!(%bind_err, "bind failed: keystore still unbound");
                        bail!("bind failed: {bind_err}");
                    }
                    Ok(DaemonMessageType::LockedError { error: bind_err }) => {
                        error!(%bind_err, "bind failed");
                        bail!("bind failed: {bind_err}");
                    }
                    Ok(_) => {
                        error!("unexpected response to bind");
                        bail!("unexpected response to bind");
                    }
                    Err(e) => {
                        error!(%e, "failed to read bind response");
                        bail!("failed to read bind response: {e}");
                    }
                }
            }
            Ok(DaemonMessageType::LockedError { error: unlock_err }) => {
                error!(%unlock_err, "unlock failed");
                bail!(
                    "unlock failed: {unlock_err} — the daemon is bound to a key this client \
                 does not hold; re-pair it via the TUI"
                );
            }
            Ok(_) => {
                error!("unexpected response to unlock");
                bail!("unexpected response to unlock");
            }
            Err(e) => {
                error!(%e, "failed to read unlock response");
                bail!("failed to read unlock response: {e}");
            }
        }
    } else {
        // No stored/legacy key: probe the daemon with a fresh bind. An
        // UNBOUND daemon adopts it and replies `Bound` (now unlocked); a
        // BOUND daemon rejects the mismatch and stays locked — we fall
        // through to GetCredential, which fails with the unlock guidance.
        let (_key, bind_msg) = choreo_client_core::bind_fresh_daemon(addr)
            .context("failed to mint and record a fresh bind key")?;
        info!("no stored unlock key — probing daemon with a fresh bind");
        write_message(writer, &ClientMessage::request(0, bind_msg))
            .context("failed to send bind message")?;
        writer.flush().context("failed to flush bind message")?;
        match read_message::<_, DaemonMessage>(&mut *reader).map(|m| m.inner) {
            Ok(DaemonMessageType::Bound) => {
                info!("daemon keystore bound and unlocked");
            }
            Ok(DaemonMessageType::LockedError { error }) => {
                info!(%error, "daemon is bound to a key this client does not hold");
            }
            Ok(DaemonMessageType::KeystoreUnbound { error }) => {
                error!(%error, "bind rejected against an unbound keystore");
                bail!("bind failed: {error}");
            }
            Ok(_) => {
                error!("unexpected response to bind probe");
                bail!("unexpected response to bind probe");
            }
            Err(e) => {
                error!(%e, "failed to read bind probe response");
                bail!("failed to read bind probe response: {e}");
            }
        }
    }

    Ok(())
}

// needless_pass_by_value waived: the reader/writer halves are moved into
// the bridge threads; taking references would fight the thread handoff.
fn run_platform(
    platform: &str,
    #[expect(clippy::needless_pass_by_value)] bot_token: String,
    reader: BufReader<UnixStream>,
    writer: BufWriter<UnixStream>,
) -> anyhow::Result<()> {
    match platform {
        "telegram" => {
            let admin_ids_str = env::var("CHOREOGRAPHR_TELEGRAM_USER_IDS").unwrap_or_default();
            let admin_ids: Vec<i64> = admin_ids_str
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect();

            if admin_ids.is_empty() {
                bail!(
                    "CHOREOGRAPHR_TELEGRAM_USER_IDS must be set to a comma-separated list of Telegram user IDs"
                );
            }

            let admin_count = admin_ids.len();
            info!(admin_count, "starting telegram bridge");

            let bridge = crate::bridge::DaemonBridge::spawn(reader, writer);
            let (tx, rx) = bridge.into_parts();

            crate::telegram::run(&bot_token, admin_ids, tx, rx);
            Ok(())
        }
        other => {
            bail!("unknown platform: {other}");
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    /// `--version` is handled by clap before any real arg parsing: it exits
    /// with a `DisplayVersion` error whose message is the version string.
    /// Assert both so the flag stays wired to `CARGO_PKG_VERSION` (it breaks
    /// silently if the derive attribute loses the bare `version` marker).
    #[test]
    fn version_flag_displays_package_version() {
        // clap returns the version as a `DisplayVersion` error instead of a
        // value; match it out by hand (Cli doesn't derive Debug, so
        // `unwrap_err()`'s Debug bound doesn't apply).
        let Err(err) = super::Cli::try_parse_from(["choreo-im", "--version"]) else {
            panic!("--version should short-circuit before arg validation")
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
        // And the release name (from choreo-shared/release-name.txt) rides along.
        let expected = choreo_shared::release_name::version_string(env!("CARGO_PKG_VERSION"));
        assert!(err.to_string().contains(&expected));
    }

    /// The platform is a required positional; a normal invocation parses it.
    #[test]
    fn parses_platform_positional() {
        let cli = super::Cli::try_parse_from(["choreo-im", "telegram"])
            .expect("telegram is a valid platform arg");
        assert_eq!(cli.platform, "telegram");
    }

    /// clap enforces the required positional: missing args are a parse error
    /// (replacing the old hand-rolled usage message).
    #[test]
    fn missing_platform_is_a_parse_error() {
        assert!(super::Cli::try_parse_from(["choreo-im"]).is_err());
    }
}
