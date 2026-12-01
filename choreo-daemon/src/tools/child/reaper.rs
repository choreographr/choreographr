//! The child's reaping thread: report the exit without reaping it, then collect
//! the status once the caller releases the reap.
//!
//! `wait` must not run on the thread that also watches for a cancel or a
//! deadline, so it runs on its own thread and reports back over channels — the
//! same message-passing shape as every other handoff in [`super`]. That thread
//! works in two phases:
//!
//! - **The notice.** [`platform::await_child_exit`](super::platform::await_child_exit)
//!   returns as soon as the child has terminated. Where the platform can, it
//!   observes that exit *without* reaping (`waitid(2)` with `WNOWAIT`), which is
//!   what leaves the leader's pid — the process-group id — allocated.
//! - **The release.** [`Reaper::wait`] tells the thread this side is done with the
//!   tree, and only then does it reap the child and deliver the status.
//!   [`Reaper::wait_within`] is that same notice wait bounded by a grace, which is
//!   what lets [`platform::stop_tree`](super::platform::stop_tree) escalate on a
//!   tree whose leader is already a zombie.
//!
//! The two phases exist because a reaped leader frees the process-group id the
//! escalation still has to address, so the id has to outlive the notice. The rule
//! itself — through the `SIGTERM` → grace → `SIGKILL` escalation, and the
//! `SIGTERM`-ignoring grandchild it exists for — is stated in [`super`]'s "The
//! tree stays addressable through the grace" section; this module is where it is
//! implemented.

use super::platform::await_child_exit;
use crossbeam_channel::{Receiver, Sender};
use std::process::{Child, ExitStatus};
use std::time::Duration;
use tracing::warn;

/// The child's reaping thread, in two phases: report that the child has
/// terminated, then — once this side releases it — collect the status.
///
/// `wait` must not run on the thread that also watches for a cancel or a
/// deadline, so it runs on its own thread and reports back over channels — the
/// same message-passing shape as every other handoff in this module. The split
/// into two phases is what keeps the exit reportable *without* reaping: a reaped
/// leader frees its pid, and that pid is the process-group id a graceful
/// escalation still has to signal (see [`super`]'s "The tree stays addressable
/// through the grace").
pub(super) struct Reaper {
    /// The exit notice: the child has terminated, and its pid stays allocated
    /// until [`Reaper::wait`] (or the `Drop`) releases the reap.
    exited: Receiver<()>,
    /// Releases the reap, so the status can be collected.
    release: Sender<()>,
    /// The wait result, delivered once after the release.
    status: Receiver<std::io::Result<ExitStatus>>,
    /// Whether this side already consumed the exit notice. A consumed channel
    /// would otherwise read as "still running" to [`Reaper::wait_within`], so a
    /// grace that was already over would wait out its whole span again.
    noticed: bool,
    /// Whether the release was sent, so the `Drop` cannot queue a second one and
    /// block on the capacity-one channel.
    released: bool,
}

impl Reaper {
    /// Start reaping `child` on its own thread.
    ///
    /// `pid` is the child's pid, which is also its process-group id: the Unix
    /// thread waits for the exit *without* reaping, so the id the escalation
    /// sweeps stays allocated. Windows passes it through to
    /// [`platform::await_child_exit`](super::platform::await_child_exit) too, where
    /// the Job Object is the tree kill, so nothing there depends on the pid staying
    /// live.
    pub(super) fn spawn(mut child: Child, pid: u32) -> Self {
        let (exited_tx, exited) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let (status_tx, status) = crossbeam_channel::bounded(1);
        // A named thread, so a daemon found blocked in a child wait is legible in
        // a thread dump rather than one anonymous `unnamed` entry among many.
        //
        // A spawn the OS refuses must not panic the daemon here: the closure is
        // dropped instead, which drops both senders, so the exit-notice channel
        // disconnects and `await_wake` reports `Wake::ReaperDied` — the run then
        // returns a failed wait rather than hanging on a child nothing is
        // watching.
        let spawned = std::thread::Builder::new()
            .name("tool-child-reaper".to_string())
            .spawn(move || {
                // Phase 1: block until the child has terminated. Where the platform
                // can, this leaves the child waitable instead of reaping it, so the
                // leader's pid — and with it the process-group id the escalation
                // signals — is still allocated.
                let exit = await_child_exit(pid, &mut child);
                if let Err(error) = exit {
                    // The wait itself failed, so the child's state is unknown: report
                    // it as a failed wait (the watcher treats that as "not a stop")
                    // and leave the exit notice unsent.
                    let _ = status_tx.send(Err(error));
                    return;
                }
                let _ = exited_tx.send(());
                // Phase 2: hold the child in its waitable state until this side is
                // done with the tree. The notice above is already delivered, so the
                // send below is the last thing this thread does — the status channel
                // disconnecting is how a missing result becomes visible.
                let _ = release_rx.recv();
                let _ = status_tx.send(child.wait());
            });
        if let Err(error) = spawned {
            warn!(
                pid,
                error = %error,
                "could not start the child reaper thread; reporting a failed wait"
            );
        }
        Self {
            exited,
            release,
            status,
            noticed: false,
            released: false,
        }
    }

    /// The exit notice, for the wait's arms.
    pub(super) fn exited(&self) -> &Receiver<()> {
        &self.exited
    }

    /// Has the child already terminated? A non-blocking read of the exit notice
    /// that records the consumption, so a later grace does not wait for a message
    /// this check took. A disconnected reaper channel is not an exit: the status
    /// wait reports that as a failed wait.
    pub(super) fn exited_now(&mut self) -> bool {
        if self.noticed {
            return true;
        }
        match self.exited.try_recv() {
            Ok(()) => {
                self.noticed = true;
                true
            }
            Err(_) => false,
        }
    }

    /// Reap the child and take its wait result, blocking until the reaper reports
    /// it.
    pub(super) fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.release_reap();
        self.status.recv().unwrap_or_else(|_| {
            Err(std::io::Error::other(
                "child reaper exited without reporting the wait result",
            ))
        })
    }

    /// Wait at most `limit` for the child to terminate, returning whether it has.
    ///
    /// This waits for the exit **notice**, not for the status: the tree is still
    /// signalable while the notice is all the caller has learned, which is the
    /// whole point of the escalation in
    /// [`platform::stop_tree`](super::platform::stop_tree). An already-consumed
    /// notice answers `true` without waiting at all.
    pub(crate) fn wait_within(&mut self, limit: Duration) -> bool {
        if self.exited_now() {
            return true;
        }
        match self.exited.recv_timeout(limit) {
            Ok(()) => {
                self.noticed = true;
                true
            }
            // Timeout (still running) or a dead reaper: either way the caller has
            // no exit notice and must escalate, not wait again.
            Err(_) => false,
        }
    }

    /// Let the reaper thread collect the status, once. The release is a one-shot
    /// handshake on a capacity-one channel, so a second send would block.
    fn release_reap(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = self.release.send(());
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        // Every exit path from a run — an error return, a panic between the spawn
        // and the wait — must release the reap, or the child would be left a
        // zombie for the life of the daemon.
        self.release_reap();
    }
}
