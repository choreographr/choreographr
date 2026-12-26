//! On-disk migration of the per-daemon unlock key to the current default
//! socket path.
//!
//! The unlock key is keyed by the socket path as `addr`. When the default
//! socket path moves (`$XDG_RUNTIME_DIR/choreographr.sock`, else a per-uid
//! temp subdirectory, instead of `temp_dir()/choreographr.sock`), an existing
//! store still carries the key under the legacy path. The connect-time
//! auto-unlock lookup would miss it, so each client runs
//! [`migrate_legacy_unlock_key_addr`] once at startup, before the auto-unlock,
//! to re-address that entry.
//!
//! Only the *default* path moving is what this migration is about: a socket
//! path the user chose (`CHOREOGRAPHR_SOCKET_PATH`), a `--base-dir` instance
//! (no legacy default to map onto its path), or a client dialing a non-unix
//! address (TCP, the embedded daemon) all skip it — see [`should_migrate`].

use crate::error::ClientError;
use crate::known_servers::KnownServers;
use tracing::{debug, info, warn};

/// How [`KnownServers::migrate_unlock_key_addr`] resolves a legacy entry that
/// coexists with an entry at the current path.
enum MigrateStep {
    /// The current entry has no key: move the legacy key onto it.
    Move,
    /// Both entries hold the identical key: drop the duplicate legacy entry.
    DropDuplicate,
    /// The two entries hold different keys: leave both untouched.
    Conflict,
}

/// Whether a connect-time migration applies to a client dialing `addr`.
///
/// The migration only moves an unlock-key entry from the legacy default socket
/// path to the current default one, so it is meaningful only for a client
/// that actually dials that current default path: `addr` must equal `current`,
/// and `current` must differ from `legacy` (otherwise there is nothing to
/// re-address). A TCP client (`host:port`), the embedded daemon
/// (`"embedded"`), or a custom socket path leaves the store alone.
pub(super) fn should_migrate(addr: &str, current: &str, legacy: &str) -> bool {
    addr == current && current != legacy
}

impl KnownServers {
    /// Move the per-daemon unlock key recorded against a *previous* default
    /// socket path to the path the daemon is using now.
    ///
    /// `legacy` is the socket path the entry was recorded under; `current` is
    /// the path in use now. The store is rewritten in one persisted pass:
    ///
    /// - no entry at `legacy`, or it carries no `unlock_key` → no-op (`false`);
    /// - `legacy` has key `K`, `current` has no key → the entry is re-addressed
    ///   (`addr = current`, `K` verbatim): the legacy entry goes away but its
    ///   key survives unchanged under the current path;
    /// - `legacy` has `K` and `current` already holds the same `K` → the legacy
    ///   entry is a duplicate and is removed (the key remains at `current`);
    /// - `legacy` has `K` and `current` holds a DIFFERENT key → nothing is
    ///   touched (removing or overwriting either would destroy key material
    ///   that may be the live one) and a warning is logged.
    ///
    /// An `unlock_key` is never dropped unless an identical copy exists at
    /// `current`, and `current == legacy` is a no-op (so the caller can pass
    /// any pair without the "duplicate" branch deleting the only entry).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the rewritten store cannot be persisted.
    pub fn migrate_unlock_key_addr(
        &mut self,
        current: &str,
        legacy: &str,
    ) -> Result<bool, ClientError> {
        if current == legacy {
            return Ok(false);
        }
        let Some(legacy_idx) = self.entries.iter().position(|e| e.addr == legacy) else {
            return Ok(false);
        };
        // The legacy entry must carry an unlock key to be a migration source.
        // Checked by reference so the secret is never cloned out of the store.
        if self
            .entries
            .get(legacy_idx)
            .and_then(|e| e.unlock_key.as_deref())
            .is_none()
        {
            return Ok(false);
        }
        match self.entries.iter().position(|e| e.addr == current) {
            None => {
                if let Some(entry) = self.entries.get_mut(legacy_idx) {
                    entry.addr = current.to_string();
                }
                self.persist()?;
                info!(
                    current,
                    legacy, "re-addressed the per-daemon unlock key to the current socket path"
                );
                Ok(true)
            }
            Some(idx) => {
                // Classify from the two stored keys by reference (no clone of
                // the secret) before the mutable step below.
                let step = {
                    let current_key = self.entries.get(idx).and_then(|e| e.unlock_key.as_deref());
                    let legacy_key = self
                        .entries
                        .get(legacy_idx)
                        .and_then(|e| e.unlock_key.as_deref());
                    match (current_key, legacy_key) {
                        (None, Some(_)) => MigrateStep::Move,
                        (Some(current), Some(legacy)) if current == legacy => {
                            MigrateStep::DropDuplicate
                        }
                        (Some(_), Some(_)) => MigrateStep::Conflict,
                        // Unreachable: the legacy entry's key was checked above.
                        _ => return Ok(false),
                    }
                };
                match step {
                    MigrateStep::Move => {
                        // Move the legacy key onto the current entry, taking it
                        // rather than cloning the secret.
                        let moved = self
                            .entries
                            .get_mut(legacy_idx)
                            .and_then(|e| e.unlock_key.take());
                        if let Some(key) = moved
                            && let Some(entry) = self.entries.get_mut(idx)
                        {
                            entry.unlock_key = Some(key);
                        }
                        self.entries.remove(legacy_idx);
                        self.persist()?;
                        info!(
                            current,
                            legacy, "moved the per-daemon unlock key to the current socket path"
                        );
                        Ok(true)
                    }
                    MigrateStep::DropDuplicate => {
                        self.entries.remove(legacy_idx);
                        self.persist()?;
                        info!(
                            current,
                            legacy, "removed the duplicate legacy unlock-key entry"
                        );
                        Ok(true)
                    }
                    MigrateStep::Conflict => {
                        warn!(
                            current,
                            legacy,
                            "known_servers.toml holds different unlock keys for the current socket \
                             path and the legacy path; leaving both entries untouched"
                        );
                        Ok(false)
                    }
                }
            }
        }
    }
}

/// The legacy default Unix-socket path: `choreographr.sock` directly under
/// the platform temp dir — where a store from the older path layout keeps its
/// unlock-key entry.
pub(super) fn legacy_default_socket_path() -> String {
    std::env::temp_dir()
        .join("choreographr.sock")
        .to_string_lossy()
        .into_owned()
}

/// One-time on-disk migration of the per-daemon unlock key to the current
/// default socket path.
///
/// `addr` is the address this client is about to dial: the unix socket path
/// for a unix connection (which is what the unlock key is keyed by), a
/// `host:port` for TCP, or the embedded-daemon label. The migration runs only
/// when `addr` is the current default socket path and that path differs from
/// the legacy one (`should_migrate`) — a TCP client, the embedded daemon, or
/// a custom socket path leaves the store alone.
///
/// The default socket lives under `$XDG_RUNTIME_DIR` (or a per-uid temp
/// subdirectory), so an unlock key recorded under the legacy default
/// `temp_dir()/choreographr.sock` is no longer found by the connect-time
/// auto-unlock (the lookup is keyed by the socket path as `addr`). This moves
/// that entry to the current path on disk — [`KnownServers::migrate_unlock_key_addr`]
/// has the exact rules, including that an `unlock_key` is only ever removed
/// when an identical copy exists under the current path.
///
/// Only the *default* path moving is what this migration is about: a socket
/// path the user chose (`CHOREOGRAPHR_SOCKET_PATH`) or a `--base-dir` instance
/// has no legacy default to map onto its path, so both are left alone.
/// Running it again after a migration (or with nothing to migrate) is a no-op.
///
/// Returns `Ok(true)` when the store file was rewritten.
///
/// # Errors
///
/// Returns [`ClientError::Io`] if the store exists but cannot be read or
/// written.
pub fn migrate_legacy_unlock_key_addr(addr: &str) -> Result<bool, ClientError> {
    if std::env::var(choreo_proto::SOCKET_PATH_ENV).is_ok() {
        debug!(
            "known-servers unlock-key migration skipped: a socket path is set in the environment"
        );
        return Ok(false);
    }
    if choreo_shared::paths::base_dir().is_some() {
        debug!("known-servers unlock-key migration skipped: a base dir is in use");
        return Ok(false);
    }
    let current = choreo_proto::socket_path();
    let legacy = legacy_default_socket_path();
    if !should_migrate(addr, &current, &legacy) {
        debug!(
            addr,
            current,
            legacy,
            "known-servers unlock-key migration skipped: this client does not dial the \
                     current default socket path"
        );
        return Ok(false);
    }
    let mut store = KnownServers::load()?;
    store.migrate_unlock_key_addr(&current, &legacy)
}
