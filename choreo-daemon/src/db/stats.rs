//! Storage statistics for a `redb` store.
//!
//! [`database_stats`] reports the database-level allocation numbers plus a
//! per-table breakdown (row count, stored bytes, fragmented bytes) for a store
//! on disk. It opens the existing file only — never creating, stamping,
//! migrating or backing it up — and performs no logical writes, though `redb`'s
//! open takes the same exclusive file lock as any other handle: the running
//! daemon holds that lock, so this command is for offline use and fails with
//! [`StatsError::AlreadyOpen`] while the daemon is up.
//!
//! The database-level figures come from a short `begin_write()` transaction
//! (`DatabaseStats::stats()` lives on `WriteTransaction` in redb 5.0.1), which
//! is dropped — rolled back empty — immediately after reading; the per-table
//! figures come from one read transaction over `ReadTransaction::list_tables()`.

use std::path::{Path, PathBuf};

use redb::{ReadableDatabase, ReadableTableMetadata, TableHandle};

use super::open::{ExistingOpenError, open_existing_db};

/// One table's storage numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    /// The table's name.
    pub name: String,
    /// The number of rows in the table.
    pub rows: u64,
    /// Bytes consumed by keys and values inserted into the table.
    pub stored_bytes: u64,
    /// Bytes of fragmentation inside the table's pages.
    pub fragmented_bytes: u64,
}

/// Storage statistics for a whole database file.
#[derive(Debug, Clone)]
pub struct DbStats {
    /// The database file's path.
    pub path: PathBuf,
    /// The file's apparent length in bytes (`fs::metadata`).
    pub file_len: u64,
    /// The store's page size in bytes.
    pub page_size: u64,
    /// The number of allocated pages.
    pub allocated_pages: u64,
    /// Bytes consumed by stored keys and values across the database.
    pub stored_bytes: u64,
    /// Bytes consumed by branch keys and other database metadata.
    pub metadata_bytes: u64,
    /// Bytes of fragmentation across the database.
    pub fragmented_bytes: u64,
    /// Per-table statistics, sorted by table name ascending.
    pub tables: Vec<TableRow>,
}

impl DbStats {
    /// The allocated size of the store in bytes: allocated pages × page size.
    ///
    /// Saturates at `u64::MAX` on overflow rather than wrapping.
    #[must_use]
    pub fn allocated_bytes(&self) -> u64 {
        allocated_size(self.allocated_pages, self.page_size)
    }
}

/// Why [`database_stats`] could not read the store.
#[derive(Debug, thiserror::Error)]
pub enum StatsError {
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
    /// The storage statistics could not be read.
    #[error("failed to read database statistics: {0}")]
    Stats(String),
}

/// Read storage statistics for the database file at `path` using `cache_bytes`
/// as the page-cache ceiling.
///
/// The file must already exist; this never creates it. The exclusive file lock
/// means the daemon must be stopped while this reads the store.
///
/// # Errors
///
/// Returns [`StatsError::NotFound`] when `path` does not exist,
/// [`StatsError::AlreadyOpen`] when another handle holds the file lock,
/// [`StatsError::Open`] for any other open failure, and [`StatsError::Stats`]
/// if a transaction or table statistic cannot be read.
pub fn database_stats(path: &Path, cache_bytes: usize) -> Result<DbStats, StatsError> {
    // `open_existing_db` performs the existence check and hands back the
    // metadata it already read, so the report needs no second `stat`.
    let (db, metadata) = open_existing_db(path, cache_bytes).map_err(|e| match e {
        ExistingOpenError::NotFound => StatsError::NotFound(path.to_path_buf()),
        ExistingOpenError::AlreadyOpen => StatsError::AlreadyOpen(path.to_path_buf()),
        ExistingOpenError::Other(msg) => StatsError::Open(msg),
    })?;

    let database_stats = stats_snapshot(&db).map_err(StatsError::Stats)?;

    // One read transaction covers the per-table pass; `list_tables` borrows
    // the transaction, so collect the handles before opening each in turn.
    let read_txn = db
        .begin_read()
        .map_err(|e| StatsError::Stats(e.to_string()))?;
    let handles: Vec<_> = read_txn
        .list_tables()
        .map_err(|e| StatsError::Stats(e.to_string()))?
        .collect();
    let mut tables = Vec::with_capacity(handles.len());
    for handle in handles {
        let name = handle.name().to_string();
        let table = read_txn
            .open_untyped_table(handle)
            .map_err(|e| StatsError::Stats(e.to_string()))?;
        let rows = table.len().map_err(|e| StatsError::Stats(e.to_string()))?;
        let table_stats = table
            .stats()
            .map_err(|e| StatsError::Stats(e.to_string()))?;
        tables.push(TableRow {
            name,
            rows,
            stored_bytes: table_stats.stored_bytes(),
            fragmented_bytes: table_stats.fragmented_bytes(),
        });
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(DbStats {
        path: path.to_path_buf(),
        file_len: metadata.len(),
        page_size: page_size_bytes(&database_stats),
        allocated_pages: database_stats.allocated_pages(),
        stored_bytes: database_stats.stored_bytes(),
        metadata_bytes: database_stats.metadata_bytes(),
        fragmented_bytes: database_stats.fragmented_bytes(),
        tables,
    })
}

/// Read the database-level statistics from a short write transaction.
///
/// `DatabaseStats::stats()` lives on `WriteTransaction` in redb 5.0.1; the
/// transaction is dropped (rolled back, empty) immediately after the read. The
/// error is a plain string so both offline callers (`db stats` and `db compact`)
/// share this snapshot without coupling their error enums.
pub(super) fn stats_snapshot(db: &redb::Database) -> Result<redb::DatabaseStats, String> {
    let txn = db.begin_write().map_err(|e| e.to_string())?;
    let stats = txn.stats().map_err(|e| e.to_string())?;
    drop(txn);
    Ok(stats)
}

/// `redb`'s page size as `u64`, or 0 if it cannot fit (unreachable in practice).
pub(super) fn page_size_bytes(stats: &redb::DatabaseStats) -> u64 {
    u64::try_from(stats.page_size()).unwrap_or(0)
}

/// Allocated bytes for `allocated_pages` pages of `page_size` bytes, saturating
/// at `u64::MAX` rather than wrapping. Shared by the statistics report and the
/// compaction before/after figures so the two cannot disagree.
pub(super) fn allocated_size(allocated_pages: u64, page_size: u64) -> u64 {
    allocated_pages.saturating_mul(page_size)
}

/// Allocated bytes from a raw `redb` statistics snapshot.
pub(super) fn database_allocated_bytes(stats: &redb::DatabaseStats) -> u64 {
    allocated_size(stats.allocated_pages(), page_size_bytes(stats))
}
