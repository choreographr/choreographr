//! Offline compaction (`db::compact_file`), end to end against a real store on
//! disk.
//!
//! `redb` never returns freed space to the filesystem: deleting a row frees the
//! space for later writes but leaves the file at its high-water length. On a
//! small-row store most of that space sits INSIDE pages that are still
//! allocated, which `Balanced` compaction deliberately keeps for later inserts;
//! `Maximum` packs those pages. These tests pin the difference on the shape that
//! shows it, the settled-store no-op, and the two open-policy errors
//! (`NotFound` and `AlreadyOpen`).
//!
//! They open real files in a tempdir, so per AGENTS.md they live here and are
//! `#[ignore = "integration"]`: `cargo nextest run -p choreo-daemon --run-ignored
//! only`.

use std::path::Path;

use choreo_daemon::db::{self, CompactError};
use redb::{CompactionMode, ReadableDatabase, ReadableTable, ReadableTableMetadata};

/// Rows the fixture writes. 200-byte values put ~250 KiB of logical rows on the
/// disk once redb's per-row overhead is included: small enough that the fixture
/// and both passes finish well inside a second, large enough that halving the
/// rows frees whole pages worth reclaiming.
const ROWS: u64 = 1200;

/// Rows per fixture transaction.
///
/// Batching is load-bearing for what this suite measures: every commit is
/// copy-on-write, so one transaction covering all the work leaves the file at
/// several times its live size from allocator slack alone — and then even a
/// truncation pass (`Balanced`) reclaims as much as a packing pass, hiding the
/// difference under test. Small batches reuse the pages earlier commits freed,
/// which is the shape a long-running store has: after the deletes the file is
/// still the length the inserts gave it, so the only space left to reclaim is
/// real slack.
const BATCH: usize = 100;

/// The per-row value size of the shape this store is mostly made of — the
/// `sessions`, `session_kv` and `meta` rows (see the mode measurements in
/// `db::compact`).
const VALUE_LEN: usize = 200;

/// Mirrors the production `session_kv` table (see `db::schema`) so the fixture
/// fills the same pages, with the same key and value types, that a real
/// half-deleted store fills.
const SESSION_KV: redb::TableDefinition<(u64, String), Vec<u8>> =
    redb::TableDefinition::new("session_kv");

/// `Maximum` reclaims what `Balanced` leaves behind on a half-deleted
/// small-row store, and keeps every surviving row.
#[test]
#[ignore = "integration"]
fn maximum_reclaims_what_balanced_leaves_behind() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let balanced_path = dir.path().join("balanced.redb");
    let maximum_path = dir.path().join("maximum.redb");
    half_deleted_small_row_store(&balanced_path).expect("build the balanced fixture");
    half_deleted_small_row_store(&maximum_path).expect("build the maximum fixture");

    let balanced = db::compact_file(
        &balanced_path,
        CompactionMode::Balanced,
        db::DEFAULT_DB_CACHE_SIZE,
    )
    .expect("Balanced compaction must run on a healthy store");
    let maximum = db::compact_file(
        &maximum_path,
        CompactionMode::Maximum,
        db::DEFAULT_DB_CACHE_SIZE,
    )
    .expect("Maximum compaction must run on a healthy store");

    println!(
        "half-deleted {VALUE_LEN}-byte-row store (allocated bytes): \
         Balanced {} -> {}, Maximum {} -> {}",
        balanced.allocated_before,
        balanced.allocated_after,
        maximum.allocated_before,
        maximum.allocated_after
    );
    assert!(
        maximum.performed,
        "the half-deleted small-row store has slack for Maximum to pack"
    );
    assert!(
        maximum.allocated_after.saturating_mul(2) <= maximum.allocated_before,
        "Maximum must at least halve a half-deleted small-row store: {} -> {} bytes",
        maximum.allocated_before,
        maximum.allocated_after
    );
    assert!(
        balanced.allocated_after >= maximum.allocated_after,
        "Maximum must reclaim at least as much as Balanced: Balanced {} vs Maximum {}",
        balanced.allocated_after,
        maximum.allocated_after
    );

    // The space came back without losing a row: half the keys survive, one
    // deleted key stays gone, and one survivor still reads its value.
    let store = db::open_db_at(&maximum_path, db::DEFAULT_DB_CACHE_SIZE)
        .expect("re-open the compacted store");
    let read_txn = store.begin_read().expect("begin a read transaction");
    let table = read_txn
        .open_table(SESSION_KV)
        .expect("open the fixture table after the pass");
    assert_eq!(
        table.len().expect("count the surviving rows"),
        ROWS / 2,
        "the pass must not add or drop rows"
    );
    assert!(
        table
            .get((0, row_key(0)))
            .expect("look up a deleted row")
            .is_none(),
        "a row deleted before the pass must stay deleted"
    );
    assert_eq!(
        table
            .get((0, row_key(1)))
            .expect("look up a surviving row")
            .expect("row 1 must survive the pass")
            .value(),
        vec![0x5a_u8; VALUE_LEN],
        "a surviving row must keep its value byte for byte"
    );
}

/// A pass on an already-settled store finds nothing to do.
#[test]
#[ignore = "integration"]
fn a_settled_store_makes_the_pass_a_no_op() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("state.redb");
    half_deleted_small_row_store(&path).expect("build the half-deleted fixture");

    let first = db::compact_file(&path, CompactionMode::Maximum, db::DEFAULT_DB_CACHE_SIZE)
        .expect("settle the store");
    assert!(first.performed, "the first pass has work to do");

    let second = db::compact_file(&path, CompactionMode::Maximum, db::DEFAULT_DB_CACHE_SIZE)
        .expect("re-run the pass on the settled store");

    println!(
        "settled store: first allocated {} -> {}, second performed={} allocated {} -> {}",
        first.allocated_before,
        first.allocated_after,
        second.performed,
        second.allocated_before,
        second.allocated_after
    );
    assert!(
        !second.performed,
        "a settled store's pass must report no work"
    );
}

/// A nonexistent path is reported `NotFound` and is never created.
#[test]
#[ignore = "integration"]
fn compact_file_does_not_create_a_missing_store() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("missing.redb");

    match db::compact_file(&path, CompactionMode::Balanced, db::DEFAULT_DB_CACHE_SIZE) {
        Err(CompactError::NotFound(reported)) => assert_eq!(reported, path),
        other => panic!("expected NotFound, got {other:?}"),
    }
    assert!(
        !path.exists(),
        "compact_file must never create the database file"
    );
}

/// The running daemon holds the exclusive lock, so `compact_file` maps that to
/// `AlreadyOpen`; releasing the lock lets the same call succeed.
#[test]
#[ignore = "integration"]
fn compact_file_reports_an_already_open_store() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("state.redb");
    // Build a real store, then drop the handle so the file exists unlocked.
    drop(db::open_db_at(&path, db::DEFAULT_DB_CACHE_SIZE).expect("create the store"));

    let held = redb::Database::open(&path).expect("hold the store open");
    match db::compact_file(&path, CompactionMode::Balanced, db::DEFAULT_DB_CACHE_SIZE) {
        Err(CompactError::AlreadyOpen(reported)) => assert_eq!(reported, path),
        other => panic!("expected AlreadyOpen, got {other:?}"),
    }

    drop(held);
    db::compact_file(&path, CompactionMode::Balanced, db::DEFAULT_DB_CACHE_SIZE)
        .expect("compaction succeeds once the exclusive lock is released");
}

/// The fixture both tests measure: a store at `path` holding [`ROWS`] small
/// rows with every other one deleted — the shape a user leaves behind when they
/// clear half their history. The store handle is dropped before returning so
/// the caller can open the file through `compact_file`.
///
/// Returns a `String` error rather than panicking: a plain helper fn in an
/// integration-test module is not covered by clippy's `allow-*-in-tests` config
/// (that covers `#[test]` bodies and `#[cfg(test)]` modules), so the panic-family
/// calls stay in the test bodies, next to the data that produced them.
fn half_deleted_small_row_store(path: &Path) -> Result<(), String> {
    let store = db::open_db_at(path, db::DEFAULT_DB_CACHE_SIZE)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let value = vec![0x5a_u8; VALUE_LEN];

    for chunk in (0..ROWS).collect::<Vec<u64>>().chunks(BATCH) {
        let insert = store
            .begin_write()
            .map_err(|e| format!("begin the insert transaction: {e}"))?;
        {
            let mut table = insert
                .open_table(SESSION_KV)
                .map_err(|e| format!("open session_kv to insert: {e}"))?;
            for &row in chunk {
                table
                    .insert((0, row_key(row)), value.clone())
                    .map_err(|e| format!("insert row {row}: {e}"))?;
            }
        }
        insert
            .commit()
            .map_err(|e| format!("commit the inserts: {e}"))?;
    }

    // Every other row, so the freed space is spread across every page the
    // deleted rows occupied — the interior-slack shape the mode difference
    // shows up on.
    let every_other: Vec<u64> = (0..ROWS).step_by(2).collect();
    for chunk in every_other.chunks(BATCH) {
        let delete = store
            .begin_write()
            .map_err(|e| format!("begin the delete transaction: {e}"))?;
        {
            let mut table = delete
                .open_table(SESSION_KV)
                .map_err(|e| format!("open session_kv to delete: {e}"))?;
            for &row in chunk {
                table
                    .remove((0, row_key(row)))
                    .map_err(|e| format!("remove row {row}: {e}"))?;
            }
        }
        delete
            .commit()
            .map_err(|e| format!("commit the deletes: {e}"))?;
    }

    drop(store);
    Ok(())
}

/// The fixture's key for `row`, shared by the insert and the delete so the two
/// cannot drift into deleting keys that were never written.
fn row_key(row: u64) -> String {
    format!("key-{row:06}")
}
