//! The local-domain Unix-socket connection path.
//!
//! [`run_daemon_connection`] dials, then hands an established stream to
//! [`pump_connection_with_stall`]; [`run_daemon_connection_with_autostart`] adds
//! the "start a daemon if nothing is listening" hook, and
//! [`run_daemon_connection_with_stall`] exposes the connection's per-syscall
//! write stall as a parameter. [`run_daemon_reader`] is the shared drain loop for
//! a `BufRead` of framed daemon messages.
//!
//! Both directions are length-prefixed frames: the reader decodes
//! [`choreo_proto::read_message`], the writer encodes one whole frame and writes
//! it under the connection's time bounds. There is no `BufWriter` on the write
//! side — a frame is handed to the socket in one bounded write, so a buffered
//! layer would only add a flush that could silently swallow the error it was
//! meant to report.

use crate::error::ClientError;
use choreo_proto::{
    CONNECTION_STALL, ClientMessage, DaemonMessage, ProtoError, UnixStream, connect_unix,
    encode_frame, read_message, write_frame_bounded,
};
use crossbeam_channel::Receiver as CrossbeamReceiver;
use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::time::Duration;

use super::serve::{CloseHandle, ConnectionSink, ConnectionSource, Inbound, serve, serve_source};

/// The inbound half of any length-prefixed message stream.
///
/// Generic over the reader so the same classification serves the connection path
/// (a `BufReader` over a socket) and the public [`run_daemon_reader`] (which
/// accepts any `BufRead` callers already hold).
struct FramedReader<R>(R);

impl<R: BufRead> ConnectionSource for FramedReader<R> {
    fn next_message(&mut self) -> Inbound {
        match read_message::<_, DaemonMessage>(&mut self.0) {
            Ok(message) => Inbound::Message(message),
            // Clean termination: the daemon closed its side of the connection.
            Err(ProtoError::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                Inbound::Closed
            }
            // Non-EOF I/O errors (broken pipe, connection aborted, etc.) are
            // fatal — the transport is gone.
            Err(ProtoError::Io(error)) => Inbound::Fatal(error.into()),
            // Protocol-level decode errors (Postcard, FrameTooLarge,
            // TrailingBytes, UnsupportedVersion) are per-message failures.
            // Because we use length-prefixed framing, a corrupt payload never
            // desynchronises the stream — log and carry on.
            Err(error) => {
                tracing::error!(%error, "skipping corrupt daemon message");
                Inbound::Skip
            }
        }
    }
}

/// A dialed unix stream together with the write policy it applies.
///
/// The stall is a field rather than a constant because it is the connection's
/// per-syscall write bound, not the transport's: production callers all run
/// [`CONNECTION_STALL`], while a caller with its own deadline policy — or a test
/// that must not sit on the five-second default — supplies its own through
/// [`run_daemon_connection_with_stall`]. Everything else about the sink is
/// identical to writing a `UnixStream` directly.
struct UnixSink {
    stream: UnixStream,
    /// The per-syscall write stall this connection applies; `CONNECTION_STALL`
    /// for every production caller.
    stall: Duration,
}

impl ConnectionSink for UnixSink {
    fn send_message(&mut self, msg: &ClientMessage) -> Result<(), String> {
        // `encode_frame` yields the complete length-prefixed frame, so this is one
        // bounded write with nothing left to flush afterwards; the helper derives
        // the whole-message budget from the frame's own length and applies this
        // connection's stall per syscall.
        let frame = encode_frame(msg).map_err(|error| error.to_string())?;
        write_frame_bounded(&mut self.stream, self.stall, &frame).map_err(|error| error.to_string())
    }

    fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn close_handle(&self) -> Option<CloseHandle> {
        // A duplicate closes the same connection; a failure to clone means the
        // socket is already unusable, in which case there is nothing to close.
        self.stream.try_clone().ok().map(CloseHandle::Unix)
    }
}

/// Drain a `BufRead` of framed `DaemonMessages` until EOF.
///
/// Returns `Ok(())` when the stream ends cleanly (EOF / connection reset), and
/// carries on past a per-message decode failure — the framing is length-prefixed,
/// so a corrupt payload never desynchronises the stream.
///
/// # Errors
///
/// Returns [`ClientError`] when the stream ends on a non-EOF I/O error (broken
/// pipe, aborted connection) or a frame fails to decode fatally.
pub fn run_daemon_reader<R: BufRead>(
    reader: R,
    handle_daemon_message: impl FnMut(DaemonMessage),
) -> Result<(), ClientError> {
    serve_source(FramedReader(reader), handle_daemon_message)
}

/// Connect to a daemon over the Unix socket at `socket_path`, then serve the
/// established connection (see `pump_connection_with_stall`).
///
/// # Errors
///
/// Returns [`ClientError`] if the unix socket cannot be connected, the client
/// end of the connection cannot be cloned, or the connection loop hits an I/O or
/// protocol error.
pub fn run_daemon_connection(
    socket_path: &str,
    handle_daemon_message: impl FnMut(DaemonMessage),
    from_ui: CrossbeamReceiver<ClientMessage>,
    shutdown_rx: Option<CrossbeamReceiver<()>>,
) -> Result<(), ClientError> {
    run_daemon_connection_with_stall(
        socket_path,
        CONNECTION_STALL,
        handle_daemon_message,
        from_ui,
        shutdown_rx,
    )
}

/// Connect to the daemon at `socket_path`, starting one via `ensure_daemon` if
/// (and ONLY if) the initial dial itself finds nothing listening.
///
/// There is no pre-flight probe: the first [`connect_unix`] IS the real
/// connection attempt, and when the daemon is up it is used directly — the
/// stream is never thrown away. Only a dial failure classified as "nothing is
/// listening" (via [`choreo_proto::dial_error_means_no_listener`], shared
/// with the daemon side so the classification can never drift) invokes
/// `ensure_daemon`, after which the connection is retried. Any other dial
/// error is returned unchanged — autostart cannot fix a permission problem,
/// for example.
///
/// Race note: between the failed first dial and the post-autostart retry, a
/// third party could bind the socket, or an auto-exit daemon could be racing
/// its own shutdown. The retry dial therefore surfaces its errors verbatim —
/// the caller sees exactly what the retry saw, never a synthetic "autostart
/// failed".
///
/// # Errors
///
/// Returns the error from the first dial if it is classified as more than
/// "nothing listening", or the retry dial's error verbatim if the autostart
/// hook ran but the connection still failed.
pub fn run_daemon_connection_with_autostart(
    socket_path: &str,
    ensure_daemon: &mut dyn FnMut() -> Result<(), ClientError>,
    handle_daemon_message: impl FnMut(DaemonMessage),
    from_ui: CrossbeamReceiver<ClientMessage>,
    shutdown_rx: Option<CrossbeamReceiver<()>>,
) -> Result<(), ClientError> {
    tracing::info!("connecting to daemon at {socket_path}");
    let stream = match connect_unix(socket_path) {
        Ok(stream) => stream,
        Err(error) if choreo_proto::dial_error_means_no_listener(&error) => {
            tracing::info!(%error, "no daemon listening on the socket; requesting autostart");
            ensure_daemon()?;
            tracing::info!("autostart done; retrying connection to daemon at {socket_path}");
            connect_unix(socket_path)?
        }
        Err(error) => return Err(error.into()),
    };
    pump_connection_with_stall(
        stream,
        CONNECTION_STALL,
        handle_daemon_message,
        from_ui,
        shutdown_rx,
    )
}

/// [`run_daemon_connection`] with a caller-chosen per-syscall write stall
/// instead of [`choreo_proto::CONNECTION_STALL`].
///
/// Production callers use [`run_daemon_connection`]. An integrator with its own
/// deadline policy — or a test that must not wait out five seconds of kernel
/// socket-timeout expiry — passes its own stall here, subject to the floor:
/// `stall` goes through [`choreo_proto::effective_stall`], so a value below
/// [`choreo_proto::MIN_SOCKET_STALL`] is raised to it rather than arming a zero
/// timeout (which the kernel rejects instead of reading as "unbounded"). Only the
/// WRITE side is affected; the reader bounds none of its own syscalls, so a
/// caller shrinking the stall shortens how fast a wedged writer is detected and
/// nothing else.
///
/// # Errors
///
/// Returns [`ClientError`] if the unix socket cannot be connected, the client
/// end of the connection cannot be cloned, or the connection loop hits an I/O or
/// protocol error.
pub fn run_daemon_connection_with_stall(
    socket_path: &str,
    stall: Duration,
    handle_daemon_message: impl FnMut(DaemonMessage),
    from_ui: CrossbeamReceiver<ClientMessage>,
    shutdown_rx: Option<CrossbeamReceiver<()>>,
) -> Result<(), ClientError> {
    tracing::info!(?stall, "connecting to daemon at {socket_path}");
    // Validate BEFORE the dial so a config mistake is reported (and floored)
    // whether or not a daemon happens to be listening, and so nothing downstream
    // has to re-check the value.
    let stall = choreo_proto::effective_stall(stall);
    let stream = connect_unix(socket_path)?;
    pump_connection_with_stall(stream, stall, handle_daemon_message, from_ui, shutdown_rx)
}

/// Drive an ESTABLISHED daemon connection under `stall`: the reader takes a
/// duplicate of the stream, the stream itself becomes the connection's outbound
/// sink, and [`serve`] runs both halves until the connection ends. Split out of
/// the dialing entry points so they and [`run_daemon_connection_with_stall`]
/// share one implementation — the autostart variant in particular hands over a
/// stream it already dialed (the successful first dial is never discarded).
fn pump_connection_with_stall(
    stream: UnixStream,
    stall: Duration,
    handle_daemon_message: impl FnMut(DaemonMessage),
    from_ui: CrossbeamReceiver<ClientMessage>,
    shutdown_rx: Option<CrossbeamReceiver<()>>,
) -> Result<(), ClientError> {
    // The duplicate is taken BEFORE the sink owns the stream. This half arms no
    // stall of its own: it blocks on a plain read until a message arrives or the
    // transport closes, and the writer's stall firing closes the transport, so
    // the reader sees EOF immediately. A shortened stall therefore changes only
    // how quickly a wedged writer is reaped, never how long the reader waits.
    let reader = FramedReader(BufReader::new(stream.try_clone()?));
    serve(
        reader,
        UnixSink { stream, stall },
        handle_daemon_message,
        from_ui,
        shutdown_rx,
    )
}
