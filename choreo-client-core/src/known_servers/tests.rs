use super::migrate::{legacy_default_socket_path, should_migrate};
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

/// The migration only applies to a client dialing the current default unix
/// socket path: a TCP client, the embedded daemon, or a custom path must
/// leave the store alone, and equal paths have nothing to re-address.
#[test]
fn should_migrate_matches_only_the_current_default_socket() {
    let legacy = "/tmp/choreographr.sock";
    let current = "/run/user/1000/choreographr.sock";

    assert!(should_migrate(current, current, legacy));
    assert!(!should_migrate("192.168.1.20:9443", current, legacy));
    assert!(!should_migrate("embedded", current, legacy));
    assert!(!should_migrate(legacy, current, legacy));
    assert!(
        !should_migrate(current, legacy, legacy),
        "equal current and legacy paths have nothing to migrate"
    );
}
