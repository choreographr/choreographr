//! The client's pinned server public keys — the SSH `known_hosts` analogue.
//!
//! The trust model (see ARCHITECTURE.md "Enrollment & transport trust") is
//! asymmetric: the daemon learns client keys from the ACL, but the CLIENT
//! learns server keys by running the Noise XX first-contact handshake and
//! confirming the base64 public key with a human. Whatever key survives that
//! confirmation is PINNED here, keyed by `host:port`, and every later
//! connection to that address uses Noise IK against the pinned key — with a
//! loud, hard failure if the server's key ever changes (the `known_hosts`
//! behavior: key change = error, never a silent re-prompt).
//!
//! Store shape (`~/.config/choreographr/known_servers.toml`):
//!
//! ```toml
//! [[server]]
//! addr = "192.168.1.20:9443"
//! pubkey = "<base64 of the server's 32-byte public key, `choreographr pubkey`>"
//! ```
//!
//! Failure policy is deliberately tolerant on LOAD and strict on WRITE:
//! a missing, unreadable, or unparseable store loads as EMPTY (worst case:
//! the next connect is treated as first contact again, which re-runs the
//! human public-key confirmation — it can never silently trust a server),
//! while a bad individual entry is skipped with a warning. Writes, by
//! contrast, take an advisory exclusive file lock and rewrite the whole
//! file (the same discipline as `ensure_transport_keypair`), so concurrent
//! processes pinning different servers cannot tear the store.
//!
//! Concurrency caveat: the lock prevents TEARING, not lost updates —
//! `pin()` rewrites the whole file from this process's in-memory view, so
//! two processes that load the store concurrently and both pin serialize
//! their writes but the SECOND write clobbers the FIRST's new entry
//! (last-writer-wins). That is acceptable for a `known_hosts` analogue (the
//! store is small, per-user, and a vanished pin degrades to a re-confirmed
//! first contact — never silent trust), but it is why this store carries
//! only its two sanctioned mutable fields (the transport pin and the
//! per-daemon keystore unlock key) and must not grow into a
//! general-purpose mutable registry.
//!
//! Unlock keys: each daemon's credential keystore is governed by one
//! keypair whose private half is held CLIENT-side, one per daemon (TOFU —
//! the daemon adopts a key only via `ClientMessageType::BindKeystore`, sent by
//! the client's auto-bind; `Unlock` is verify-only). This
//! store is that client-side home: `unlock_key` is the base64
//! 32-byte X25519 private key for the daemon at `addr`. Unix-socket
//! connections have no transport key to pin, so their entries exist purely
//! to carry the unlock key (`pubkey = None`).
//!
//! Because that key is keyed by the socket path, a change to the default
//! socket path would orphan it: the default is
//! `$XDG_RUNTIME_DIR/choreographr.sock` (else a per-uid temp subdirectory),
//! while an existing store may carry the key under the legacy default
//! `temp_dir()/choreographr.sock`. Clients run
//! [`migrate_legacy_unlock_key_addr`] once at startup, before the
//! connect-time auto-unlock, to re-address that entry.

use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use tracing::{debug, info, warn};

use crate::error::ClientError;

/// One pinned server: the address it was confirmed at and the public key
/// the human approved there. `addr` is the map key — `host:port` exactly as
/// the dialer spells it (see the module docs for the DHCP caveat: a server
/// whose address changes re-enters first contact under its new address).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KnownServerEntry {
    /// Dial address (`host:port`, or the unix socket path for unix
    /// connections — see the module docs on unlock-key carriers).
    pub addr: String,
    /// Base64 (standard alphabet) of the confirmed 32-byte server static.
    /// `None` for unix-socket entries, which carry no transport pin — they
    /// exist only to hold the per-daemon unlock key.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// Base64 (standard alphabet, same conventions as `pubkey`) of the
    /// 32-byte per-daemon keystore unlock key for this daemon.
    #[serde(default)]
    pub unlock_key: Option<String>,
}

/// The in-memory view of `known_servers.toml`, plus the path it persists to.
///
/// All mutation goes through [`KnownServers::pin`] / [`KnownServers::remove`],
/// which rewrite the file under an advisory lock before returning — so a
/// caller that pins successfully knows the pin is durable.
#[derive(Debug, Clone)]
pub struct KnownServers {
    entries: Vec<KnownServerEntry>,
    path: PathBuf,
}

/// Path to the known-servers store
/// (`~/.config/choreographr/known_servers.toml`), resolved through the
/// keystore's config-dir helper so test overrides and platform paths agree
/// with the rest of the config family.
///
/// # Errors
///
/// Returns [`ClientError::Io`] if the keystore config dir cannot be
/// resolved.
pub fn known_servers_path() -> Result<PathBuf, ClientError> {
    choreo_keystore::paths::config_dir()
        .map(|dir| dir.join("known_servers.toml"))
        .map_err(|e| ClientError::Io(std::io::Error::other(e)))
}

/// Decode a stored base64 pubkey into its 32 raw bytes.
///
/// Returns `Err` on invalid base64 or a decoded length other than 32 —
/// callers treat that as "entry is garbage, skip it", never as "no pin".
fn decode_key(b64: &str, what: &str) -> Result<[u8; 32], ClientError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| ClientError::CredentialParse(format!("invalid {what} base64: {e}")))?;
    bytes.try_into().map_err(|_| {
        ClientError::CredentialParse(format!("{what} must decode to exactly 32 bytes"))
    })
}

/// Encode a raw 32-byte key as the store's base64 form.
fn encode_key(pk: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(pk)
}

impl KnownServers {
    /// Load the store from its default path (see [`known_servers_path`]).
    ///
    /// A missing file is the normal first-run case: an empty store, not an
    /// error. See the module docs for the full failure policy.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the store exists but cannot be read.
    pub fn load() -> Result<Self, ClientError> {
        let path = known_servers_path()?;
        Self::load_from(&path)
    }

    /// Load from an explicit path (the test seam — production callers use
    /// [`KnownServers::load`]).
    ///
    /// The read is hardened like the write: the file is opened `O_NOFOLLOW` and
    /// verified to be a regular file owned by the current user before its bytes
    /// are trusted, so a symlink planted at the path or a foreign-owned file is
    /// refused rather than parsed. An injected `pubkey` pin would let a user who
    /// controls the file steer the next connection's Noise IK at their own
    /// server (a credential-capturing MITM), so the load path cannot be laxer
    /// than the write path. A refused or unreadable file degrades to the empty
    /// store with a warning, per the module's tolerant-on-load policy.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] only if the file is present and readable but
    /// its bytes cannot be read after the ownership check (a mid-read failure).
    pub fn load_from(path: &Path) -> Result<Self, ClientError> {
        let empty = |path: &Path| KnownServers {
            entries: Vec::new(),
            path: path.to_path_buf(),
        };
        match read_store(path) {
            Ok(Some(text)) => {
                let entries = parse_store(&text);
                debug!(path = %path.display(), entries = entries.len(), "loaded known servers");
                Ok(KnownServers {
                    entries,
                    path: path.to_path_buf(),
                })
            }
            // Missing store = first run: empty, not an error.
            Ok(None) => {
                debug!(path = %path.display(), "no known_servers.toml yet; starting empty");
                Ok(empty(path))
            }
            // Refused (a symlink or foreign-owned file) or unreadable:
            // empty-with-warning, per the failure policy — worst case is a
            // re-confirmed first contact, never silent trust.
            Err(e) => {
                warn!(
                    path = %path.display(),
                    error = %e,
                    "could not read known_servers.toml safely (refused symlink/foreign-owned file, \
                     or an I/O error); treating as empty (trust re-confirmation will be required)"
                );
                Ok(empty(path))
            }
        }
    }

    /// The pinned public key for `addr`, if one exists.
    ///
    /// `Ok(None)` = no pin (first contact); `Ok(Some(pk))` = pin exists, the
    /// caller must run IK against it and treat any mismatch as a hard
    /// error. Individual unparseable entries never surface here (they were
    /// dropped at load time with a warning). An entry WITHOUT a pubkey (a
    /// unix-socket unlock-key carrier) also yields `Ok(None)`: TCP callers
    /// see that as "unpinned", which is exactly the first-contact
    /// semantics they already handle.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::CredentialParse`] if a stored pin is invalid
    /// base64 or not exactly 32 bytes.
    pub fn lookup(&self, addr: &str) -> Result<Option<[u8; 32]>, ClientError> {
        match self.entries.iter().find(|e| e.addr == addr) {
            None => Ok(None),
            Some(entry) => match &entry.pubkey {
                None => Ok(None),
                Some(b64) => Ok(Some(decode_key(b64, "pubkey")?)),
            },
        }
    }

    /// The stored per-daemon unlock key for `addr`, if one exists.
    /// Returns `Ok(None)` when the entry has no `unlock_key` (or no entry at
    /// all) — callers fall back to the legacy local key or generate a fresh
    /// one. Entries whose stored `unlock_key` does not decode to 32 bytes are
    /// dropped at load time, so this never surfaces garbage.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::CredentialParse`] if a stored unlock key is
    /// invalid base64 or not exactly 32 bytes.
    pub fn unlock_key(&self, addr: &str) -> Result<Option<[u8; 32]>, ClientError> {
        match self
            .entries
            .iter()
            .find(|e| e.addr == addr)
            .and_then(|e| e.unlock_key.as_deref())
        {
            None => Ok(None),
            Some(b64) => Ok(Some(decode_key(b64, "unlock_key")?)),
        }
    }

    /// Record the per-daemon unlock key for `addr`, persisting immediately
    /// under the same advisory file lock as `pin`. If no entry exists for
    /// `addr` one is created with `pubkey: None` — that is the
    /// unix-socket carrier case (unix connections have nothing to pin;
    /// TCP daemons already have a pinned entry by the time a credential
    /// flow runs, so the existing entry is updated in place, keeping its
    /// pin intact).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the store cannot be read back or
    /// written after the update.
    pub fn set_unlock_key(&mut self, addr: &str, key: &[u8; 32]) -> Result<(), ClientError> {
        let b64 = encode_key(key);
        match self.entries.iter_mut().find(|e| e.addr == addr) {
            Some(existing) => {
                // Replace only the unlock key — never clobber a transport
                // pin that a human already confirmed.
                existing.unlock_key = Some(b64);
            }
            None => {
                self.entries.push(KnownServerEntry {
                    addr: addr.to_string(),
                    pubkey: None,
                    unlock_key: Some(b64),
                });
            }
        }
        self.persist()?;
        info!(addr, "recorded per-daemon keystore unlock key");
        Ok(())
    }

    /// Pin `pk` as the confirmed server key for `addr`, persisting
    /// immediately under an advisory file lock.
    ///
    /// Pinning an address that already has an entry replaces ONLY its
    /// transport pin — the deliberate re-pairing path after a legitimate
    /// server key rotation: the human confirms the NEW public key, then a
    /// re-pin, and only then does IK succeed again. The per-daemon keystore
    /// unlock key is an INDEPENDENT field and must survive a re-pin — an
    /// entry that carries both a pin and an unlock key (a TCP daemon after
    /// the first `set_unlock_key`) would otherwise silently lose the unlock
    /// key, locking the operator out of a now-misbound keystore. There is
    /// no in-code path that replaces a pin without this explicit call.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the updated store cannot be persisted.
    pub fn pin(&mut self, addr: &str, pk: &[u8; 32]) -> Result<(), ClientError> {
        match self.entries.iter_mut().find(|e| e.addr == addr) {
            // Update the existing entry in place: swap the pin but leave
            // `unlock_key` untouched (see the doc comment above).
            Some(existing) => {
                existing.pubkey = Some(encode_key(pk));
            }
            None => self.entries.push(KnownServerEntry {
                addr: addr.to_string(),
                pubkey: Some(encode_key(pk)),
                // A brand-new entry inherits nothing, so there is no unlock
                // key to preserve yet.
                unlock_key: None,
            }),
        }
        self.persist()?;
        info!(
            addr,
            pubkey = %choreo_transport::key::pubkey_base64(pk),
            "pinned server public key"
        );
        Ok(())
    }

    /// Remove the pin for `addr` (the "server key changed, delete the
    /// `known_hosts` entry to re-pair" path). Returns whether an entry was
    /// removed; persists only when something changed.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the updated store cannot be persisted.
    pub fn remove(&mut self, addr: &str) -> Result<bool, ClientError> {
        let before = self.entries.len();
        self.entries.retain(|e| e.addr != addr);
        if self.entries.len() == before {
            return Ok(false);
        }
        self.persist()?;
        info!(addr, "removed pinned server public key");
        Ok(true)
    }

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
        let Some(key) = self
            .entries
            .get(legacy_idx)
            .and_then(|e| e.unlock_key.clone())
        else {
            return Ok(false);
        };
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
                let current_key = self.entries.get(idx).and_then(|e| e.unlock_key.clone());
                match current_key {
                    None => {
                        if let Some(entry) = self.entries.get_mut(idx) {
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
                    Some(existing) if existing == key => {
                        self.entries.remove(legacy_idx);
                        self.persist()?;
                        info!(
                            current,
                            legacy, "removed the duplicate legacy unlock-key entry"
                        );
                        Ok(true)
                    }
                    Some(_) => {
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

    /// All entries (read-only view — for UIs listing known daemons).
    #[must_use]
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the store cannot be read.
    pub fn entries(&self) -> &[KnownServerEntry] {
        &self.entries
    }

    /// Rewrite the whole store to `self.path` under an advisory exclusive
    /// lock (same discipline as `ensure_transport_keypair`): concurrent
    /// processes — two TUIs pinning different daemons — serialize instead
    /// of tearing each other's writes. Create the parent dir on first pin.
    ///
    /// The store is sensitive: it holds the per-daemon PRIVATE X25519
    /// unlock keys, each of which decrypts every credential for its daemon.
    /// It is therefore opened `O_NOFOLLOW`, verified to be a regular file
    /// owned by the current user, and tightened to `0600` on every write —
    /// not just at creation — so a pre-existing or planted file cannot
    /// leave the keys group- or world-readable.
    fn persist(&self) -> Result<(), ClientError> {
        // Ensure the parent config dir is owner-only (`0700`). Best-effort: a
        // filesystem without POSIX modes, or a shared ancestor, is left as-is
        // and the store file's own `0600` mode remains the control, so a
        // failure here only warns rather than blocking the write.
        if let Some(parent) = self.path.parent()
            && let Err(e) = choreo_shared::perm::ensure_private_dir(parent)
        {
            warn!(
                dir = %parent.display(),
                error = %e,
                "could not make the known-servers config directory owner-only; the store file's \
                 own 0600 mode is the remaining control"
            );
        }

        // Open (or create) with the lock held for the whole rewrite, then
        // truncate-in-place. A reader that sees the file mid-rewrite gets
        // the load-time tolerant path (parse failure -> empty -> re-confirm
        // trust), but the lock makes that a non-event in practice.
        //
        // Truncating in place (rather than write-temp-then-rename) is
        // deliberate: a rename would swap the inode out from under the
        // cross-process advisory lock this design relies on for concurrent
        // TUI pinning. An atomic-rename-with-a-lockfile is a possible future
        // robustness improvement, but not while the lock lives on this fd.
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                // 0600 applies on creation; `verify_owned_regular` re-applies
                // it unconditionally below, because an existing file with
                // looser permissions would otherwise keep them.
                .mode(0o600)
                // O_NOFOLLOW: fail rather than follow a symlink planted at the
                // path, which would let another local user divert the rewrite
                // (keys included) into a file of their choosing.
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
                .open(&self.path)
        };
        #[cfg(not(unix))]
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.path);
        let mut file = file.map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        #[cfg(unix)]
        {
            // Reject a non-regular or foreign-owned file and tighten it to 0600
            // through the open descriptor (race-free), both from the shared
            // hardening policy so the client store, the daemon store, and the
            // logs agree on what "owner-only" means.
            choreo_shared::perm::verify_owned_regular(&file, &self.path)
                .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
            choreo_shared::perm::set_owner_only(&file)
                .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        }
        file.lock()
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;

        // Serialize the whole current view — never a delta — so the file is
        // always a faithful render of this KnownServers value.
        let text = toml::to_string_pretty(&StoreFile {
            server: self.entries.clone(),
        })
        .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        file.set_len(0)
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        file.write_all(text.as_bytes())
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        file.sync_all()
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        file.unlock()
            .map_err(|e| ClientError::Io(std::io::Error::other(e)))?;
        debug!(path = %self.path.display(), entries = self.entries.len(), "persisted known servers");
        Ok(())
    }
}

/// The legacy default Unix-socket path: `choreographr.sock` directly under
/// the platform temp dir — where a store from the older path layout keeps its
/// unlock-key entry.
fn legacy_default_socket_path() -> String {
    std::env::temp_dir()
        .join("choreographr.sock")
        .to_string_lossy()
        .into_owned()
}

/// One-time on-disk migration of the per-daemon unlock key to the current
/// default socket path.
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
pub fn migrate_legacy_unlock_key_addr() -> Result<bool, ClientError> {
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
    if current == legacy {
        return Ok(false);
    }
    let mut store = KnownServers::load()?;
    store.migrate_unlock_key_addr(&current, &legacy)
}

/// Read the store text, hardened against a symlink or a foreign-owned file.
///
/// Opens `O_NOFOLLOW` and verifies the opened descriptor is a regular file owned
/// by the current user before reading a byte, so the load path refuses exactly
/// what the write path refuses. Returns `Ok(None)` when the file is absent (the
/// normal first-run case), `Ok(Some(text))` on success, and `Err` for a refused
/// entry or an I/O failure (the caller degrades that to the empty store).
#[cfg(unix)]
fn read_store(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        // O_NOFOLLOW: fail rather than follow a symlink planted at the path,
        // which could point at an attacker-written store that steers trust.
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    choreo_shared::perm::verify_owned_regular(&file, path)?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// Non-Unix: the store is a plain read (Windows inherits the parent's ACLs).
#[cfg(not(unix))]
fn read_store(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The TOML file shape: an array of tables named `server`.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoreFile {
    server: Vec<KnownServerEntry>,
}

/// Parse the store text. Unparseable WHOLE file -> empty + warning (the
/// load-time tolerant policy); individual entries whose PRESENT pubkey
/// does not decode to 32 bytes are dropped with a warning, while entries
/// with NO pubkey are kept (unix-socket unlock-key carriers) and entries
/// whose `unlock_key` is corrupt have just that field dropped — one bad
/// line must not unpin or unlock-wipe every server.
fn parse_store(text: &str) -> Vec<KnownServerEntry> {
    let parsed: StoreFile = match toml::from_str(text) {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "known_servers.toml is not valid TOML; treating as empty (trust re-confirmation will be required)");
            return Vec::new();
        }
    };
    parsed
        .server
        .into_iter()
        .filter_map(|entry| {
            // Re-encode canonically: a hand-edited entry with stray
            // whitespace round-trips into the normalized form. A present-
            // but-invalid pubkey means the entry is garbage (its trust
            // decision cannot be honored) — drop it. A present-but-invalid
            // unlock_key is more forgiving: drop just that field, keeping
            // the pin, so the caller re-resolves/re-records the key.
            let pubkey = match &entry.pubkey {
                Some(b64) => match decode_key(b64, "pubkey") {
                    Ok(pk) => Some(encode_key(&pk)),
                    Err(e) => {
                        warn!(
                            addr = %entry.addr,
                            error = %e,
                            "skipping invalid known_servers entry"
                        );
                        return None;
                    }
                },
                None => None,
            };
            let unlock_key = match &entry.unlock_key {
                Some(b64) => match decode_key(b64, "unlock_key") {
                    Ok(key) => Some(encode_key(&key)),
                    Err(e) => {
                        warn!(
                            addr = %entry.addr,
                            error = %e,
                            "dropping corrupt unlock_key from known_servers entry (pin kept); the key will be re-resolved"
                        );
                        None
                    }
                },
                None => None,
            };
            Some(KnownServerEntry {
                pubkey,
                unlock_key,
                ..entry
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test override lives in choreo-keystore (the config-dir owner);
    /// every test here redirects it to its own tempdir. `TestConfigGuard`
    /// resets the override on drop — even on a panicking assert — so a
    /// failed test cannot leak the override into another test's thread; the
    /// `TempDir` must be held for the test's whole body (it owns the store
    /// directory) — callers bind BOTH returned guards.
    fn use_temp_config_root() -> (
        tempfile::TempDir,
        choreo_keystore::paths::TestConfigGuard,
        PathBuf,
    ) {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let dir = temp.path().to_path_buf();
        let guard = choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.clone()));
        (temp, guard, dir)
    }

    #[test]
    fn pin_lookup_remove_round_trip() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");

        // First run: nothing pinned.
        let mut store = KnownServers::load_from(&path).expect("missing store loads empty");
        assert!(store.lookup("host1:9443").expect("lookup").is_none());

        // Pin, re-load from disk, look up: the pin is durable.
        let pk_a = [1u8; 32];
        store.pin("host1:9443", &pk_a).expect("pin");
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.lookup("host1:9443").expect("decode"),
            Some(pk_a),
            "pinned key must survive a reload"
        );

        // A second server coexists; removing the first leaves it intact.
        let pk_b = [2u8; 32];
        store.pin("host2:9443", &pk_b).expect("pin second");
        assert_eq!(store.entries().len(), 2);
        assert!(store.remove("host1:9443").expect("remove"));
        assert!(
            !store.remove("host1:9443").expect("remove again"),
            "second remove is a no-op"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.lookup("host1:9443").expect("decode"), None);
        assert_eq!(reloaded.lookup("host2:9443").expect("decode"), Some(pk_b));
    }

    /// Re-pinning an address replaces its transport pin in place (the
    /// deliberate re-pairing path after a legitimate server key rotation) and
    /// persists the replacement without duplicating the entry.
    #[test]
    fn pin_replaces_existing_entry() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let mut store = KnownServers::load_from(&path).expect("load");

        let pk_old = [3u8; 32];
        let pk_new = [4u8; 32];
        store.pin("host:9443", &pk_old).expect("pin old");
        store.pin("host:9443", &pk_new).expect("pin new");

        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.entries().len(), 1, "re-pin must not duplicate");
        assert_eq!(reloaded.lookup("host:9443").expect("decode"), Some(pk_new));
    }

    /// Bug-1 regression: re-pinning an entry that also carries a stored
    /// per-daemon UNLOCK KEY must NOT wipe it — the two fields are
    /// independent, and dropping the key on a routine server-key rotation
    /// would lock the operator out of a now-misbound keystore.
    #[test]
    fn pin_preserves_stored_unlock_key() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let mut store = KnownServers::load_from(&path).expect("load");

        let unlock: [u8; 32] = [9u8; 32];
        let pk_old = [3u8; 32];
        let pk_new = [4u8; 32];
        store.pin("host:9443", &pk_old).expect("pin old");
        store
            .set_unlock_key("host:9443", &unlock)
            .expect("set unlock key");

        // The re-pin (deliberate re-pairing) changes only the transport pin.
        store.pin("host:9443", &pk_new).expect("pin new");

        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.lookup("host:9443").expect("decode"),
            Some(pk_new),
            "the new pin must be recorded"
        );
        assert_eq!(
            reloaded.unlock_key("host:9443").expect("decode"),
            Some(unlock),
            "re-pin must preserve the per-daemon unlock key"
        );
    }

    /// A stored unlock key SURVIVES everything short of an explicit
    /// `remove(addr)`: there is no programmatic path that erases one (a
    /// daemon REJECTING the key must not delete the record — the rejection
    /// may be a transient daemon-side failure misreported as a key error,
    /// and the keystore binding is TOFU-immortal so a confirmed record can
    /// never be 'wrong'). `remove` is the one deliberate wipe, and it takes
    /// the transport pin with it.
    #[test]
    fn stored_unlock_key_survives_rejections_and_is_removed_only_explicitly() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let mut store = KnownServers::load_from(&path).expect("load");

        let pk = [3u8; 32];
        let unlock: [u8; 32] = [9u8; 32];
        store.pin("host:9443", &pk).expect("pin");
        store.set_unlock_key("host:9443", &unlock).expect("set");

        // A reload (what a client restart does) still resolves the key.
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.unlock_key("host:9443").expect("decode"),
            Some(unlock)
        );

        // The explicit removal path wipes the whole entry (pin included).
        let mut store2 = KnownServers::load_from(&path).expect("load 2");
        assert!(store2.remove("host:9443").expect("remove"));
        let after = KnownServers::load_from(&path).expect("reload after remove");
        assert_eq!(after.lookup("host:9443").expect("decode"), None);
        assert_eq!(after.unlock_key("host:9443").expect("decode"), None);
    }

    /// Torn / garbage store files load as EMPTY (never an error, never a
    /// half-store) — the worst case is a re-confirmed first contact, and a
    /// subsequent pin rewrites a healthy file over the garbage.
    #[test]
    fn corrupt_store_loads_empty_and_pin_recovers() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "not valid toml [[[").expect("write garbage");

        let mut store = KnownServers::load_from(&path).expect("corrupt store loads empty");
        assert_eq!(store.entries(), [] as [KnownServerEntry; 0]);

        let pk = [5u8; 32];
        store.pin("host:9443", &pk).expect("pin over garbage");
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.lookup("host:9443").expect("decode"), Some(pk));
    }

    /// An entry whose pubkey does not decode to 32 bytes is dropped with a
    /// warning while healthy entries in the same file are kept — one bad
    /// line must not unpin every server.
    #[test]
    fn invalid_entry_is_skipped_others_kept() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &path,
            format!(
                "[[server]]\naddr = \"bad:1\"\npubkey = \"not-base64!!!\"\n\n\
                 [[server]]\naddr = \"good:1\"\npubkey = \"{}\"\n",
                encode_key(&[6u8; 32])
            ),
        )
        .expect("write mixed store");

        let store = KnownServers::load_from(&path).expect("load");
        assert_eq!(store.entries().len(), 1, "only the healthy entry survives");
        assert!(store.lookup("bad:1").expect("lookup").is_none());
        assert_eq!(store.lookup("good:1").expect("decode"), Some([6u8; 32]));

        // Wrong decoded length (valid base64, not 32 bytes) is equally
        // skipped.
        std::fs::write(
            &path,
            format!(
                "[[server]]\naddr = \"short:1\"\npubkey = \"{}\"\n",
                base64::engine::general_purpose::STANDARD.encode([7u8; 16])
            ),
        )
        .expect("write short-key store");
        let store = KnownServers::load_from(&path).expect("load");
        assert_eq!(store.entries(), [] as [KnownServerEntry; 0]);
    }

    /// A pre-existing store at looser permissions (an old create's `0644`, or a
    /// hand-relaxed file) must be tightened to `0600` on the next write — the
    /// creation-time mode alone never fixes one that already exists, and this
    /// file holds the private per-daemon unlock keys.
    #[cfg(unix)]
    #[test]
    fn persist_tightens_a_preexisting_file_to_0600() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "").expect("seed store");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let mut store = KnownServers::load_from(&path).expect("load");
        store.pin("host:9443", &[1u8; 32]).expect("pin");

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the unlock-key store must end up owner-only");
    }

    /// A symlink planted at the store path is refused (`O_NOFOLLOW`) rather
    /// than written through, so another local user cannot divert the unlock
    /// keys into a file they control.
    #[cfg(unix)]
    #[test]
    fn persist_refuses_a_symlink_at_the_store_path() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let store_dir = dir.join("choreographr");
        std::fs::create_dir_all(&store_dir).expect("mkdir");
        let target = dir.join("victim");
        std::fs::write(&target, b"do not touch").expect("write target");
        let path = store_dir.join("known_servers.toml");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        let mut store = KnownServers::load_from(&path).expect("load");
        assert!(
            store.pin("host:9443", &[2u8; 32]).is_err(),
            "a symlink at the store path must be refused"
        );
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"do not touch",
            "the symlink target must be untouched"
        );
    }

    /// A non-regular entry (a directory) at the store path is refused instead
    /// of being written into.
    #[cfg(unix)]
    #[test]
    fn persist_refuses_a_non_regular_store_path() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        std::fs::create_dir_all(&path).expect("mkdir at the store path");

        let mut store = KnownServers::load_from(&path).expect("load");
        assert!(
            store.pin("host:9443", &[3u8; 32]).is_err(),
            "a directory at the store path must be refused"
        );
    }

    /// The LOAD path refuses a symlink too: a planted link to an
    /// attacker-written store must not inject a `pubkey` pin, because a pin is
    /// what steers the next Noise IK handshake — an injected pin would let the
    /// attacker capture credentials by impersonating the daemon. The load
    /// degrades to the empty store (re-confirmed first contact), never to the
    /// symlink target's contents.
    #[cfg(unix)]
    #[test]
    fn load_refuses_a_symlink_at_the_store_path() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let store_dir = dir.join("choreographr");
        std::fs::create_dir_all(&store_dir).expect("mkdir");
        // An attacker-authored store pinning our daemon address to their key.
        let evil = dir.join("evil.toml");
        std::fs::write(
            &evil,
            format!(
                "[[server]]\naddr = \"host:9443\"\npubkey = \"{}\"\n",
                encode_key(&[0xAB; 32])
            ),
        )
        .expect("write attacker store");
        let path = store_dir.join("known_servers.toml");
        std::os::unix::fs::symlink(&evil, &path).expect("symlink");

        let store = KnownServers::load_from(&path).expect("load degrades to empty");
        assert_eq!(
            store.entries(),
            [] as [KnownServerEntry; 0],
            "a symlinked store must not be read (its pin would be attacker-controlled)"
        );
        assert!(
            store.lookup("host:9443").expect("lookup").is_none(),
            "no pin may be injected through a symlinked store"
        );
    }

    // ── migrate_unlock_key_addr ──────────────────────────────────

    /// A legacy socket-path entry is re-addressed to the current path: the
    /// legacy entry disappears but its key lives on verbatim under the new
    /// addr, and a second run is a no-op.
    #[test]
    fn migrate_readdresses_the_legacy_socket_key_to_the_current_path() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let key = [7u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store.set_unlock_key(legacy, &key).expect("seed key");

        assert!(
            store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "the legacy entry must be re-addressed"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.entries().len(),
            1,
            "the legacy entry is gone and no extra entry was created"
        );
        assert_eq!(
            reloaded.unlock_key(current).expect("current key"),
            Some(key),
            "the key must survive verbatim under the current socket path"
        );
        assert!(
            reloaded.unlock_key(legacy).expect("legacy key").is_none(),
            "nothing may remain under the legacy path"
        );

        let mut again = KnownServers::load_from(&path).expect("reload");
        assert!(
            !again
                .migrate_unlock_key_addr(current, legacy)
                .expect("second migrate"),
            "a second run must be a no-op"
        );
    }

    /// The same key recorded under both paths is a duplicate: the legacy entry
    /// is removed and the key stays under the current path.
    #[test]
    fn migrate_removes_a_duplicate_legacy_entry() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let key = [7u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store.set_unlock_key(legacy, &key).expect("seed legacy");
        store.set_unlock_key(current, &key).expect("seed current");

        assert!(
            store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "the duplicate legacy entry must be dropped"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.entries().len(),
            1,
            "only the current-path entry remains"
        );
        assert_eq!(
            reloaded.unlock_key(current).expect("current key"),
            Some(key)
        );
    }

    /// Two DIFFERENT keys are never resolved by the migration: either choice
    /// could destroy the live key, so both entries are left untouched.
    #[test]
    fn migrate_keeps_two_different_keys_untouched() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let legacy_key = [1u8; 32];
        let current_key = [2u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store
            .set_unlock_key(legacy, &legacy_key)
            .expect("seed legacy");
        store
            .set_unlock_key(current, &current_key)
            .expect("seed current");

        assert!(
            !store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "differing keys must leave the store unchanged"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.entries().len(), 2, "both entries survive");
        assert_eq!(
            reloaded.unlock_key(legacy).expect("legacy key"),
            Some(legacy_key)
        );
        assert_eq!(
            reloaded.unlock_key(current).expect("current key"),
            Some(current_key)
        );
    }

    /// No legacy entry (or one with no key) → the store is not rewritten.
    #[test]
    fn migrate_is_a_noop_without_a_legacy_key() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let mut store = KnownServers::load_from(&path).expect("load");
        store.pin("host:9443", &[3u8; 32]).expect("seed tcp pin");
        let before = std::fs::read(&path).expect("read store");

        assert!(
            !store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "nothing to migrate → no-op"
        );
        assert_eq!(
            std::fs::read(&path).expect("read store"),
            before,
            "a no-op must not rewrite the file"
        );

        // A legacy entry that carries only a pin (no unlock key) is not a
        // migration source either.
        store.pin(legacy, &[4u8; 32]).expect("seed keyless legacy");
        assert!(
            !store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "a keyless legacy entry must not be migrated"
        );
    }

    /// A current-path entry that exists without a key (e.g. only a pin) takes
    /// the legacy entry's key, and the legacy entry goes away.
    #[test]
    fn migrate_fills_a_keyless_current_entry_and_drops_the_legacy_one() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let key = [7u8; 32];
        let pk = [5u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store.set_unlock_key(legacy, &key).expect("seed legacy");
        store.pin(current, &pk).expect("seed keyless current");

        assert!(
            store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate"),
            "the key must move onto the current entry"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.entries().len(), 1, "the legacy entry is gone");
        assert_eq!(
            reloaded.unlock_key(current).expect("current key"),
            Some(key)
        );
        assert_eq!(
            reloaded.lookup(current).expect("current pin"),
            Some(pk),
            "the existing entry's pin must be preserved"
        );
    }

    /// `current == legacy` must never take the "duplicate" branch (it would
    /// delete the only entry).
    #[test]
    fn migrate_is_a_noop_when_current_equals_legacy() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let sock = "/tmp/choreographr.sock";
        let key = [7u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store.set_unlock_key(sock, &key).expect("seed");

        assert!(
            !store.migrate_unlock_key_addr(sock, sock).expect("migrate"),
            "equal paths are a no-op"
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(
            reloaded.unlock_key(sock).expect("key"),
            Some(key),
            "the key must never be deleted by the equal-path case"
        );
    }

    /// TCP entries (pin and/or unlock key) are untouched by the migration.
    #[test]
    fn migrate_leaves_tcp_entries_untouched() {
        let (_temp, _guard, dir) = use_temp_config_root();
        let path = dir.join("choreographr").join("known_servers.toml");
        let legacy = "/tmp/choreographr.sock";
        let current = "/run/user/1000/choreographr.sock";
        let key = [7u8; 32];
        let tcp_pin = [6u8; 32];
        let tcp_key = [8u8; 32];
        let mut store = KnownServers::load_from(&path).expect("load");
        store.pin("host:9443", &tcp_pin).expect("pin tcp");
        store
            .set_unlock_key("host:9443", &tcp_key)
            .expect("tcp key");
        store.set_unlock_key(legacy, &key).expect("seed legacy");

        assert!(
            store
                .migrate_unlock_key_addr(current, legacy)
                .expect("migrate")
        );
        let reloaded = KnownServers::load_from(&path).expect("reload");
        assert_eq!(reloaded.entries().len(), 2, "current entry + tcp entry");
        assert_eq!(
            reloaded.lookup("host:9443").expect("tcp pin"),
            Some(tcp_pin)
        );
        assert_eq!(
            reloaded.unlock_key("host:9443").expect("tcp key"),
            Some(tcp_key)
        );
    }

    #[test]
    fn legacy_default_socket_path_is_the_temp_dir_sock() {
        assert_eq!(
            legacy_default_socket_path(),
            std::env::temp_dir()
                .join("choreographr.sock")
                .to_string_lossy()
                .into_owned()
        );
    }
}
