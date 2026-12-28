//! The `db` subcommand group: offline database maintenance (`db compact` and
//! `db stats`).
//!
//! Both commands act on the store file [`crate::db::db_path`] names (honouring
//! `--base-dir` and `CHOREOGRAPHR_DB_PATH`) and neither creates, stamps,
//! migrates nor backs the file up — they open what is already there. `redb`'s
//! open takes the file's exclusive lock, so while a daemon holds the store both
//! commands fail with an actionable message telling the operator to stop it
//! first.
//!
//! Diagnostics travel through `tracing` (stderr); exactly one report line (or
//! the multi-line statistics block) goes to stdout, so a shell script can
//! consume it directly. The report text is built by pure helpers
//! ([`render_stats`], [`render_compact`]) so the layout is pinned by unit tests
//! without touching a real database.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context;
use choreo_shared::quantity::format_bytes;

use super::{CompactionModeArg, DbCliCommand};
use crate::db::{
    CompactError, CompactOutcome, DbStats, StatsError, compact_file, database_stats, db_path,
};

/// The label column width of [`render_stats`]: the longest label with its
/// colon (`allocated:`) plus the gap to its value.
const STATS_LABEL_WIDTH: usize = 13;

/// Dispatch a `db` subcommand (see [`DbCliCommand`]).
///
/// `cache_bytes` is the resolved in-memory page-cache budget from
/// `--db-cache-size` / `CHOREOGRAPHR_DB_CACHE_SIZE` / the default; the offline
/// open honours it exactly like the daemon's own open does.
///
/// # Errors
///
/// Propagates a database path resolution failure, a missing store, the
/// exclusive-lock refusal while the daemon is running, or a storage error.
pub(super) fn run_db_cli(command: &DbCliCommand, cache_bytes: usize) -> anyhow::Result<()> {
    let path = db_path().context("failed to resolve database path")?;
    match command {
        DbCliCommand::Compact { mode } => {
            tracing::debug!(
                path = %path.display(),
                mode = mode.label(),
                cache_bytes,
                "compacting database offline"
            );
            let outcome = compact_file(&path, (*mode).into(), cache_bytes)
                .map_err(|e| DbFailure::from(e).into_error(&path))?;
            let name = file_label(&path);
            println!("{}", render_compact(&name, *mode, &outcome));
            Ok(())
        }
        DbCliCommand::Stats => {
            tracing::debug!(
                path = %path.display(),
                cache_bytes,
                "reading database statistics offline"
            );
            let stats = database_stats(&path, cache_bytes)
                .map_err(|e| DbFailure::from(e).into_error(&path))?;
            println!("{}", render_stats(&stats));
            Ok(())
        }
    }
}

/// The shared classification of an offline-command failure: the two
/// open-policy refusals get bespoke operator messages, and anything else is
/// wrapped with the database path as context.
enum DbFailure<E> {
    NotFound(PathBuf),
    AlreadyOpen(PathBuf),
    Other(E),
}

impl<E> DbFailure<E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    /// Render the operator-facing error for `path`.
    fn into_error(self, path: &Path) -> anyhow::Error {
        match self {
            Self::NotFound(p) => anyhow::anyhow!("no database at {}", p.display()),
            Self::AlreadyOpen(p) => anyhow::anyhow!(
                "{}: the daemon is running and holds the database lock — stop it and retry",
                p.display()
            ),
            Self::Other(err) => anyhow::Error::new(err).context(path.display().to_string()),
        }
    }
}

impl From<CompactError> for DbFailure<CompactError> {
    fn from(err: CompactError) -> Self {
        match err {
            CompactError::NotFound(p) => Self::NotFound(p),
            CompactError::AlreadyOpen(p) => Self::AlreadyOpen(p),
            other => Self::Other(other),
        }
    }
}

impl From<StatsError> for DbFailure<StatsError> {
    fn from(err: StatsError) -> Self {
        match err {
            StatsError::NotFound(p) => Self::NotFound(p),
            StatsError::AlreadyOpen(p) => Self::AlreadyOpen(p),
            other => Self::Other(other),
        }
    }
}

/// The file name to show in a report, falling back to the whole path when the
/// path has no final component (e.g. `/`).
fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Render the one-line summary of a `db compact` run.
///
/// When the pass rewrote pages the line reports the allocated size before and
/// after plus the difference; when the store was already settled it reports
/// that and the allocated size instead. Reclaimed bytes saturate at zero so a
/// pass that somehow grew the store never renders a negative figure.
fn render_compact(name: &str, mode: CompactionModeArg, outcome: &CompactOutcome) -> String {
    let mode = mode.label();
    if outcome.performed {
        let reclaimed = outcome
            .allocated_before
            .saturating_sub(outcome.allocated_after);
        format!(
            "compacted {name} (mode={mode}): allocated {} -> {}, reclaimed {}",
            format_bytes(outcome.allocated_before, None),
            format_bytes(outcome.allocated_after, None),
            format_bytes(reclaimed, None),
        )
    } else {
        format!(
            "{name} is already compact (mode={mode}, allocated {})",
            format_bytes(outcome.allocated_before, None),
        )
    }
}

/// Render the multi-line `db stats` report: the store's path and size fields
/// followed by one line per table.
///
/// Layout is fixed (the table columns are sized to the widest name and row
/// count in the report) so a caller can diff or grep it; byte figures go
/// through the shared quantity formatter, while row counts and byte counts in
/// parentheses are exact plain integers.
fn render_stats(stats: &DbStats) -> String {
    let mut out = String::new();
    push_stats_line(&mut out, "path:", &stats.path.display().to_string());
    push_stats_line(
        &mut out,
        "file:",
        &format!(
            "{} ({} bytes)",
            format_bytes(stats.file_len, None),
            stats.file_len
        ),
    );
    push_stats_line(
        &mut out,
        "allocated:",
        &format!(
            "{} ({} pages x {})",
            format_bytes(stats.allocated_bytes(), None),
            stats.allocated_pages,
            format_bytes(stats.page_size, None),
        ),
    );
    push_stats_line(
        &mut out,
        "stored:",
        &format!(
            "{} ({} fragmented, {} metadata)",
            format_bytes(stats.stored_bytes, None),
            format_bytes(stats.fragmented_bytes, None),
            format_bytes(stats.metadata_bytes, None),
        ),
    );
    // The `tables:` heading stands on its own — its rows follow below — so it
    // gets no padded value column (which would leave trailing whitespace).
    out.push_str("tables:\n");
    // Column widths sized to this report's content so the table stays aligned
    // whatever the table names and row counts are.
    let name_width = stats.tables.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let rows_width = stats
        .tables
        .iter()
        .map(|t| t.rows.to_string().len())
        .max()
        .unwrap_or(0);
    for table in &stats.tables {
        // Per-table fragmentation is reported only when it is nonzero so the
        // common clean table stays a single compact line.
        let fragmented = if table.fragmented_bytes == 0 {
            String::new()
        } else {
            format!(
                " ({} fragmented)",
                format_bytes(table.fragmented_bytes, None)
            )
        };
        let _ = writeln!(
            out,
            "  {:<name_width$}  {:>rows_width$} rows  {}{fragmented}",
            table.name,
            table.rows,
            format_bytes(table.stored_bytes, None),
        );
    }
    // The report is printed with `println!`, which supplies the final newline;
    // trim the one accumulated above so stdout gets exactly one.
    out.trim_end_matches('\n').to_string()
}

/// Push one `label: value` line of the `db stats` report, with the label
/// padded to [`STATS_LABEL_WIDTH`] so every value starts in the same column.
fn push_stats_line(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "{label:<STATS_LABEL_WIDTH$}{value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TableRow;
    use std::path::PathBuf;

    fn fabricated_stats() -> DbStats {
        DbStats {
            path: PathBuf::from("/home/jbrown/.local/share/choreographr/state.redb"),
            file_len: 1_240_207_360,
            page_size: 4096,
            allocated_pages: 302_712,
            stored_bytes: 806 * 1024 * 1024,
            metadata_bytes: 3_879_731,
            fragmented_bytes: 373 * 1024 * 1024,
            tables: vec![
                TableRow {
                    name: "session_attachments".to_string(),
                    rows: 1362,
                    stored_bytes: 400 * 1024 * 1024,
                    fragmented_bytes: 12 * 1024 * 1024,
                },
                TableRow {
                    name: "session_turns".to_string(),
                    rows: 126_888,
                    stored_bytes: 405 * 1024 * 1024,
                    fragmented_bytes: 0,
                },
                TableRow {
                    name: "sessions".to_string(),
                    rows: 1923,
                    stored_bytes: 1_572_864,
                    fragmented_bytes: 0,
                },
            ],
        }
    }

    #[test]
    fn render_stats_matches_the_golden_layout() {
        let expected = "\
path:        /home/jbrown/.local/share/choreographr/state.redb
file:        1.16 GiB (1240207360 bytes)
allocated:   1.15 GiB (302712 pages x 4 KiB)
stored:      806 MiB (373 MiB fragmented, 3.7 MiB metadata)
tables:
  session_attachments    1362 rows  400 MiB (12 MiB fragmented)
  session_turns        126888 rows  405 MiB
  sessions               1923 rows  1.5 MiB";
        assert_eq!(render_stats(&fabricated_stats()), expected);
    }

    #[test]
    fn render_compact_reports_reclaimed_bytes_when_it_ran() {
        let outcome = CompactOutcome {
            performed: true,
            allocated_before: 1_240_207_360,
            allocated_after: 800 * 1024 * 1024,
        };
        assert_eq!(
            render_compact("state.redb", CompactionModeArg::Balanced, &outcome),
            "compacted state.redb (mode=balanced): allocated 1.16 GiB -> 800 MiB, reclaimed 382.75 MiB"
        );
    }

    #[test]
    fn render_compact_reports_an_already_settled_store() {
        let outcome = CompactOutcome {
            performed: false,
            allocated_before: 64 * 1024 * 1024,
            allocated_after: 64 * 1024 * 1024,
        };
        assert_eq!(
            render_compact("state.redb", CompactionModeArg::Maximum, &outcome),
            "state.redb is already compact (mode=maximum, allocated 64 MiB)"
        );
    }

    #[test]
    fn file_label_falls_back_to_the_whole_path() {
        assert_eq!(file_label(Path::new("/data/state.redb")), "state.redb");
        assert_eq!(file_label(Path::new("/")), "/");
    }
}
