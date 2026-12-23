//! Chunk planning for large table snapshots.
//!
//! A table of billions of rows cannot be one data file: it could not be
//! written, shipped, verified or restored in one piece. Backup therefore
//! *plans first*: for every selected table it estimates the row count and
//! derives how many chunk files of at most `chunk_rows` rows the dump will
//! produce ([`ChunkPlan`]). The plan drives the progress totals and can be
//! printed on its own (`backup --plan-only`) before a single byte is
//! written. The read side builds the mirror image from a manifest
//! ([`ChunkPlan::from_manifest`]) so restore / datasync show exactly which
//! files they are about to stream.
//!
//! The estimate only sizes the plan; the writer cuts chunks by *actual*
//! row count, so an out-of-date estimate can never produce a wrong file.

use crate::data::manifest::SnapshotManifest;

/// Rows per chunk file when `--chunk-rows` is not given.
pub const DEFAULT_CHUNK_ROWS: u64 = 10_000_000;

/// Number of chunk files `rows` rows split into (`chunk_rows == 0` means
/// unlimited, i.e. one file). An empty table still has one (empty) file.
pub fn chunks_for(rows: u64, chunk_rows: u64) -> u64 {
    if chunk_rows == 0 || rows == 0 {
        1
    } else {
        rows.div_ceil(chunk_rows)
    }
}

/// Relative path of chunk `index` (1-based) of the table stored under
/// `base` (`data/<schema>.<table>`); the single-file layout is
/// `<base>.parquet`.
pub fn chunk_rel_path(base: &str, index: usize) -> String {
    format!("{base}.part{index:05}.parquet")
}

/// Relative path of the single-file layout of the table under `base`.
pub fn single_rel_path(base: &str) -> String {
    format!("{base}.parquet")
}

/// Plan of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableChunkPlan {
    /// Qualified `schema.name`.
    pub table: String,
    /// Estimated (backup) or recorded (restore) row count; `None` when the
    /// server could not tell.
    pub rows: Option<u64>,
    /// Chunk files this table is expected to occupy; `None` with `rows`.
    pub chunks: Option<u64>,
}

/// Chunking plan of a whole run, in table order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChunkPlan {
    /// Maximum rows per chunk file; 0 = unlimited (one file per table).
    pub chunk_rows: u64,
    /// One entry per planned table.
    pub tables: Vec<TableChunkPlan>,
}

impl ChunkPlan {
    /// Plan `tables` (`schema.name`, estimated rows) under `chunk_rows`.
    pub fn new<I>(chunk_rows: u64, tables: I) -> Self
    where
        I: IntoIterator<Item = (String, Option<u64>)>,
    {
        Self {
            chunk_rows,
            tables: tables
                .into_iter()
                .map(|(table, rows)| TableChunkPlan {
                    chunks: rows.map(|r| chunks_for(r, chunk_rows)),
                    table,
                    rows,
                })
                .collect(),
        }
    }

    /// The read plan of a published manifest: the recorded rows and the
    /// number of files each table is stored in.
    pub fn from_manifest(manifest: &SnapshotManifest) -> Self {
        Self {
            chunk_rows: 0,
            tables: manifest
                .tables
                .iter()
                .map(|t| TableChunkPlan {
                    table: t.table.clone(),
                    rows: Some(t.row_count),
                    chunks: Some(t.data_files().len() as u64),
                })
                .collect(),
        }
    }

    /// Sum of the known row counts.
    pub fn total_rows(&self) -> u64 {
        self.tables.iter().filter_map(|t| t.rows).sum()
    }

    /// Sum of the known chunk counts.
    pub fn total_chunks(&self) -> u64 {
        self.tables.iter().filter_map(|t| t.chunks).sum()
    }

    /// True when every table has a known row estimate.
    pub fn fully_estimated(&self) -> bool {
        self.tables.iter().all(|t| t.rows.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_math() {
        assert_eq!(chunks_for(0, 100), 1);
        assert_eq!(chunks_for(100, 100), 1);
        assert_eq!(chunks_for(101, 100), 2);
        assert_eq!(chunks_for(50_000_000_000, 10_000_000), 5_000);
        assert_eq!(chunks_for(999, 0), 1);
    }

    #[test]
    fn paths_and_totals() {
        assert_eq!(chunk_rel_path("data/dbo.t", 3), "data/dbo.t.part00003.parquet");
        assert_eq!(single_rel_path("data/dbo.t"), "data/dbo.t.parquet");
        let plan = ChunkPlan::new(
            10,
            vec![("dbo.a".into(), Some(25)), ("dbo.b".into(), None)],
        );
        assert_eq!(plan.total_rows(), 25);
        assert_eq!(plan.total_chunks(), 3);
        assert!(!plan.fully_estimated());
    }
}
