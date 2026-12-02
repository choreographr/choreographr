//! Minting and publishing a new transport secret key.
//!
//! [`ensure_transport_keypair`] is the daemon's start-up behaviour and nothing
//! else's: it loads an existing identity when there is one and otherwise
//! generates one, serializing concurrent starts behind an advisory file lock so
//! two instances converge on ONE identity rather than each enrolling a key the
//! other will never present.
//!
//! # Why the lock is a sidecar file, not the secret itself
//!
//! The serialization lock lives on `transport.sec.lock`, never on
//! `transport.sec`, and no step of generation reads the secret through a second
//! handle. Windows byte-range locks (`LockFileEx`) are **mandatory**: while one
//! is held, *any* second handle — another process's, or another handle in the
//! same process — fails to read or write that range with
//! `ERROR_LOCK_VIOLATION` (os error 33). Locking the secret would therefore
//! break both things generation does to it: the re-check that reads the secret
//! while the lock is held, and the atomic publish, whose rename replaces the
//! very file the lock is on (see `choreo-daemon`'s `db::backup` module for the
//! same hazard on redb's whole-file lock). POSIX locks are advisory, so the
//! identical code works on Linux and macOS — which is how a first-run failure
//! can be invisible everywhere except Windows.
//!
//! The lock file is deliberately left in place after a run: its lifetime is the
//! kernel's (released when the handle closes, including on process death), and
//! unlinking it would let one starter delete a file another is about to lock.

use tracing::{debug, info};

use super::encoding::encode_secret;
use super::load::load_secret_key;
use super::{TransportSecretKey, keypair_from_secret, transport_sec_path};
use crate::error::TransportError;

/// Generate a new X25519 keypair for the Noise transport.
///
/// The secret is returned already wrapped, so no bare `[u8; 32]` copy of it
/// exists outside the wiping type: `StaticSecret` itself zeroizes on drop, and
/// its byte form is moved straight into the wrapper.
fn generate_keypair() -> (TransportSecretKey, [u8; 32]) {
    let secret = x25519_dalek::StaticSecret::random_from_rng(&mut rand::rng());
    let public = x25519_dalek::PublicKey::from(&secret);
    (
        TransportSecretKey::from(secret.to_bytes()),
        public.to_bytes(),
    )
}

/// Ensure that a Noise transport keypair exists at the standard path
/// (~/.config/choreographr/transport.sec).
///
/// If the secret file exists and decodes (base64, or a legacy raw 32-byte key),
/// loads it and returns it paired with the public key **derived** from it.
/// Otherwise generates a new X25519 keypair and writes the secret as base64
/// text.
///
/// The secret is the only *identity* file it writes: there is no public-key
/// file, since the public half is derived from the secret on every load. Alongside
/// it, generation creates and leaves a `transport.sec.lock` sidecar that carries
/// the generation lock and no data (see the module docs on why the lock is not
/// taken on the secret).
///
/// Generating is the daemon's startup behaviour and nothing else's; a query that
/// must not mint an identity uses [`super::load_transport_keypair`] instead.
///
/// A secret file that exists but does not decode is reported as
/// [`TransportError::InvalidSecretKey`] and left untouched; it is never
/// overwritten with a freshly generated key.
///
/// Returns (`secret_key`, `public_key`).
///
/// # Errors
///
/// Returns [`TransportError`] on config-directory resolution, file I/O,
/// lock/unlock failures, or an unparseable secret key file.
pub fn ensure_transport_keypair() -> Result<(TransportSecretKey, [u8; 32]), TransportError> {
    let sec_path = transport_sec_path()?;

    // Fast path: a loadable secret means the keypair already exists, so this
    // takes no lock at all on the common start-up path.
    if let Some(sk) = load_secret_key(&sec_path)? {
        debug!("loaded existing transport secret key");
        return Ok(keypair_from_secret(sk));
    }

    let (secret, public) = generate_keypair();
    if let Some(parent) = sec_path.parent() {
        // Narrow the directory BEFORE anything is written into it: the secret
        // is the instance's identity, and `ensure_private_dir` both creates it
        // owner-only (0700) and refuses one owned by another user — never write
        // a secret into a directory somebody else controls.
        choreo_shared::perm::ensure_private_dir(parent)?;
    }

    // Advisory exclusive lock (std::fs::File::lock, stable since 1.89) so
    // concurrently-starting processes serialize keypair generation. It is taken
    // on the sidecar lock file, NOT on the secret: Windows byte-range locks are
    // mandatory, so a lock on the secret would fail both the re-check below
    // (a read through a second handle) and the publish (a rename over the
    // locked file). See the module docs.
    let sec_lock = lock_generation(&sec_path)?;

    // Re-check under the lock: a concurrent process may have written a valid
    // key while we waited, in which case its key wins and ours is discarded —
    // two instances starting together must converge on ONE identity, or the
    // second one's ACL entry would never match the key it presents. Nothing is
    // open on the secret here, so this is an ordinary unlocked read of whatever
    // the winner published (publishing renames a complete file into place, so
    // this can never observe a torn one).
    let write_result = (|| -> Result<(TransportSecretKey, [u8; 32]), TransportError> {
        if let Some(sk) = load_secret_key(&sec_path)? {
            debug!("loaded existing transport secret key (written concurrently)");
            return Ok(keypair_from_secret(sk));
        }
        // Publish the secret atomically (sibling temp file, fsync, rename): a
        // crash mid-write leaves either no secret (which regenerates) or a
        // complete one, never a truncated file whose bytes are not a key.
        // The secret is the whole on-disk identity: the public half is derived
        // from it on every load, so no second file is written to disagree with
        // it (and no crash can leave one half behind the other).
        //
        // `encode_secret` returns a wiping buffer: base64 of a secret is the
        // secret, so the text must not outlive the write un-erased.
        let encoded = encode_secret(secret.as_bytes());
        choreo_shared::atomic_write::write_private_atomic(&sec_path, encoded.as_bytes())?;
        info!(
            "generated and wrote new Noise transport keypair to {}",
            sec_path.display()
        );
        Ok((secret, public))
    })();

    let unlock_result = sec_lock.unlock();
    let pair = write_result?;
    unlock_result?;
    Ok(pair)
}

/// The sidecar file that serializes generation: `<secret>.lock` beside it.
///
/// A sibling of the secret in the same private directory, so the lock is scoped
/// to that one instance's config root and never crosses filesystems.
fn generation_lock_path(sec_path: &std::path::Path) -> std::path::PathBuf {
    let file_name = sec_path.file_name().map_or_else(
        || "transport.sec".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    sec_path.with_file_name(format!("{file_name}.lock"))
}

/// Create (if needed) and exclusively lock the generation sidecar, returning the
/// locked handle. The caller unlocks it once generation and publishing are
/// done; the OS releases it when the handle closes either way.
///
/// On Unix the sidecar is created owner-only (0o600) like everything else in the
/// config root; elsewhere it inherits the directory's ACLs, which is what
/// `write_private_atomic` does for the secret too.
fn lock_generation(sec_path: &std::path::Path) -> Result<std::fs::File, TransportError> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(generation_lock_path(sec_path))?;
    file.lock()?;
    Ok(file)
}
