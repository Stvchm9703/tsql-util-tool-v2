//! Central job queue of a backup run.
//!
//! The chunk plan becomes a list of jobs ordered largest-estimate-first
//! ([`order_jobs`]); a free worker takes the next job and records its
//! result into the table's own manifest slot, so the manifest stays in
//! description order regardless of completion order. On a multi-thread
//! runtime each database session gets its own OS thread
//! ([`run_workers`]), so row decoding, Parquet encoding and SHA-256
//! hashing run truly in parallel while the network driver stays on the
//! main runtime. In this task every table is exactly one job
//! (`part == 0`, no predicate); range splitting comes later.

use std::cmp::Reverse;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::{StreamExt, stream::FuturesUnordered};
use tokio::runtime::{Handle, RuntimeFlavor};

use crate::data::TableSnapshot;
use crate::data::chunk_plan::chunks_for;
use crate::db::DbSession;
use crate::error::ToolError;

use super::{TableTask, publish_chunks};

/// One unit of dump work: part `part` of table `table` (the index into
/// the task list), sized by `est_rows` so the largest jobs are pulled
/// first. In this task every table is exactly one job with `part == 0`
/// and no predicate.
pub(crate) struct Job {
    /// Index into [`WorkerCtx::tasks`]: the table this job dumps.
    pub table: usize,
    /// Part of a split table; always 0 while every table is one
    /// whole-table job.
    pub part: usize,
    /// Estimated rows: the queue is drained largest first.
    pub est_rows: u64,
    /// Key-range predicate of a split job; `None` while every table is
    /// one whole-table job (range splitting arrives with T6-P5B).
    #[allow(dead_code)] // read once range predicates exist (T6-P5B)
    pub predicate: Option<String>,
}

/// Largest estimate first; ties keep (table, part) order, so the queue
/// is deterministic and description order wins among equals.
pub(crate) fn order_jobs(jobs: &mut [Job]) {
    jobs.sort_by_key(|job| (Reverse(job.est_rows), job.table, job.part));
}

/// Shared state of a draining queue: the next job index to hand out, the
/// first error (fail-fast dispatch stops when it is set), and one
/// manifest result slot per table so the manifest ends up in description
/// order regardless of completion order.
#[derive(Debug)]
pub(crate) struct WorkState {
    pub next: usize,
    pub first_err: Option<ToolError>,
    pub results: Vec<Option<TableSnapshot>>,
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
    pub shared: Arc<Mutex<WorkState>>,
}

/// Pull jobs until the queue is empty or a job failed: the first error
/// stops dispatch (fail-fast), and each job's result lands in its
/// table's own manifest slot. The table's progress bar starts when its
/// job starts and finishes when it completes.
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
        let base_path = ctx.dest.join(&task.base);
        let column_names: Vec<String> = task.columns.iter().map(|c| c.name.clone()).collect();
        // Bounded streaming is per table: at most one BATCH_ROWS buffer
        // per in-flight table, so peak memory stays proportional to the
        // number of workers.
        let mut stream = session.stream_rows(&task.sql);
        let dumped = super::parquet::write_table_parquet(
            &task.label,
            &column_names,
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
        let outcome: Result<TableSnapshot, ToolError> = match dumped {
            Ok(chunks) => {
                // One warning per table whose text was decoded with
                // replacement characters: the count is rows, never
                // occurrences, and the warning never names a value.
                let lossy: u64 = chunks.iter().map(|c| c.lossy_values).sum();
                if lossy > 0 {
                    crate::progress::current().warn(&format!(
                        "{}: {lossy} value(s) contained invalid text and were replaced",
                        task.label
                    ));
                }
                publish_chunks(ctx.dest, task, chunks)
            }
            Err(e) => Err(e),
        };
        match &outcome {
            Ok(entry) => {
                bar.set_total(entry.row_count);
                bar.set_chunk(
                    entry.data_files().len() as u32,
                    entry.data_files().len() as u32,
                );
                bar.finish();
            }
            Err(e) => bar.fail(&e.to_string()),
        }
        let mut g = ctx.shared.lock().expect("backup work queue");
        match outcome {
            Ok(entry) => g.results[index] = Some(entry),
            Err(e) => {
                if g.first_err.is_none() {
                    g.first_err = Some(e);
                }
            }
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
