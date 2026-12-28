//! Offline space reclamation for a `redb` store.
//!
//! [`compact_file`] compacts a database file that no running daemon holds
//! open. It never creates the file, never stamps or migrates it, and never
//! takes a pre-migration backup — those belong to `open_db_at`, which the
//! daemon runs at startup. Opening the store read-only-in-effect would still
//! be taken through redb's exclusive lock, so this command is for offline use:
//! while the daemon runs it holds the file's exclusive lock, and the open
//! fails with [`CompactError::AlreadyOpen`].
//!
//! ## Why the space accumulates
//!
//! `redb` never returns freed space to the filesystem. Deleting a session
//! removes its rows, and the pages they occupied become free for LATER writes,
//! but the file keeps its high-water length until something compacts it. An
//! install that deletes old sessions therefore keeps paying for them on disk
//! until the file is rewritten.
//!
//! ## What the modes do
//!
//! `Balanced` moves pages towards the front of the file and truncates the free
//! space that leaves at its end, but it keeps each page's contents: the free
//! space inside partially filled pages is left for later inserts to fill.
//! `Maximum` also packs those entries into fewer pages, which only pays for
//! tables of many small rows — measured, 200-byte rows halve under `Maximum`,
//! while the turn/attachment rows this store mainly holds do not.
//!
//! Both modes read every page. A settled store still costs one full walk of
//! the file: measured on a 1.16 GiB store, ~1.16 GiB read in 340 ms under
//! `Balanced`. With work to do, `Balanced` read 5.78 GiB in 1.67 s and
//! `Maximum` read 9.68 GiB in 3.03 s on the same store. There is no mode that
//! skips the walk, so every invocation pays it.
//!
//! ## Report allocated bytes, not file length
//!
//! The file's apparent length is twice its allocated size because redb's
//! `grow()` doubles the layout (`resize` leaves a sparse hole). Report the
//! allocated bytes — allocated pages × page size — never the file length.
//!
//! ## Crash safety
//!
//! `redb` compacts under two-phase commit, so an interrupted pass leaves either
//! the pre-pass image or the compacted one visible — never a half-written store
//! — and an interrupted pass is repaired when the store is next opened.

use std::path::{Path, PathBuf};

use super::open::{ExistingOpenError, open_existing_db};

/// What one compaction pass did to the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactOutcome {
    /// Whether `redb` actually rewrote pages (false when the store was already
    /// settled).
    pub performed: bool,
    /// Allocated bytes before the pass (allocated pages × page size).
    pub allocated_before: u64,
    /// Allocated bytes after the pass (allocated pages × page size).
    pub allocated_after: u64,
    /// The store's page size in bytes.
    pub page_size: u64,
}

/// Why [`compact_file`] could not run.
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    /// No database file exists at this path. The file is never created.
    #[error("no database file at {}", .0.display())]
    NotFound(PathBuf),
    /// Another handle holds the database's exclusive lock (the daemon is
    /// running).
    #[error("database is already open: {}", .0.display())]
    AlreadyOpen(PathBuf),
    /// The database could not be opened.
    #[error("failed to open database: {0}")]
    Open(String),
    /// The database statistics could not be read.
    #[error("failed to read database statistics: {0}")]
    Stats(String),
    /// `redb` compaction failed.
    #[error("database compaction failed: {0}")]
    Compact(String),
}

/// Compact the database file at `path` using `mode`, without creating it.
///
/// Opens the existing store with `cache_bytes` as its page-cache ceiling, reads
/// the allocated size before and after the pass, and returns the outcome. The
/// store is not migrated or backed up; see the module docs for the measured
/// cost of each mode.
///
/// # Errors
///
/// Returns [`CompactError::NotFound`] when `path` does not exist,
/// [`CompactError::AlreadyOpen`] when another handle holds the file lock,
/// [`CompactError::Open`] for any other open failure, and
/// [`CompactError::Stats`] or [`CompactError::Compact`] if reading statistic or
/// running the pass fails.
pub fn compact_file(
    path: &Path,
    mode: redb::CompactionMode,
    cache_bytes: usize,
) -> Result<CompactOutcome, CompactError> {
    let mut db = open_existing_db(path, cache_bytes).map_err(|e| match e {
        ExistingOpenError::NotFound => CompactError::NotFound(path.to_path_buf()),
        ExistingOpenError::AlreadyOpen => CompactError::AlreadyOpen(path.to_path_buf()),
        ExistingOpenError::Other(msg) => CompactError::Open(msg),
    })?;

    let before = stats_of(&db).map_err(CompactError::Stats)?;
    let performed = db
        .compact(mode)
        .map_err(|e| CompactError::Compact(e.to_string()))?;
    let after = stats_of(&db).map_err(CompactError::Stats)?;

    Ok(CompactOutcome {
        performed,
        allocated_before: allocated_bytes(&before),
        allocated_after: allocated_bytes(&after),
        page_size: u64::try_from(after.page_size()).unwrap_or(0),
    })
}

/// Read the database-level statistics from a short write transaction.
///
/// `DatabaseStats::stats()` lives on `WriteTransaction` in redb 5.0.1; the
/// transaction is dropped (rolled back, empty) immediately after the read.
fn stats_of(db: &redb::Database) -> Result<redb::DatabaseStats, String> {
    let txn = db.begin_write().map_err(|e| e.to_string())?;
    let stats = txn.stats().map_err(|e| e.to_string())?;
    drop(txn);
    Ok(stats)
}

/// Allocated bytes from a statistics snapshot, 0 on overflow.
fn allocated_bytes(stats: &redb::DatabaseStats) -> u64 {
    let page_size = u64::try_from(stats.page_size()).unwrap_or(0);
    stats.allocated_pages().saturating_mul(page_size)
}
