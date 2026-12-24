//! Central job queue of a backup run.
//!
//! The chunk plan becomes a list of jobs ordered largest-estimate-first
//! ([`order_jobs`]); a free worker takes the next job and records its
//! result into the table's own manifest slot, so the manifest stays in
//! description order regardless of completion order. On a multi-thread
//! runtime each database session gets its own OS thread
//! ([`run_workers`]), so row decoding, Parquet encoding and SHA-256
//! hashing run truly in parallel while the network driver stays on the
//! main runtime. A table is normally exactly one job (`part == 0`, no
//! predicate); with `--split-tables` a large table becomes one job per
//! clustered-key range (`part` 1..N, one predicate each), stashing its
//! chunk files per part until the table's last range assembles them
//! into the published part files.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::{StreamExt, stream::FuturesUnordered};
use tokio::runtime::{Handle, RuntimeFlavor};

use crate::data::TableSnapshot;
use crate::data::chunk_plan::chunks_for;
use crate::db::DbSession;
use crate::error::ToolError;

use super::parquet::WrittenChunk;
use super::{TableTask, publish_chunks, publish_range_chunks};

/// One unit of dump work: part `part` of table `table` (the index into
/// the task list), sized by `est_rows` so the largest jobs are pulled
/// first. A whole table is one job with `part == 0` and no predicate; a
/// split table is one job per key range (`part` 1..N, one predicate
/// each).
pub(crate) struct Job {
    /// Index into [`WorkerCtx::tasks`]: the table this job dumps.
    pub table: usize,
    /// Part of a split table (1..N over its key ranges); `0` for a
    /// whole-table job.
    pub part: usize,
    /// Estimated rows: the queue is drained largest first.
    pub est_rows: u64,
    /// Key-range predicate of a split job (`[c] < b`, ...); `None` for a
    /// whole-table job, whose streamed SQL carries no WHERE at all.
    pub predicate: Option<String>,
}

/// Largest estimate first; ties keep (table, part) order, so the queue
/// is deterministic and description order wins among equals.
pub(crate) fn order_jobs(jobs: &mut [Job]) {
    jobs.sort_by_key(|job| (Reverse(job.est_rows), job.table, job.part));
}

/// Shared state of a draining queue: the next job index to hand out, the
/// first error (fail-fast dispatch stops when it is set), one manifest
/// result slot per table so the manifest ends up in description order
/// regardless of completion order, and the finished chunk files of a
/// split table's range jobs, assembled once its last range lands.
#[derive(Debug)]
pub(crate) struct WorkState {
    pub next: usize,
    pub first_err: Option<ToolError>,
    pub results: Vec<Option<TableSnapshot>>,
    /// Finished chunk files of a split table's range jobs, keyed by
    /// (table, part); drained when the table's last range job lands.
    pub range_chunks: HashMap<(usize, usize), Vec<WrittenChunk>>,
    /// Range jobs of each split table still outstanding. It reaches 0
    /// only when every range succeeded — a failed job never decrements
    /// it — and that is when the table is assembled.
    pub range_pending: Vec<usize>,
}

/// Everything a worker needs, borrowed from the run: the tables, the
/// ordered job queue, the per-table progress bars, the destination and
/// the shared queue state. Shared by reference across the worker
/// threads, so it must stay `Sync`.
pub(crate) struct WorkerCtx<'a> {
    pub tasks: &'a [TableTask],
    pub jobs: &'a [Job],
    pub bars: &'a [crate::progress::Task],
    pub dest: &'a Path,
    /// Rows per chunk file; 0 = unlimited (one file per table).
    pub chunk_rows: u64,
    /// Range jobs per table (0 = one whole-table job): a table is
    /// assembled and published when its last range job lands.
    pub range_parts: Vec<usize>,
    pub shared: Arc<Mutex<WorkState>>,
}

/// How one job ended.
enum JobOutcome {
    /// The table is published (whole-table job, or the last range of a
    /// split table): its manifest entry, or the failure.
    Done(Result<TableSnapshot, ToolError>),
    /// A range job that is not its table's last: the chunks are stashed
    /// in the shared state and nothing is published yet.
    Pending,
}

/// Publish one finished job's chunk files. A whole-table job publishes
/// directly (today's path); a range job stashes its part, and the
/// table's LAST range — every range succeeded, since a failed job never
/// decrements `range_pending` — assembles all parts in key order and
/// publishes them as the table's final part files.
fn finish_job(ctx: &WorkerCtx<'_>, job: &Job, chunks: Vec<WrittenChunk>) -> JobOutcome {
    let index = job.table;
    let task = &ctx.tasks[index];
    if job.predicate.is_none() {
        // One warning per table whose text was decoded with replacement
        // characters: the count is rows, never occurrences, and the
        // warning never names a value.
        warn_lossy(&task.label, chunks.iter().map(|c| c.lossy_values).sum());
        return JobOutcome::Done(publish_chunks(ctx.dest, task, chunks));
    }
    let mut g = ctx.shared.lock().expect("backup work queue");
    g.range_chunks.insert((index, job.part), chunks);
    g.range_pending[index] -= 1;
    if g.range_pending[index] > 0 {
        return JobOutcome::Pending;
    }
    // The table's last range: its parts in key order.
    let parts: Vec<Vec<WrittenChunk>> = (1..=ctx.range_parts[index])
        .map(|part| {
            g.range_chunks
                .remove(&(index, part))
                .expect("every range job of the table succeeded")
        })
        .collect();
    drop(g);
    warn_lossy(
        &task.label,
        parts.iter().flatten().map(|c| c.lossy_values).sum(),
    );
    JobOutcome::Done(publish_range_chunks(ctx.dest, task, parts))
}

/// One warning per table whose text was decoded with replacement
/// characters: the count is rows, never occurrences, and the warning
/// never names a value.
fn warn_lossy(label: &str, lossy: u64) {
    if lossy > 0 {
        crate::progress::current().warn(&format!(
            "{label}: {lossy} value(s) contained invalid text and were replaced"
        ));
    }
}

/// Pull jobs until the queue is empty or a job failed: the first error
/// stops dispatch (fail-fast), and each job's result lands in its
/// table's own manifest slot. The table's progress bar starts when its
/// first job starts and finishes when its last one completes.
async fn worker<S: DbSession>(session: &mut S, ctx: &WorkerCtx<'_>) {
    loop {
        // Fail-fast: stop dispatching the moment a job failed.
        let job_index = {
            let mut g = ctx.shared.lock().expect("backup work queue");
            if g.first_err.is_some() || g.next >= ctx.jobs.len() {
                break;
            }
            let job_index = g.next;
            g.next += 1;
            job_index
        };
        let job = &ctx.jobs[job_index];
        let index = job.table;
        let task = &ctx.tasks[index];
        let bar = &ctx.bars[index];
        let expected_chunks = chunks_for(job.est_rows, ctx.chunk_rows).max(1);
        bar.start();
        // A whole-table job writes under the table's own base stem; a
        // range job under `<base>.rNNNN`, so parts never collide and
        // the table is assembled from them when its last part lands.
        let base_path = match &job.predicate {
            Some(_) => super::parquet::range_tmp_base(&ctx.dest.join(&task.base), job.part),
            None => ctx.dest.join(&task.base),
        };
        // A range job streams the task's select list narrowed by its
        // validated predicate (the bounds were checked before they were
        // interpolated); a whole-table job streams no WHERE at all.
        let sql = match &job.predicate {
            Some(predicate) => format!("{} WHERE {predicate}", task.sql),
            None => task.sql.clone(),
        };
        let column_names: Vec<String> = task.columns.iter().map(|c| c.name.clone()).collect();
        // The catalog's declared types fix every column's Parquet storage
        // kind before the first row, so a late first value can never clash
        // with the schema (and every split range agrees on the types).
        let kinds: Vec<super::parquet::ColKind> = task
            .columns
            .iter()
            .map(|c| super::parquet::catalog_kind(&c.data_type))
            .collect();
        // Bounded streaming is per job: at most one BATCH_ROWS buffer
        // per in-flight job, so peak memory stays proportional to the
        // number of workers.
        let mut stream = session.stream_rows(&sql);
        let dumped = super::parquet::write_table_parquet(
            &task.label,
            &column_names,
            &kinds,
            &base_path,
            ctx.chunk_rows,
            &mut stream,
            &|i| {
                // The estimate can be stale: never show chunk 7/5.
                let of = expected_chunks.max(i as u64);
                bar.set_chunk(i as u32, of as u32);
            },
            &|n| bar.inc(n),
        )
        .await;
        let outcome = match dumped {
            Ok(chunks) => finish_job(ctx, job, chunks),
            Err(e) => JobOutcome::Done(Err(e)),
        };
        match &outcome {
            JobOutcome::Done(Ok(entry)) => {
                bar.set_total(entry.row_count);
                bar.set_chunk(
                    entry.data_files().len() as u32,
                    entry.data_files().len() as u32,
                );
                bar.finish();
            }
            JobOutcome::Done(Err(e)) => bar.fail(&e.to_string()),
            // Not the table's last range: its bar keeps running.
            JobOutcome::Pending => {}
        }
        let mut g = ctx.shared.lock().expect("backup work queue");
        match outcome {
            JobOutcome::Done(Ok(entry)) => g.results[index] = Some(entry),
            JobOutcome::Done(Err(e)) => {
                if g.first_err.is_none() {
                    g.first_err = Some(e);
                }
            }
            JobOutcome::Pending => {}
        }
        if g.first_err.is_some() {
            break;
        }
    }
}

/// Drain the queue with one worker per session.
///
/// On a multi-thread runtime with more than one session each session's
/// work runs on its own OS thread (`block_in_place` plus scoped threads
/// borrowing the sessions, each thread re-entering the async context
/// with `handle.block_on`), so row decoding, Parquet encoding and
/// SHA-256 hashing run truly in parallel; the network driver stays on
/// the main runtime. `block_in_place` panics on a current-thread
/// runtime — hence the flavor guard — and the sessions are never
/// `tokio::spawn`ed: native async-fn-in-trait futures of a generic `S`
/// are not provably `Send`. A current-thread runtime (or a single
/// session) keeps the previous model instead: concurrent futures over
/// disjoint `&mut S`, polled on the current task.
pub(crate) async fn run_workers<S: DbSession>(sessions: &mut [S], ctx: &WorkerCtx<'_>) {
    let handle = Handle::current();
    if handle.runtime_flavor() == RuntimeFlavor::MultiThread && sessions.len() > 1 {
        tokio::task::block_in_place(|| {
            std::thread::scope(|scope| {
                for session in sessions.iter_mut() {
                    let handle = &handle;
                    scope.spawn(move || handle.block_on(worker(session, ctx)));
                }
            });
        });
    } else {
        let mut workers = FuturesUnordered::new();
        for session in sessions.iter_mut() {
            workers.push(worker(session, ctx));
        }
        while workers.next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(table: usize, part: usize, est_rows: u64) -> Job {
        Job {
            table,
            part,
            est_rows,
            predicate: None,
        }
    }

    /// Largest estimate first; ties keep (table, part) order.
    #[test]
    fn largest_jobs_are_dispatched_first() {
        let mut jobs = vec![job(0, 0, 10), job(1, 0, 500), job(2, 0, 500), job(3, 0, 7)];
        order_jobs(&mut jobs);
        assert_eq!(
            jobs.iter().map(|j| j.table).collect::<Vec<_>>(),
            [1, 2, 0, 3]
        );
    }
}
