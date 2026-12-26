//! Connect-time keystore handshake and credential-message building.
//!
//! A daemon's credential keystore is TOFU: it adopts a key only through
//! `ClientMessageType::BindKeystore`; `Unlock` is verify-only against that
//! adopted key. This module owns the client half of that design —
//! resolving the unlock key already associated with an address
//! ([`resolve_private_key`], [`try_auto_unlock_key`]), minting and
//! pre-send-recording a fresh binding key for an unbound daemon
//! ([`bind_fresh_daemon`], [`KeystoreAutoBind`]), and building the
//! `AddCredential` message ([`build_add_credential_message`]). The invariant
//! running through all of it: the store is written only on a daemon
//! confirmation (or, for a bind, before send), never optimistically.
//!
//! The add path carries a TYPED plaintext `ServiceCredential` and no key: the
//! daemon encrypts it to its own binding, so the client neither resolves nor
//! transmits an unlock key here. The add still requires the daemon to be
//! unlocked; a locked daemon rejects it.

use base64::Engine as _;
use choreo_keystore::ServiceCredential;
use choreo_proto::ClientMessageType;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::error::ClientError;
use crate::known_servers::KnownServers;
use crate::shell::UnlockMethod;

/// Resolve a private key for an unlock attempt against the daemon at
/// `addr`.
///
/// For `UnlockMethod::Raw`, unlock with the key ALREADY associated with this
/// daemon: the stored `known_servers` `unlock_key`, falling back to the legacy
/// raw `identity.pk` file. The legacy fallback is READ-ONLY: the key is
/// presented to the daemon but not recorded — [`record_unlock_key`] persists
/// it only after the daemon confirms (`Unlocked`). Errors with
/// [`ClientError::NoUnlockKey`] when neither source has a key.
///
/// For `UnlockMethod::Key(key)`, the argument IS the unlock key (base64 of
/// the 32 raw bytes): it is decoded, validated, and returned — WRITE-FREE.
/// The caller records it via [`record_unlock_key`] ONLY when the daemon
/// confirms (`Unlocked` reply); nothing is written to `known_servers` on send.
///
/// # Errors
///
/// Returns [`ClientError`] when the unlock key cannot be loaded
/// (`PrivateKeyInvalid` for a bad stored length, `Io`/`CredentialParse`
/// for store access), or when a `Key`-method key is not valid base64 of
/// exactly 32 bytes.
pub fn resolve_private_key(method: &UnlockMethod, addr: &str) -> Result<Vec<u8>, ClientError> {
    match method {
        UnlockMethod::Raw => {
            info!(addr, "resolving stored unlock key for addr");
            resolve_unlock_key(addr)?
                .map(|k| k.to_vec())
                .ok_or_else(|| ClientError::NoUnlockKey(addr.to_string()))
        }
        UnlockMethod::Key(key) => {
            info!(addr, "unlocking with caller-supplied base64 unlock key");
            // WRITE-FREE: decode + validate only. Recording happens on the
            // daemon's targeted confirmation (record_unlock_key), so a key
            // the daemon rejects never pollutes the store.
            let key = decode_base64_unlock_key(key)?;
            Ok(key.to_vec())
        }
    }
}

/// Decode a caller-supplied base64 unlock key into exactly 32 raw bytes
/// (the same encoding `known_servers.toml` stores). The decoded bytes are
/// zeroized if validation fails, so a bad key never lingers in a freed
/// allocation.
fn decode_base64_unlock_key(key: &str) -> Result<[u8; 32], ClientError> {
    let raw = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(key.trim())
            .map_err(|_| ClientError::PrivateKeyInvalid)?,
    );
    raw.as_slice()
        .try_into()
        .map_err(|_| ClientError::PrivateKeyInvalid)
}

/// Read and validate the raw private key file (`identity.pk`).
/// Returns 32-byte key data.
fn read_raw_private_key() -> Result<Vec<u8>, ClientError> {
    let path = choreo_keystore::paths::private_key_path()
        .map_err(|e| ClientError::PrivateKeyRead(e.to_string()))?;
    let data = std::fs::read(&path).map_err(|e| ClientError::PrivateKeyRead(e.to_string()))?;
    if data.len() != 32 {
        return Err(ClientError::PrivateKeyInvalid);
    }
    Ok(data)
}

/// Read the stored per-daemon unlock key for `addr` from `known_servers`.
/// Internal helper: failures to LOAD the store or DECODE a stored key are
/// non-fatal for the resolution chain (we just fall through to the legacy
/// path), so they are swallowed with a warning here rather than propagated.
fn stored_unlock_key(addr: &str) -> Option<[u8; 32]> {
    match KnownServers::load() {
        Ok(store) => match store.unlock_key(addr) {
            Ok(Some(key)) => {
                info!(addr, "using stored per-daemon unlock key");
                Some(key)
            }
            Ok(None) => None,
            Err(e) => {
                warn!(addr, error = %e, "stored unlock_key failed to decode; ignoring");
                None
            }
        },
        Err(e) => {
            warn!(addr, error = %e, "could not load known_servers store; ignoring stored unlock key");
            None
        }
    }
}

/// Resolve the unlock key ALREADY associated with `addr`: the stored
/// `known_servers` `unlock_key`, falling back to the legacy raw `identity.pk`
/// file. Resolution is READ-ONLY: nothing is written to the store here. The
/// legacy file's key is only presented to the daemon — [`record_unlock_key`]
/// persists it (so `known_servers.toml` becomes the single source of truth)
/// after the daemon confirms (`Unlocked`). Writing it before that would record
/// a key the daemon never accepted — exactly how a bogus entry lands under a
/// fresh address (a moved socket path). `Ok(None)` when neither source has
/// a usable key (daemon stays locked; all session operations still work).
fn resolve_unlock_key(addr: &str) -> Result<Option<[u8; 32]>, ClientError> {
    if let Some(key) = stored_unlock_key(addr) {
        return Ok(Some(key));
    }
    match read_raw_private_key() {
        Ok(key) => {
            let key: [u8; 32] = key
                .as_slice()
                .try_into()
                .map_err(|_| ClientError::PrivateKeyInvalid)?;
            info!(
                addr,
                "using the legacy raw private key (recorded only once the daemon confirms)"
            );
            Ok(Some(key))
        }
        Err(ClientError::PrivateKeyInvalid) => {
            warn!(
                addr,
                "legacy private key file exists but is not 32 bytes; ignoring"
            );
            Ok(None)
        }
        Err(_) => Ok(None), // file absent — nothing to fall back to
    }
}

/// Try to resolve the unlock key for automatic unlock on connect to the
/// daemon at `addr`.
///
/// Resolution order (per-daemon keystore TOFU design):
/// 1. The stored `unlock_key` from the `known_servers` entry for `addr`.
/// 2. LEGACY fallback: the raw `identity.pk` file. It is read-only here — the
///    key is recorded only on the daemon's `Unlocked` confirmation.
///
/// Returns `None` if no key can be resolved, which is fine — the daemon
/// starts locked but all session operations (create, browse, delete) work
/// without unlocking.  Only inference (`RunInput`) requires credentials.
pub fn try_auto_unlock_key(addr: &str) -> Option<Vec<u8>> {
    match resolve_unlock_key(addr) {
        Ok(Some(key)) => Some(key.to_vec()),
        Ok(None) => {
            debug!(
                addr,
                "auto-unlock: no key available (daemon will start locked)"
            );
            None
        }
        Err(e) => {
            warn!(addr, error = %e, "auto-unlock: key resolution failed");
            None
        }
    }
}

/// A resolved connect-time auto-unlock: the `Unlock` message to send and the
/// key it presents.
///
/// Frontends MUST hold [`AutoUnlock::key`] pending and persist it with
/// [`record_unlock_key`] only after the daemon confirms (`Unlocked` /
/// `Bound`) — a rejected key must never be recorded, and an accepted one
/// must be, or a legacy `identity.pk` fallback would be re-read on every
/// connection instead of migrating into `known_servers`.
#[derive(Debug)]
pub struct AutoUnlock {
    /// The raw 32-byte key carried by [`AutoUnlock::message`]; hold it pending
    /// until the daemon's `Unlocked`/`Bound` reply, then pass it to
    /// [`record_unlock_key`].
    pub key: Vec<u8>,
    /// The `Unlock` message to send as-is.
    pub message: ClientMessageType,
}

/// Resolve the key already associated with `addr` and build the connect-time
/// `Unlock` message for it.
///
/// This is the one shared entry point for the connect-time auto-unlock so no
/// frontend can send the message while forgetting the key it must hold
/// pending (the confirm-then-record half of the TOFU contract).
///
/// Returns `None` when no key resolves (neither a stored `known_servers`
/// `unlock_key` nor the legacy `identity.pk` file): the daemon stays locked
/// and session operations still work. The caller must send
/// [`AutoUnlock::message`] and, on the daemon's confirmation, persist
/// [`AutoUnlock::key`] with [`record_unlock_key`] — see [`AutoUnlock`].
#[must_use]
pub fn prepare_auto_unlock(addr: &str) -> Option<AutoUnlock> {
    let key = try_auto_unlock_key(addr)?;
    let message = ClientMessageType::Unlock {
        private_key: key.clone(),
    };
    Some(AutoUnlock { key, message })
}

/// Persist the per-daemon unlock key for `addr` into the `known_servers`
/// store. Legacy files are NEVER touched: no comparison, no deletion —
/// `known_servers.toml` simply supersedes them once it holds the key.
///
/// Callers MUST only invoke this after the daemon CONFIRMED the key (an
/// `Unlocked` or `CredentialAdded` reply) — never on send.
///
/// # Errors
///
/// Returns [`ClientError::PrivateKeyInvalid`] if `key` is not exactly 32
/// bytes, and [`ClientError::Io`] if the store cannot be read or written.
pub fn record_unlock_key(addr: &str, key: &[u8]) -> Result<(), ClientError> {
    let key: [u8; 32] = key.try_into().map_err(|_| ClientError::PrivateKeyInvalid)?;
    KnownServers::load()?.set_unlock_key(addr, &key)?;
    Ok(())
}

fn parse_credential(
    credential_type: &str,
    fields: &[String],
) -> Result<ServiceCredential, ClientError> {
    match credential_type {
        "api_key" => {
            if fields.is_empty() {
                return Err(ClientError::CredentialParse(
                    "missing api_key field".to_string(),
                ));
            }
            // The len check above guarantees field 0 exists; first() keeps
            // the access total instead of panicking on a logic bug.
            Ok(ServiceCredential::ApiKey {
                key: fields.first().cloned().ok_or_else(|| {
                    ClientError::CredentialParse("missing api_key field".to_string())
                })?,
            })
        }
        "x" => {
            if fields.len() < 5 {
                return Err(ClientError::CredentialParse(
                    "missing X credential fields".to_string(),
                ));
            }
            let bearer = match fields.get(4) {
                Some(v) if v == "-" => None,
                Some(v) => Some(v.clone()),
                None => None,
            };
            // The len() >= 5 guard above bounds-guarantees every field;
            // the closure keeps each access total instead of indexing.
            let field = |i: usize| -> Result<String, ClientError> {
                fields.get(i).cloned().ok_or_else(|| {
                    ClientError::CredentialParse("missing X credential fields".to_string())
                })
            };
            Ok(ServiceCredential::X {
                api_key: field(0)?,
                api_key_secret: field(1)?,
                access_token: field(2)?,
                access_token_secret: field(3)?,
                bearer_token: bearer,
            })
        }
        other => Err(ClientError::CredentialParse(format!(
            "unknown credential type: {other}"
        ))),
    }
}

/// Prepare an AUTO-BIND of a freshly connected daemon whose keystore is
/// unbound (learned from the subscribe-time lock state, or from a
/// `KeystoreUnbound` reply to an auto-unlock attempt).
///
/// A brand-new 32-byte CSPRNG key is minted with `rand` and recorded into
/// `known_servers` for `addr` BEFORE the `BindKeystore` message is returned —
/// pre-send recording is CORRECT for bind (unlike unlock/add): an unbound
/// daemon adopts whatever key arrives first, so if the confirmation is lost
/// the recorded key still matches the binding, and there is nothing to
/// overwrite. The returned `(key, message)` pair is sent as-is; the caller
/// MUST confirm on the targeted `DaemonMessageType::Bound` reply via
/// [`record_unlock_key`] (a no-op-safe re-record of the already-persisted
/// key) to keep the pending-flow contract uniform.
///
/// Pre-held keys (stored or legacy) are NEVER used to bind: the binding must
/// always be fresh so a recorded key is provably the one the daemon adopted.
/// If the key cannot be persisted pre-send the bind is REFUSED — sending an
/// unrecorded bind key risks an unrecoverable orphaned binding.
///
/// # Errors
///
/// Returns [`ClientError::Io`] if the fresh bind key cannot be recorded
/// into the store pre-send (the bind is then REFUSED, per the doc above).
pub fn bind_fresh_daemon(addr: &str) -> Result<([u8; 32], ClientMessageType), ClientError> {
    // CSPRNG via rand's thread-local generator: the binding key is the root
    // of the daemon's credential confidentiality, so it must never be
    // predictable or reused.
    let fresh: [u8; 32] = rand::random();
    info!(
        addr,
        "minted fresh random keystore binding key for unbound daemon"
    );
    // Pre-send record is MANDATORY here (not best-effort): see doc above.
    KnownServers::load()?.set_unlock_key(addr, &fresh)?;
    debug!(addr, "recorded fresh bind key into known_servers pre-send");
    let msg = ClientMessageType::BindKeystore {
        key: fresh.to_vec(),
    };
    Ok((fresh, msg))
}

/// Build an `AddCredential` message from typed field strings: parse the
/// credential, then delegate to [`build_add_credential_from_credential`].
/// The caller-supplied field strings (which may hold a secret, e.g. the API
/// key) are zeroized once parsing has consumed them.
///
/// # Errors
///
/// Returns [`ClientError::CredentialParse`] if the credential fields do
/// not parse for `credential_type`.
// needless_pass_by_value waived: pub API — TUI/GUI/IM callers pass owned
// field strings (which get zeroized) and rely on this signature.
#[expect(clippy::needless_pass_by_value)]
pub fn build_add_credential_message(
    service: String,
    credential_type: String,
    fields: Vec<String>,
) -> Result<ClientMessageType, ClientError> {
    debug!(service, credential_type, "building add credential message");
    let credential = parse_credential(&credential_type, &fields)?;
    // Parse first, then hand off to the shared builder. The caller's field
    // strings (which may hold a typed secret, e.g. an API key) are zeroized
    // here once parsing is done — the parsed credential zeroizes itself on
    // drop via `#[zeroize(drop)]` in choreo-shared.
    let mut fields = fields;
    let result = build_add_credential_from_credential(service, credential);
    for field in &mut fields {
        field.zeroize();
    }
    result
}

/// One-per-connection keystore AUTO-BIND state machine, shared by the TUI and
/// GUI frontends so they cannot drift apart on the bind-loop policy.
///
/// WHY a latch at all: a `KeystoreUnbound` report can arrive twice on one
/// connection (subscribe-time lock-state push, then the reply to a failed
/// auto-unlock). Minting a fresh key per report would churn bindings against
/// a daemon we no longer understand, so only the FIRST report triggers a
/// bind; later ones are surfaced by the caller as an error — reconnecting is
/// the retry path, not re-minting.
///
/// The latch lives HERE, not in the frontend state, because the policy
/// ("at most one bind attempt per connection") is shared and easy to get
/// subtly wrong — exactly the kind of duplication the hoist exists to kill.
/// `Clone`/`Copy` so frontends whose state types derive them can embed it;
/// the latch is a plain bool, so clones behave exactly as expected.
#[derive(Clone, Copy, Debug)]
pub struct KeystoreAutoBind {
    /// Whether a `BindKeystore` has already been minted on this connection.
    /// Single-bit, never reset: the connection must be re-established to
    /// clear it (the frontends hold this struct in per-connection state).
    attempted: bool,
}

impl Default for KeystoreAutoBind {
    fn default() -> Self {
        Self::new()
    }
}

impl KeystoreAutoBind {
    /// Fresh state for a new connection: no bind attempted yet.
    #[must_use]
    pub fn new() -> Self {
        Self { attempted: false }
    }

    /// Test/diagnostic accessor: has a bind already been attempted?
    #[must_use]
    pub fn attempted(&self) -> bool {
        self.attempted
    }

    /// Handle a `KeystoreUnbound` report from the daemon.
    ///
    /// - `Ok(Some((key, message)))` — FIRST report on this connection: a
    ///   fresh key was minted and recorded into `known_servers` PRE-SEND (see
    ///   [`bind_fresh_daemon`] for why pre-send recording is mandatory) and
    ///   the caller MUST send `message` and hold `key` pending for the
    ///   targeted `Bound` confirmation.
    /// - `Ok(None)` — a bind was already attempted; do NOT re-bind (the
    ///   bind-loop guard). The caller surfaces its own error UI.
    /// - `Err(ClientError)` — the pre-send store write was refused; no
    ///   `BindKeystore` exists, so sending nothing is the only safe outcome.
    ///   The latch stays set: a store that refused once is not going to
    ///   accept on the next report, and the caller's reconnect path retries
    ///   with fresh state.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if the fresh bind key cannot be recorded
    /// pre-send (the latch stays set; see the doc above).
    pub fn on_unbound(
        &mut self,
        addr: &str,
    ) -> Result<Option<([u8; 32], ClientMessageType)>, ClientError> {
        if self.attempted {
            // Bind-loop guard: never re-mint against a daemon that is still
            // unbound after one bind. Re-minting could overwrite a binding
            // whose confirmation was merely lost in flight.
            warn!(
                addr,
                "keystore still unbound after a bind attempt; not re-binding"
            );
            return Ok(None);
        }
        // Set the latch BEFORE the mint: a bind is "attempted" from the
        // moment we commit to one, so a failure path still counts as the
        // connection's one attempt.
        self.attempted = true;
        bind_fresh_daemon(addr).map(Some)
    }
}

/// The outcome of one shared auto-bind attempt — see
/// [`attempt_keystore_auto_bind`] for the policy and the delivery-contract
/// comments on each variant.
///
/// Not `Clone`: [`AutoBindAttempt::Failed`] carries the structured
/// [`ClientError`] (so a frontend CAN distinguish a refused pre-send persist
/// from a store load failure) and the minted key material in
/// [`AutoBindAttempt::Bind`] must not be silently duplicated.
#[derive(Debug)]
pub enum AutoBindAttempt {
    /// A fresh bind key was minted and recorded into `known_servers` PRE-SEND.
    /// The caller MUST send `msg` and hold `key` in its pending-key lifecycle
    /// for the targeted `DaemonMessageType::Bound` confirmation (`record_unlock_key`
    /// re-records the already-persisted key, so the confirm is a no-op-safe
    /// uniform path).
    Bind {
        /// The freshly-minted binding key, recorded into `known_servers`
        /// before the message is sent.
        key: [u8; 32],
        /// The `BindKeystore` message carrying that same key. Boxed so this
        /// variant does not bloat every `AutoBindAttempt` value — a
        /// `ClientMessageType` is large (it inlines a credential), and this
        /// one-shot outcome is small and moved, not copied.
        msg: Box<ClientMessageType>,
    },
    /// Bind-loop guard: a `BindKeystore` was already minted on this
    /// connection. The caller must NOT re-mint; it surfaces its own
    /// "reconnect to retry" UI.
    Suppressed,
    /// The pre-send persist (or store load) was REFUSED, so no
    /// `BindKeystore` was built — sending nothing is the only safe outcome
    /// (an unrecorded bind key risks an unrecoverable orphaned binding).
    /// The latch stays set; the caller surfaces the error (structured, not a
    /// pre-flattened string — keep the cause type for future UI branching).
    Failed {
        /// The structured error that refused the bind (a store load or
        /// pre-send persist failure).
        error: ClientError,
    },
}

/// Trigger the once-per-connection auto-bind of an unbound daemon — the
/// SHARED implementation behind the `KeystoreUnbound` operation reply and the
/// `Keystore { Unbound }` status push in every frontend, so the mint/pre-send
/// record/latch policy lives in exactly one place. Frontends keep only the
/// UI mapping: `Bind` → send + hold the key pending, `Suppressed` → surface
/// "reconnect to retry", `Failed` → surface the error.
///
/// See [`KeystoreAutoBind::on_unbound`] for the underlying latch semantics;
/// all `tracing` observability (bind made / suppressed / refused, with the
/// address) is emitted HERE so the policy is fully described by the shared
/// function, never by a copy of it.
#[must_use]
pub fn attempt_keystore_auto_bind(bind: &mut KeystoreAutoBind, addr: &str) -> AutoBindAttempt {
    match bind.on_unbound(addr) {
        Ok(Some((key, msg))) => {
            info!(addr, "auto-binding unbound daemon with a fresh key");
            AutoBindAttempt::Bind {
                key,
                msg: Box::new(msg),
            }
        }
        // The warn log for the suppression already happened in `on_unbound`.
        Ok(None) => AutoBindAttempt::Suppressed,
        Err(e) => {
            warn!(addr, error = %e, "auto-bind failed");
            AutoBindAttempt::Failed { error: e }
        }
    }
}

/// Build an `AddCredential` message carrying an already-parsed credential.
///
/// The credential is moved onto the wire as a TYPED plaintext value — no key
/// is resolved and nothing is encrypted client-side: the daemon encrypts it to
/// its own binding public key. The daemon must already be UNLOCKED; a locked
/// daemon rejects the request and the frontend surfaces the error.
///
/// # Errors
///
/// This builder is infallible today (it neither resolves a key nor encrypts),
/// but keeps the [`Result`] return so callers (and the typos surface) do not
/// change if a fallible step is added later.
pub fn build_add_credential_from_credential(
    service: String,
    credential: ServiceCredential,
) -> Result<ClientMessageType, ClientError> {
    debug!(
        service,
        "building add credential message from parsed credential"
    );
    Ok(ClientMessageType::AddCredential {
        service,
        credential: Box::new(credential),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_credential_api_key() {
        let cred = parse_credential("api_key", &["sk-test".into()]).unwrap();
        assert!(matches!(cred, ServiceCredential::ApiKey { ref key } if key == "sk-test"));
    }

    #[test]
    fn parse_credential_api_key_missing_field() {
        let result = parse_credential("api_key", &[]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_credential_x() {
        let fields = vec![
            "ak".into(),
            "aks".into(),
            "at".into(),
            "ats".into(),
            "-".into(),
        ];
        let cred = parse_credential("x", &fields).unwrap();
        let view = cred.as_x().unwrap();
        assert_eq!(view.api_key, "ak");
        assert_eq!(view.api_key_secret, "aks");
        assert_eq!(view.access_token, "at");
        assert_eq!(view.access_token_secret, "ats");
        assert!(view.bearer_token.is_none());
    }

    #[test]
    fn parse_credential_x_with_bearer() {
        let fields = vec![
            "ak".into(),
            "aks".into(),
            "at".into(),
            "ats".into(),
            "bt".into(),
        ];
        let cred = parse_credential("x", &fields).unwrap();
        let view = cred.as_x().unwrap();
        assert_eq!(view.bearer_token, Some("bt"));
    }

    #[test]
    fn parse_credential_x_missing_fields() {
        let fields = vec!["ak".into(), "aks".into(), "at".into()];
        let result = parse_credential("x", &fields);
        assert!(result.is_err());
    }

    #[test]
    fn parse_credential_unknown_type() {
        let result = parse_credential("unknown", &[]);
        assert!(result.is_err());
    }

    // ── try_auto_unlock_key tests ──────────────────────────────────

    #[test]
    fn try_auto_unlock_key_with_raw_key() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (_, sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), sk).unwrap();

        assert_eq!(try_auto_unlock_key("local.sock"), Some(sk.to_vec()));

        // Resolution is READ-ONLY: the legacy key is presented to the daemon
        // but not written to known_servers.toml — only the daemon-confirmed
        // `record_unlock_key` persists it (a pre-confirmation write would
        // record a key the daemon may reject, e.g. under a moved socket path).
        let store = KnownServers::load().unwrap();
        assert_eq!(store.unlock_key("local.sock").unwrap(), None);
        assert_eq!(store.entries(), &[] as &[crate::KnownServerEntry]);
        assert!(dir.path().join("choreographr/identity.pk").exists());
    }

    #[test]
    fn try_auto_unlock_key_with_invalid_raw_key_length() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        // Write a file that isn't 32 bytes
        std::fs::write(dir.path().join("choreographr/identity.pk"), b"not 32 bytes").unwrap();

        assert!(try_auto_unlock_key("local.sock").is_none());
    }

    /// The stored per-daemon unlock key WINS over the legacy files: this is
    /// the target-state resolution order.
    #[test]
    fn try_auto_unlock_key_stored_key_beats_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (_, legacy_sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), legacy_sk).unwrap();

        let mut store = KnownServers::load().unwrap();
        let stored_key: [u8; 32] = [9u8; 32];
        store.set_unlock_key("daemon-a:9443", &stored_key).unwrap();

        assert_eq!(
            try_auto_unlock_key("daemon-a:9443"),
            Some(stored_key.to_vec())
        );
        // A different addr with no stored key still falls back to legacy.
        assert_eq!(
            try_auto_unlock_key("daemon-b:9443"),
            Some(legacy_sk.to_vec())
        );
    }

    /// The shared connect-time helper pairs the resolved key with the `Unlock`
    /// message that carries it, so a frontend cannot send the message while
    /// dropping the key it must hold pending for the confirm-then-record step.
    #[test]
    fn prepare_auto_unlock_pairs_the_key_and_message() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (_, legacy_sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), legacy_sk).unwrap();

        let unlock = prepare_auto_unlock("daemon-a:9443").expect("legacy key resolves");
        assert_eq!(unlock.key, legacy_sk.to_vec());
        match unlock.message {
            ClientMessageType::Unlock { private_key } => {
                assert_eq!(private_key, legacy_sk.to_vec());
            }
            other => panic!("expected Unlock, got {other:?}"),
        }
        // The helper itself is READ-ONLY: recording is the caller's half, once
        // the daemon confirms the presented key.
        assert_eq!(
            KnownServers::load()
                .unwrap()
                .unlock_key("daemon-a:9443")
                .unwrap(),
            None
        );
        record_unlock_key("daemon-a:9443", &unlock.key).unwrap();
        assert_eq!(
            KnownServers::load()
                .unwrap()
                .unlock_key("daemon-a:9443")
                .unwrap(),
            Some(legacy_sk)
        );
    }

    /// With neither a stored key nor a legacy `identity.pk`, there is nothing
    /// to auto-unlock with — the daemon stays locked.
    #[test]
    fn prepare_auto_unlock_is_none_without_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        assert!(prepare_auto_unlock("daemon-a:9443").is_none());
    }

    // ── resolve_private_key tests ──────────────────────────────────

    #[test]
    fn resolve_raw_prefers_stored_then_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (_, legacy_sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), legacy_sk).unwrap();

        // No stored key: legacy raw file resolves.
        assert_eq!(
            resolve_private_key(&UnlockMethod::Raw, "d:1").unwrap(),
            legacy_sk.to_vec()
        );

        // Stored key beats the raw file.
        let stored: [u8; 32] = [7u8; 32];
        let mut store = KnownServers::load().unwrap();
        store.set_unlock_key("d:1", &stored).unwrap();
        assert_eq!(
            resolve_private_key(&UnlockMethod::Raw, "d:1").unwrap(),
            stored.to_vec()
        );
    }

    /// `/unlock <key>`: the argument IS the unlock key (base64 of the 32 raw
    /// bytes) — WRITE-FREE: it is decoded, validated, and returned, but NOT
    /// recorded pre-send. Recording happens only on the daemon's targeted
    /// confirmation (`record_unlock_key`).
    #[test]
    fn resolve_key_does_not_record_supplied_key_into_store() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let key: [u8; 32] = [21u8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(key);
        assert_eq!(
            resolve_private_key(&UnlockMethod::Key(b64), "d:1").unwrap(),
            key.to_vec()
        );
        // Write-free: even a fresh load sees nothing recorded for the addr —
        // a rejected key must never pollute the store.
        let store = KnownServers::load().unwrap();
        assert_eq!(store.unlock_key("d:1").unwrap(), None);
    }

    /// A supplied key that is not base64 — or not exactly 32 bytes once
    /// decoded — is rejected.
    #[test]
    fn resolve_key_rejects_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        assert!(resolve_private_key(&UnlockMethod::Key("not base64!!!".into()), "d:1").is_err());
        let short = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
        assert!(resolve_private_key(&UnlockMethod::Key(short), "d:1").is_err());
        // Nothing was recorded for the rejected inputs.
        assert_eq!(
            KnownServers::load().unwrap().unlock_key("d:1").unwrap(),
            None
        );
    }

    /// `/unlock` (Raw) with neither a stored key nor a legacy file is a
    /// clear `NoUnlockKey` error, not a silent failure.
    #[test]
    fn resolve_raw_without_any_key_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        assert!(matches!(
            resolve_private_key(&UnlockMethod::Raw, "d:1"),
            Err(ClientError::NoUnlockKey(_))
        ));
    }

    // ── build_add_credential_message tests ─────────────────────────

    /// The builder no longer resolves a key, encrypts, or takes an address:
    /// it parses the field strings into a TYPED credential and puts it on the
    /// wire verbatim. Pin the exact `AddCredential { service, credential }`
    /// shape so a future change cannot silently reintroduce a ciphertext
    /// field or a key.
    #[test]
    fn build_add_credential_carries_typed_api_key_without_a_key() {
        let msg =
            build_add_credential_message("svc".into(), "api_key".into(), vec!["k".into()]).unwrap();
        match msg {
            ClientMessageType::AddCredential {
                service,
                credential,
            } => {
                assert_eq!(service, "svc");
                assert!(
                    matches!(*credential, ServiceCredential::ApiKey { ref key } if key == "k"),
                    "the credential must travel typed and unencrypted, got {credential:?}"
                );
            }
            other => panic!("expected AddCredential, got {other:?}"),
        }
    }

    #[test]
    fn build_add_credential_carries_typed_x_credential() {
        let fields = vec![
            "ak".into(),
            "aks".into(),
            "at".into(),
            "ats".into(),
            "-".into(),
        ];
        let msg = build_add_credential_message("twitter".into(), "x".into(), fields).unwrap();
        let ClientMessageType::AddCredential {
            service,
            credential,
        } = msg
        else {
            panic!("expected AddCredential");
        };
        assert_eq!(service, "twitter");
        let view = credential.as_x().expect("expected X credential");
        assert_eq!(view.api_key, "ak");
        assert!(view.bearer_token.is_none());
    }

    #[test]
    fn build_add_credential_rejects_unparseable_fields() {
        assert!(matches!(
            build_add_credential_message("svc".into(), "api_key".into(), vec![]),
            Err(ClientError::CredentialParse(_))
        ));
    }

    /// `bind_fresh_daemon`: mints a FRESH CSPRNG key (never the stored or
    /// legacy key), records it into `known_servers` PRE-SEND (so a lost
    /// confirmation cannot orphan the binding), and returns the
    /// `BindKeystore` message carrying exactly that key.
    #[test]
    fn bind_fresh_daemon_mints_fresh_key_records_pre_send_and_returns_message() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        // Pre-existing stored + legacy keys: bind must NOT use either.
        let stored: [u8; 32] = [30u8; 32];
        let mut store = KnownServers::load().unwrap();
        store.set_unlock_key("d:1", &stored).unwrap();
        let (_, legacy_sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), legacy_sk).unwrap();

        let (key, msg) = bind_fresh_daemon("d:1").unwrap();
        assert_ne!(key, stored, "bind must NEVER reuse a stored key");
        assert_ne!(key, legacy_sk, "bind must NEVER reuse the legacy key");
        match &msg {
            ClientMessageType::BindKeystore { key: wire_key } => {
                assert_eq!(wire_key, &key.to_vec(), "message carries the minted key");
            }
            other => panic!("expected BindKeystore, got {other:?}"),
        }
        // Pre-send record: on disk BEFORE any daemon confirmation.
        let recorded = KnownServers::load().unwrap().unlock_key("d:1").unwrap();
        assert_eq!(recorded, Some(key));

        // The pending-flow contract: confirming on the targeted `Bound` reply
        // via record_unlock_key re-records the SAME key (idempotent).
        record_unlock_key("d:1", &key).unwrap();
        assert_eq!(
            KnownServers::load().unwrap().unlock_key("d:1").unwrap(),
            Some(key)
        );
    }

    /// Two consecutive binds of the same addr mint DIFFERENT keys (fresh
    /// CSPRNG every time — never a cached/reused value).
    #[test]
    fn bind_fresh_daemon_always_mints_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (k1, _) = bind_fresh_daemon("d:1").unwrap();
        let (k2, _) = bind_fresh_daemon("d:1").unwrap();
        assert_ne!(k1, k2, "each bind must mint a fresh key");
    }

    // ── record_unlock_key tests ────────────────────────────────────

    #[test]
    fn record_unlock_key_persists_to_known_servers() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let key: [u8; 32] = [11u8; 32];
        record_unlock_key("unix:///run/choreo.sock", &key).unwrap();

        // Persisted: a fresh load sees the key (this is the unix-socket
        // carrier case — the entry was created with no pubkey).
        let store = KnownServers::load().unwrap();
        assert_eq!(
            store.unlock_key("unix:///run/choreo.sock").unwrap(),
            Some(key)
        );
        let entry = store
            .entries()
            .iter()
            .find(|e| e.addr == "unix:///run/choreo.sock")
            .unwrap();
        assert!(entry.pubkey.is_none(), "carrier entry must have no pin");
    }

    /// Legacy files are NEVER deleted by `record_unlock_key` (or anything
    /// else): `known_servers.toml` supersedes them, but they stay on disk.
    #[test]
    fn record_unlock_key_never_touches_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let (_, sk) = choreo_keystore::crypto::generate_keypair();
        std::fs::write(dir.path().join("choreographr/identity.pk"), sk).unwrap();

        let other: [u8; 32] = [12u8; 32];
        record_unlock_key("d:1", &other).unwrap();

        // The record is in place and the legacy file is untouched.
        assert!(dir.path().join("choreographr/identity.pk").exists());
        let store = KnownServers::load().unwrap();
        assert_eq!(store.unlock_key("d:1").unwrap(), Some(other));
    }

    #[test]
    fn record_unlock_key_rejects_non_32_byte_key() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        assert!(record_unlock_key("d:1", b"short").is_err());
    }

    // ── KeystoreAutoBind tests ─────────────────────────────────────

    #[test]
    fn auto_bind_first_call_binds_and_records() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let mut bind = KeystoreAutoBind::new();
        assert!(!bind.attempted());
        let (key, msg) = bind
            .on_unbound("bind-test:1")
            .unwrap()
            .expect("first call binds");
        assert!(bind.attempted(), "the latch is set after the first report");

        // The minted key is recorded into known_servers PRE-SEND, and the
        // returned message carries exactly that key.
        let ClientMessageType::BindKeystore { key: sent } = msg else {
            panic!("auto-bind must produce BindKeystore");
        };
        assert_eq!(sent, key.to_vec());
        let store = KnownServers::load().unwrap();
        assert_eq!(store.unlock_key("bind-test:1").unwrap(), Some(key));
    }

    #[test]
    fn auto_bind_second_call_never_rebinds() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let mut bind = KeystoreAutoBind::new();
        let (first_key, _) = bind
            .on_unbound("bind-test:2")
            .unwrap()
            .expect("first call binds");

        // A second report must return Ok(None) — no re-bind, and the
        // known_servers record is untouched (same key as the first bind).
        assert!(bind.on_unbound("bind-test:2").unwrap().is_none());
        let store = KnownServers::load().unwrap();
        assert_eq!(
            store.unlock_key("bind-test:2").unwrap(),
            Some(first_key),
            "the recorded key is never replaced by a second report"
        );
    }

    #[test]
    fn auto_bind_store_failure_propagates_and_latches() {
        // Point the config root at an existing FILE: config_dir() resolves to
        // `<file>/choreographr`, which cannot be created, so the mandatory
        // pre-send store write fails and the bind is refused.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"blocker").unwrap();
        let _guard = choreo_keystore::paths::TestConfigGuard::set_root(Some(blocker.clone()));

        let mut bind = KeystoreAutoBind::new();
        // The error must propagate, not be swallowed into a bind.
        let _err = bind.on_unbound("bind-fail:1").unwrap_err();
        // The failed attempt still consumed the connection's one bind.
        assert!(bind.attempted());
        assert!(bind.on_unbound("bind-fail:1").unwrap().is_none());
    }

    /// `attempt_keystore_auto_bind` (the SHARED trigger behind both
    /// frontends): the first call returns `Bind` with the minted key, the
    /// second returns the `Suppressed` bind-loop guard, and a refused
    /// pre-send persist surfaces as `Failed` — the policy every frontend
    /// inherits from this one site.
    #[test]
    fn attempt_keystore_auto_bind_maps_the_three_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            choreo_keystore::paths::TestConfigGuard::set_root(Some(dir.path().to_path_buf()));
        std::fs::create_dir_all(dir.path().join("choreographr")).unwrap();

        let mut bind = KeystoreAutoBind::new();
        let first = attempt_keystore_auto_bind(&mut bind, "attempt-test:1");
        let AutoBindAttempt::Bind { key, msg } = &first else {
            panic!("first attempt must bind, got {first:?}");
        };
        let ClientMessageType::BindKeystore { key: wire_key } = msg.as_ref() else {
            panic!("bind attempt must carry a BindKeystore message, got {msg:?}");
        };
        assert_eq!(
            wire_key,
            &key.to_vec(),
            "the message carries the minted key"
        );
        // Pre-send record: the shared trigger persisted the key into
        // known_servers BEFORE returning, so a lost confirmation still leaves
        // a matching record.
        let recorded = KnownServers::load()
            .unwrap()
            .unlock_key("attempt-test:1")
            .unwrap();
        assert_eq!(recorded, Some(*key));

        // Second attempt: the bind-loop guard exposes as `Suppressed`, so the
        // callers surface their own reconnect-to-retry UI and never re-mint.
        let second = attempt_keystore_auto_bind(&mut bind, "attempt-test:1");
        assert!(
            matches!(second, AutoBindAttempt::Suppressed),
            "the bind-loop guard must suppress, got {second:?}"
        );

        // Refused store: a blocker file in place of the config directory makes
        // the pre-send store write fail → `Failed` with the error text, and
        // the latch still counts the attempt as the connection's one bind.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"blocker").unwrap();
        let _guard = choreo_keystore::paths::TestConfigGuard::set_root(Some(blocker.clone()));
        let mut bind = KeystoreAutoBind::new();
        let failed = attempt_keystore_auto_bind(&mut bind, "attempt-fail:1");
        let AutoBindAttempt::Failed { error } = &failed else {
            panic!("refused store must surface as Failed, got {failed:?}");
        };
        assert!(
            !error.to_string().is_empty(),
            "the failure is surfaced with context"
        );
        assert!(bind.attempted(), "the failed attempt consumed the latch");
    }
}
