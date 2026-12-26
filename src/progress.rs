//! CLI progress dashboard and result tables, rendered with `rich_rust`.
//!
//! Every long-running command (`backup`, `restore`, `datasync`) runs inside
//! a [`ProgressSession`]. The session owns one live dashboard on stderr:
//!
//! ```text
//!  Backup  mydb -> ./out                                         00:01:12
//!  ✔ Reading catalog                                                0.8s
//!  ✔ Writing descriptions                                           1.2s
//!  ⠹ Dumping tables  [██████████╸···········]  14/40 tables  35%
//!      rows 1.2B/3.4B · 2.1M rows/s · elapsed 00:09:10 · eta 00:17:02
//!      ⠹ dbo.Orders     [████████╸····]  64%  chunk 3/5  32.1M/50.0M rows
//!      ⠹ dbo.Customers  1,204,332 rows
//! ```
//!
//! Work is reported through three small handles instead of terminal calls:
//!
//! - [`ProgressSession`]: owns the dashboard; [`ProgressSession::finish`]
//!   stops it and prints a per-table result table;
//! - [`Stage`]: one phase (catalog, table data, ...) holding many tasks;
//! - [`Task`]: one unit of work (a table) with optional row total, chunk
//!   position, and a done / failed / skipped outcome.
//!
//! Code deep in the pipeline reaches the active session through
//! [`current`], so no progress parameter has to be threaded through the
//! backup / restore / datasync call chains. Outside a session (the TUI,
//! tests, piped or cron runs) every handle is a no-op: nothing is drawn and
//! nothing is written, so instrumented code stays script- and test-safe.
//!
//! All state is atomics behind `Arc`s; handles are `Send + Sync + Clone`
//! and are used from async workers and from the datasync worker threads
//! alike. The dashboard is a [`Renderable`] that re-reads that state on
//! every `Live` refresh tick.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rich_rust::prelude::*;
use rich_rust::renderables::Renderable;

use crate::data::chunk_plan::ChunkPlan;

/// Marker for "row total not known" in [`TaskState::total`].
const UNKNOWN: u64 = u64::MAX;
/// At most this many in-flight tasks get their own dashboard line.
const MAX_ACTIVE_LINES: usize = 12;
/// At most this many table rows in a final result table.
const MAX_SUMMARY_ROWS: usize = 40;
/// Spinner frames (braille dots).
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// ---------------------------------------------------------------------------
// Global enable switch and the ambient session
// ---------------------------------------------------------------------------

static ENABLED: AtomicBool = AtomicBool::new(false);
static CURRENT: Mutex<Option<Progress>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Allow sessions to draw. Called once by the CLI dispatcher for
/// non-interactive commands; the TUI never calls it, so TUI-driven
/// backup/restore stays silent on stderr.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The active progress handle, or a no-op handle when no session runs.
pub fn current() -> Progress {
    lock(&CURRENT).clone().unwrap_or_else(Progress::disabled)
}

/// Start a dashboard session titled `title` with a one-line `subtitle`
/// (database, paths). Returns a no-op session when progress is not
/// [`enable`]d or stderr is not a real terminal.
pub fn session(title: &str, subtitle: &str) -> ProgressSession {
    let progress = if ENABLED.load(Ordering::Relaxed) && stderr_supports_live() {
        Progress::live(title, subtitle)
    } else {
        Progress::disabled()
    };
    *lock(&CURRENT) = Some(progress.clone());
    ProgressSession {
        progress,
        finished: false,
    }
}

/// Stderr must be a terminal that understands ANSI cursor control.
fn stderr_supports_live() -> bool {
    if !std::io::stderr().is_terminal() {
        return false;
    }
    if std::env::var("TSQL_PROGRESS").is_ok_and(|v| v == "0" || v.eq_ignore_ascii_case("off")) {
        return false;
    }
    #[cfg(windows)]
    {
        // Turns on virtual-terminal processing; false on consoles that
        // cannot do ANSI, which then get the plain (non-live) output.
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        std::env::var("TERM").map_or(true, |t| t != "dumb")
    }
}

/// Owner of the running dashboard. Dropping it without
/// [`ProgressSession::finish`] stops the dashboard quietly (error paths).
pub struct ProgressSession {
    progress: Progress,
    finished: bool,
}

impl ProgressSession {
    /// Handle for stages and tasks (same as [`current`] while this runs).
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    /// Stop the dashboard and print the per-table result tables.
    pub fn finish(mut self) {
        self.finished = true;
        self.progress.close(true);
    }
}

impl Drop for ProgressSession {
    fn drop(&mut self) {
        if !self.finished {
            self.progress.close(false);
        }
        *lock(&CURRENT) = None;
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

const PENDING: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;
const FAILED: u8 = 3;
const SKIPPED: u8 = 4;

struct TaskState {
    label: String,
    status: AtomicU8,
    pos: AtomicU64,
    total: AtomicU64,
    chunk: AtomicU32,
    chunks: AtomicU32,
    started: Mutex<Option<Instant>>,
    elapsed_ms: AtomicU64,
    note: Mutex<String>,
    /// Rows of the owning stage, shared so the stage can show throughput.
    stage_rows: Arc<AtomicU64>,
}

impl TaskState {
    fn status(&self) -> u8 {
        self.status.load(Ordering::Relaxed)
    }

    fn total(&self) -> Option<u64> {
        let t = self.total.load(Ordering::Relaxed);
        (t != UNKNOWN).then_some(t)
    }

    fn elapsed(&self) -> Duration {
        match self.status() {
            RUNNING => lock(&self.started).map_or(Duration::ZERO, |s| s.elapsed()),
            PENDING => Duration::ZERO,
            _ => Duration::from_millis(self.elapsed_ms.load(Ordering::Relaxed)),
        }
    }

    fn close(&self, status: u8, note: &str) {
        let elapsed = lock(&self.started).map_or(Duration::ZERO, |s| s.elapsed());
        self.elapsed_ms
            .store(elapsed.as_millis() as u64, Ordering::Relaxed);
        if !note.is_empty() {
            *lock(&self.note) = note.to_string();
        }
        self.status.store(status, Ordering::Relaxed);
    }
}

struct StageState {
    name: String,
    unit: &'static str,
    /// One bar for the whole stage (single task) vs. many tasks.
    single: bool,
    started: Instant,
    ended: Mutex<Option<(Duration, bool)>>,
    detail: Mutex<String>,
    rows: Arc<AtomicU64>,
    tasks: Mutex<Vec<Arc<TaskState>>>,
}

impl StageState {
    fn elapsed(&self) -> Duration {
        lock(&self.ended).map_or_else(|| self.started.elapsed(), |(d, _)| d)
    }
}

struct Inner {
    title: String,
    subtitle: String,
    started: Instant,
    stages: Mutex<Vec<Arc<StageState>>>,
    console: Arc<Console>,
    live: Mutex<Option<Live>>,
}

/// Cheap, cloneable handle to the running dashboard (or a no-op).
#[derive(Clone, Default)]
pub struct Progress {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Progress")
            .field("live", &self.inner.is_some())
            .finish()
    }
}

impl Progress {
    /// A handle that draws nothing.
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    fn live(title: &str, subtitle: &str) -> Self {
        let console = Console::builder()
            .force_terminal(true)
            .file(Box::new(std::io::stderr()))
            .build()
            .shared();
        Self::live_on(console, title, subtitle)
    }

    fn live_on(console: Arc<Console>, title: &str, subtitle: &str) -> Self {
        let inner = Arc::new(Inner {
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            started: Instant::now(),
            stages: Mutex::new(Vec::new()),
            console: Arc::clone(&console),
            live: Mutex::new(None),
        });
        let live = Live::with_options(
            console,
            LiveOptions {
                refresh_per_second: 10.0,
                // Keep the final frame; stdout/stderr are not captured
                // because nothing prints while the dashboard runs.
                transient: false,
                redirect_stdout: false,
                redirect_stderr: false,
                ..LiveOptions::default()
            },
        )
        .renderable(Dashboard {
            inner: Arc::clone(&inner),
        });
        if live.start(true).is_ok() {
            *lock(&inner.live) = Some(live);
        }
        Self { inner: Some(inner) }
    }

    /// Print a warning line. While the dashboard is live it lands above
    /// the dashboard; otherwise it goes to stderr as before.
    pub fn warn(&self, message: &str) {
        match &self.inner {
            Some(inner) => inner
                .console
                .print_styled(&format!("warning: {message}"), st("yellow")),
            None => eprintln!("warning: {message}"),
        }
    }

    /// Whether anything is being drawn.
    pub fn is_live(&self) -> bool {
        self.inner.is_some()
    }

    /// Open a multi-task stage (a bar for the stage plus one line per
    /// running task). `unit` names what task positions count (`rows`).
    /// The previous stage is closed first if still open.
    pub fn stage(&self, name: &str, unit: &'static str) -> Stage {
        self.open_stage(name, unit, false)
    }

    /// Open a stage consisting of one task: `step` for an open-ended action
    /// (catalog read), or with [`Task::set_total`] a counted bar.
    pub fn step(&self, name: &str, unit: &'static str) -> Task {
        let stage = self.open_stage(name, unit, true);
        let task = stage.task(name, None);
        task.start();
        // The task closes the stage; keep the stage alive inside it.
        Task {
            state: task.state,
            stage: Some(Arc::new(stage)),
        }
    }

    fn open_stage(&self, name: &str, unit: &'static str, single: bool) -> Stage {
        let Some(inner) = &self.inner else {
            return Stage { state: None };
        };
        let mut stages = lock(&inner.stages);
        if let Some(prev) = stages.last() {
            close_stage(prev, true);
        }
        let state = Arc::new(StageState {
            name: name.to_string(),
            unit,
            single,
            started: Instant::now(),
            ended: Mutex::new(None),
            detail: Mutex::new(String::new()),
            rows: Arc::new(AtomicU64::new(0)),
            tasks: Mutex::new(Vec::new()),
        });
        stages.push(Arc::clone(&state));
        Stage { state: Some(state) }
    }

    /// Stop the dashboard; with `summary` print the result tables.
    fn close(&self, summary: bool) {
        let Some(inner) = &self.inner else { return };
        let stages: Vec<Arc<StageState>> = lock(&inner.stages).clone();
        if let Some(last) = stages.last() {
            close_stage(last, summary);
        }
        if let Some(live) = lock(&inner.live).take() {
            let _ = live.stop();
        }
        if summary {
            print_results(&inner.console, &stages);
        }
    }
}

fn close_stage(stage: &StageState, ok: bool) {
    let mut ended = lock(&stage.ended);
    if ended.is_none() {
        let failed = lock(&stage.tasks)
            .iter()
            .any(|t| t.status() == FAILED || t.status() == RUNNING);
        *ended = Some((stage.started.elapsed(), ok && !failed));
    }
}

// ---------------------------------------------------------------------------
// Stage and task handles
// ---------------------------------------------------------------------------

/// One phase of a run; add a [`Task`] per unit of work.
pub struct Stage {
    state: Option<Arc<StageState>>,
}

impl Stage {
    /// Register a task (initially pending, drawn once started). `total` is
    /// the expected position count (rows) when known.
    pub fn task(&self, label: &str, total: Option<u64>) -> Task {
        let Some(stage) = &self.state else {
            return Task::none();
        };
        let state = Arc::new(TaskState {
            label: label.to_string(),
            status: AtomicU8::new(PENDING),
            pos: AtomicU64::new(0),
            total: AtomicU64::new(total.unwrap_or(UNKNOWN)),
            chunk: AtomicU32::new(0),
            chunks: AtomicU32::new(0),
            started: Mutex::new(None),
            elapsed_ms: AtomicU64::new(0),
            note: Mutex::new(String::new()),
            stage_rows: Arc::clone(&stage.rows),
        });
        lock(&stage.tasks).push(Arc::clone(&state));
        Task {
            state: Some(state),
            stage: None,
        }
    }

    /// Short result text shown after the stage name once it is closed
    /// (`40 tables`, `3 failed`).
    pub fn set_detail(&self, detail: &str) {
        if let Some(stage) = &self.state {
            *lock(&stage.detail) = detail.to_string();
        }
    }

    /// Close the stage successfully (a failed task still marks it failed).
    pub fn finish(&self) {
        if let Some(stage) = &self.state {
            close_stage(stage, true);
        }
    }

    /// Close the stage as failed.
    pub fn fail(&self) {
        if let Some(stage) = &self.state {
            close_stage(stage, false);
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // An early return (`?`) must not leave the stage spinning.
        if let Some(stage) = &self.state {
            let all_done = lock(&stage.tasks)
                .iter()
                .all(|t| matches!(t.status(), DONE | SKIPPED));
            close_stage(stage, all_done);
        }
    }
}

/// One unit of work inside a stage. Clone freely; clones share state.
#[derive(Clone)]
pub struct Task {
    state: Option<Arc<TaskState>>,
    /// Set for [`Progress::step`] tasks: the stage this task alone makes up.
    stage: Option<Arc<Stage>>,
}

impl Task {
    /// A task that records nothing.
    pub fn none() -> Self {
        Self {
            state: None,
            stage: None,
        }
    }

    /// Mark the task as running (starts its clock).
    pub fn start(&self) {
        if let Some(t) = &self.state {
            let mut started = lock(&t.started);
            if started.is_none() {
                *started = Some(Instant::now());
            }
            drop(started);
            t.status.store(RUNNING, Ordering::Relaxed);
        }
    }

    /// Set / replace the expected position count.
    pub fn set_total(&self, total: u64) {
        if let Some(t) = &self.state {
            t.total.store(total, Ordering::Relaxed);
        }
    }

    /// Record the chunk file being processed (`index` is 1-based).
    pub fn set_chunk(&self, index: u32, of: u32) {
        if let Some(t) = &self.state {
            t.chunk.store(index, Ordering::Relaxed);
            t.chunks.store(of, Ordering::Relaxed);
        }
    }

    /// Advance the position (rows done) by `n`.
    pub fn inc(&self, n: u64) {
        if let Some(t) = &self.state {
            t.pos.fetch_add(n, Ordering::Relaxed);
            t.stage_rows.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Finish successfully. A known total is reconciled to the position.
    pub fn finish(&self) {
        if let Some(t) = &self.state {
            if t.total().is_none() {
                t.total
                    .store(t.pos.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            t.close(DONE, "");
        }
        self.close_single_stage();
    }

    /// Finish as failed with a short reason (never row data).
    pub fn fail(&self, reason: &str) {
        if let Some(t) = &self.state {
            t.close(FAILED, reason);
        }
        self.close_single_stage();
    }

    /// Finish as skipped with the reason.
    pub fn skip(&self, reason: &str) {
        if let Some(t) = &self.state {
            t.close(SKIPPED, reason);
        }
        self.close_single_stage();
    }

    fn close_single_stage(&self) {
        if let Some(stage) = &self.stage {
            stage.finish();
        }
    }
}

// ---------------------------------------------------------------------------
// Dashboard rendering
// ---------------------------------------------------------------------------

struct Dashboard {
    inner: Arc<Inner>,
}

fn st(spec: &str) -> Style {
    Style::parse(spec).unwrap_or_default()
}

/// One output line made of styled pieces, cut to `width` cells.
struct Line(Vec<(String, Option<Style>)>);

impl Line {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(mut self, text: impl Into<String>, style: Option<Style>) -> Self {
        self.0.push((text.into(), style));
        self
    }

    fn plain(self, text: impl Into<String>) -> Self {
        self.push(text, None)
    }

    fn styled(self, text: impl Into<String>, spec: &str) -> Self {
        self.push(text, Some(st(spec)))
    }

    fn segments(self, width: usize, out: &mut Vec<Segment<'static>>) {
        let mut left = width.saturating_sub(1).max(1);
        for (text, style) in self.0 {
            if left == 0 {
                break;
            }
            let cells = cells_of(&text);
            if cells <= left {
                left -= cells;
                out.push(Segment::new(text, style));
            } else {
                let mut cut = String::new();
                let mut used = 0;
                for ch in text.chars() {
                    let w = cells_of(ch.encode_utf8(&mut [0; 4]));
                    if used + w > left.saturating_sub(1) {
                        break;
                    }
                    used += w;
                    cut.push(ch);
                }
                cut.push('…');
                out.push(Segment::new(cut, style));
                left = 0;
            }
        }
        out.push(Segment::line());
    }
}

fn cells_of(s: &str) -> usize {
    rich_rust::cells::cell_len(s)
}

impl Renderable for Dashboard {
    fn render<'a>(&'a self, _console: &Console, options: &ConsoleOptions) -> Vec<Segment<'a>> {
        let width = options.max_width.max(20);
        let inner = &self.inner;
        let spin = SPINNER[(inner.started.elapsed().as_millis() / 100) as usize % SPINNER.len()];
        let mut out: Vec<Segment<'static>> = Vec::new();

        // Header
        Line::new()
            .styled(format!(" {}", inner.title), "bold cyan")
            .styled(format!("  {}", inner.subtitle), "dim")
            .styled(
                format!("  {}", fmt_duration(inner.started.elapsed())),
                "bold",
            )
            .segments(width, &mut out);

        let stages = lock(&inner.stages).clone();
        for stage in &stages {
            let ended = *lock(&stage.ended);
            match ended {
                Some((elapsed, ok)) => {
                    let detail = lock(&stage.detail).clone();
                    let (mark, color) = if ok {
                        ("✔", "green")
                    } else {
                        ("✘", "bold red")
                    };
                    let mut line = Line::new()
                        .plain(" ")
                        .styled(mark, color)
                        .plain(format!(" {}", stage.name));
                    if !detail.is_empty() {
                        line = line.styled(format!("  {detail}"), "dim");
                    }
                    line.styled(format!("  {}", fmt_short(elapsed)), "dim")
                        .segments(width, &mut out);
                }
                None => render_running_stage(stage, spin, width, &mut out),
            }
        }
        out
    }
}

fn render_running_stage(
    stage: &StageState,
    spin: &str,
    width: usize,
    out: &mut Vec<Segment<'static>>,
) {
    let tasks = lock(&stage.tasks).clone();
    let elapsed = stage.elapsed();
    if stage.single {
        let Some(t) = tasks.first() else { return };
        let pos = t.pos.load(Ordering::Relaxed);
        let mut line = Line::new()
            .plain(" ")
            .styled(spin, "cyan")
            .plain(format!(" {}", stage.name));
        match t.total() {
            Some(total) if total > 0 => {
                line = bar_line(line, pos as f64 / total as f64, 24)
                    .plain(format!(
                        "  {}/{} {}",
                        fmt_int(pos),
                        fmt_int(total),
                        stage.unit
                    ))
                    .styled(format!("  eta {}", eta(pos, total, elapsed)), "dim");
            }
            _ => {
                if stage.unit.is_empty() {
                    line = line.styled("…", "dim");
                } else {
                    line = line.plain(format!("  {} {}", fmt_int(pos), stage.unit));
                }
            }
        }
        line.styled(format!("  {}", fmt_short(elapsed)), "dim")
            .segments(width, out);
        return;
    }

    let n_total = tasks.len();
    let n_done = tasks
        .iter()
        .filter(|t| matches!(t.status(), DONE | FAILED | SKIPPED))
        .count();
    let rows_done = stage.rows.load(Ordering::Relaxed);
    let all_known = !tasks.is_empty() && tasks.iter().all(|t| t.total().is_some());
    let rows_total: u64 = tasks.iter().filter_map(|t| t.total()).sum();
    // Overall fraction: by rows when every table's size is known (a 50 GB
    // table must not count like an empty one), else by finished tables.
    let (frac, eta_text) = if all_known && rows_total > 0 {
        (
            (rows_done as f64 / rows_total as f64).min(1.0),
            eta(rows_done, rows_total, elapsed),
        )
    } else if n_total > 0 {
        (
            n_done as f64 / n_total as f64,
            eta(n_done as u64, n_total as u64, elapsed),
        )
    } else {
        (0.0, "--:--".to_string())
    };
    let line = Line::new()
        .plain(" ")
        .styled(spin, "cyan")
        .plain(format!(" {}", stage.name));
    bar_line(line, frac, 24)
        .plain(format!("  {n_done}/{n_total} tables"))
        .styled(format!("  {:>3}%", (frac * 100.0) as u32), "bold")
        .segments(width, out);

    let speed = rows_done as f64 / elapsed.as_secs_f64().max(0.001);
    let rows_text = if all_known {
        format!("{}/{}", fmt_compact(rows_done), fmt_compact(rows_total))
    } else {
        fmt_compact(rows_done)
    };
    Line::new()
        .plain("     ")
        .styled(
            format!(
                "{} {} · {}/s · elapsed {} · eta {}",
                rows_text,
                stage.unit,
                fmt_compact(speed as u64),
                fmt_duration(elapsed),
                eta_text
            ),
            "dim",
        )
        .segments(width, out);

    // In-flight tasks, then the most recent failures.
    let running: Vec<&Arc<TaskState>> = tasks.iter().filter(|t| t.status() == RUNNING).collect();
    let label_w = running
        .iter()
        .take(MAX_ACTIVE_LINES)
        .map(|t| cells_of(&t.label))
        .max()
        .unwrap_or(0)
        .min(40);
    for t in running.iter().take(MAX_ACTIVE_LINES) {
        let pos = t.pos.load(Ordering::Relaxed);
        let mut line = Line::new()
            .plain("     ")
            .styled(spin, "cyan")
            .styled(format!(" {:<label_w$}", t.label), "bold");
        match t.total() {
            Some(total) if total > 0 => {
                line = bar_line(line, pos as f64 / total as f64, 16)
                    .plain(format!(" {:>3}%", (pos * 100 / total.max(1)).min(100)));
                line = line.styled(
                    format!("  {}/{}", fmt_compact(pos), fmt_compact(total)),
                    "dim",
                );
            }
            _ => line = line.styled(format!("  {} {}", fmt_int(pos), stage.unit), "dim"),
        }
        let chunks = t.chunks.load(Ordering::Relaxed);
        if chunks > 1 {
            line = line.styled(
                format!(
                    "  chunk {}/{}",
                    t.chunk.load(Ordering::Relaxed).max(1),
                    chunks
                ),
                "magenta",
            );
        }
        line.segments(width, out);
    }
    if running.len() > MAX_ACTIVE_LINES {
        Line::new()
            .styled(
                format!("     … {} more running", running.len() - MAX_ACTIVE_LINES),
                "dim",
            )
            .segments(width, out);
    }
    for t in tasks.iter().filter(|t| t.status() == FAILED).rev().take(3) {
        Line::new()
            .plain("     ")
            .styled("✘ ", "bold red")
            .styled(t.label.clone(), "red")
            .styled(format!("  {}", lock(&t.note)), "dim red")
            .segments(width, out);
    }
}

/// Append a rich_rust [`ProgressBar`] (`frac` in 0..=1, `width` cells) to
/// `line`, keeping its own segment styles.
fn bar_line(mut line: Line, frac: f64, width: usize) -> Line {
    let mut bar = ProgressBar::new()
        .width(width)
        .show_brackets(false)
        .show_percentage(false)
        .bar_style(BarStyle::Block)
        .completed_style(st("green"))
        .remaining_style(st("bright_black"))
        .pulse_style(st("bold cyan"));
    bar.set_progress(frac.clamp(0.0, 1.0));
    line = line.plain("  ");
    for seg in bar.render(width) {
        if seg.text != "\n" {
            line.0.push((seg.text.into_owned(), seg.style));
        }
    }
    line
}

fn eta(done: u64, total: u64, elapsed: Duration) -> String {
    if done == 0 || total <= done {
        return "--:--".to_string();
    }
    let per = elapsed.as_secs_f64() / done as f64;
    fmt_duration(Duration::from_secs_f64(per * (total - done) as f64))
}

// ---------------------------------------------------------------------------
// Number / time formatting
// ---------------------------------------------------------------------------

/// `1234567` -> `1,234,567`.
pub fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `1_234_567` -> `1.2M`, `50_000_000_000` -> `50.0B`.
pub fn fmt_compact(n: u64) -> String {
    const UNITS: [(f64, &str); 3] = [(1e9, "B"), (1e6, "M"), (1e3, "K")];
    let v = n as f64;
    for (scale, suffix) in UNITS {
        if v >= scale {
            return format!("{:.1}{suffix}", v / scale);
        }
    }
    n.to_string()
}

/// `h:mm:ss` or `mm:ss`.
pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// `0.8s`, `12s`, `3m04s`, `1h02m`.
pub fn fmt_short(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else if s < 60.0 {
        format!("{s:.0}s")
    } else if s < 3600.0 {
        format!("{}m{:02}s", s as u64 / 60, s as u64 % 60)
    } else {
        format!("{}h{:02}m", s as u64 / 3600, (s as u64 % 3600) / 60)
    }
}

// ---------------------------------------------------------------------------
// Result tables
// ---------------------------------------------------------------------------

fn status_cell(status: u8) -> Cell {
    match status {
        DONE => Cell::from_markup("[green]✔ done[/]"),
        FAILED => Cell::from_markup("[bold red]✘ failed[/]"),
        SKIPPED => Cell::from_markup("[yellow]– skipped[/]"),
        RUNNING => Cell::from_markup("[red]interrupted[/]"),
        _ => Cell::from_markup("[dim]not run[/]"),
    }
}

/// Print the per-table result of every multi-task stage on `console`.
fn print_results(console: &Console, stages: &[Arc<StageState>]) {
    for stage in stages.iter().filter(|s| !s.single) {
        let tasks = lock(&stage.tasks).clone();
        if tasks.is_empty() {
            continue;
        }
        let mut order: Vec<&Arc<TaskState>> = tasks.iter().collect();
        // Problems first, then the biggest tables.
        order.sort_by_key(|t| {
            (
                matches!(t.status(), DONE) as u8,
                std::cmp::Reverse(t.pos.load(Ordering::Relaxed)),
            )
        });
        let mut table = Table::new()
            .title(Text::styled(stage.name.clone(), st("bold cyan")))
            .header_style(st("bold"))
            .border_style(st("bright_black"))
            .box_style(&rich_rust::r#box::ROUNDED)
            .with_column(Column::new("Table"))
            .with_column(Column::new("Rows").justify(JustifyMethod::Right))
            .with_column(Column::new("Files").justify(JustifyMethod::Right))
            .with_column(Column::new("Time").justify(JustifyMethod::Right))
            .with_column(Column::new("Status"))
            .with_column(Column::new("Note"));
        for t in order.iter().take(MAX_SUMMARY_ROWS) {
            let chunks = t.chunks.load(Ordering::Relaxed);
            table.add_row(Row::new(vec![
                Cell::new(Text::new(t.label.clone())),
                Cell::new(Text::new(fmt_int(t.pos.load(Ordering::Relaxed)))),
                Cell::new(Text::new(if chunks > 0 {
                    chunks.to_string()
                } else {
                    "-".to_string()
                })),
                Cell::new(Text::new(fmt_short(t.elapsed()))),
                status_cell(t.status()),
                Cell::new(Text::new(lock(&t.note).clone())),
            ]));
        }
        let done = tasks.iter().filter(|t| t.status() == DONE).count();
        let failed = tasks.iter().filter(|t| t.status() == FAILED).count();
        let skipped = tasks.iter().filter(|t| t.status() == SKIPPED).count();
        let rows: u64 = tasks.iter().map(|t| t.pos.load(Ordering::Relaxed)).sum();
        let hidden = tasks.len().saturating_sub(MAX_SUMMARY_ROWS);
        let mut caption = format!(
            "{} tables · {} done · {} failed · {} skipped · {} rows · {}",
            tasks.len(),
            done,
            failed,
            skipped,
            fmt_int(rows),
            fmt_short(stage.elapsed())
        );
        if hidden > 0 {
            caption.push_str(&format!(" · {hidden} more not shown"));
        }
        let table = table.caption(Text::styled(caption, st("dim")));
        console.print_renderable(&table);
    }
}

/// Print a chunk plan (what `backup --plan-only` shows) on stdout.
pub fn print_chunk_plan(title: &str, plan: &ChunkPlan) {
    let console = Console::new();
    let unknown = "?";
    let mut table = Table::new()
        .title(Text::styled(title.to_string(), st("bold cyan")))
        .header_style(st("bold"))
        .border_style(st("bright_black"))
        .box_style(&rich_rust::r#box::ROUNDED)
        .with_column(Column::new("Table"))
        .with_column(Column::new("Rows (est.)").justify(JustifyMethod::Right))
        .with_column(Column::new("Chunk files").justify(JustifyMethod::Right));
    let mut order: Vec<_> = plan.tables.iter().collect();
    order.sort_by_key(|t| std::cmp::Reverse(t.rows.unwrap_or(0)));
    for t in order.iter().take(MAX_SUMMARY_ROWS * 5) {
        table.add_row(Row::new(vec![
            Cell::new(Text::new(t.table.clone())),
            Cell::new(Text::new(t.rows.map_or(unknown.to_string(), fmt_int))),
            Cell::new(Text::new(t.chunks.map_or(unknown.to_string(), fmt_int))),
        ]));
    }
    let per_chunk = if plan.chunk_rows == 0 {
        "unlimited rows per file".to_string()
    } else {
        format!("{} rows per chunk file", fmt_int(plan.chunk_rows))
    };
    let mut caption = format!(
        "{} tables · {} rows · {} files · {}",
        plan.tables.len(),
        fmt_int(plan.total_rows()),
        fmt_int(plan.total_chunks()),
        per_chunk
    );
    if !plan.fully_estimated() {
        caption.push_str(" · '?' = row count unavailable (one file at least)");
    }
    let hidden = plan.tables.len().saturating_sub(MAX_SUMMARY_ROWS * 5);
    if hidden > 0 {
        caption.push_str(&format!(" · {hidden} smaller tables not shown"));
    }
    console.print_renderable(&table.caption(Text::styled(caption, st("dim"))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formats() {
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(999), "999");
        assert_eq!(fmt_int(1_234_567), "1,234,567");
        assert_eq!(fmt_compact(999), "999");
        assert_eq!(fmt_compact(1_500), "1.5K");
        assert_eq!(fmt_compact(50_000_000_000), "50.0B");
        assert_eq!(fmt_duration(Duration::from_secs(75)), "01:15");
        assert_eq!(fmt_duration(Duration::from_secs(3_725)), "1:02:05");
        assert_eq!(fmt_short(Duration::from_millis(800)), "0.8s");
    }

    #[test]
    fn disabled_handles_are_noops() {
        let p = Progress::disabled();
        let stage = p.stage("tables", "rows");
        let task = stage.task("dbo.t", Some(10));
        task.start();
        task.inc(5);
        task.set_chunk(1, 2);
        task.finish();
        stage.finish();
        assert!(!p.is_live());
    }

    /// Render the dashboard into a buffer: stages, bars and the chunk
    /// counter must appear, and no line may exceed the width.
    #[test]
    fn dashboard_renders_tasks_and_chunks() {
        let console = Console::builder()
            .force_terminal(false)
            .width(100)
            .build()
            .shared();
        let inner = Arc::new(Inner {
            title: "Backup".into(),
            subtitle: "db -> out".into(),
            started: Instant::now(),
            stages: Mutex::new(Vec::new()),
            console,
            live: Mutex::new(None),
        });
        let progress = Progress {
            inner: Some(Arc::clone(&inner)),
        };
        let cat = progress.step("Reading catalog", "");
        cat.finish();
        let stage = progress.stage("Dumping tables", "rows");
        let big = stage.task("dbo.Orders", Some(50_000));
        let small = stage.task("dbo.Customers", None);
        let done = stage.task("dbo.Tiny", Some(3));
        done.start();
        done.inc(3);
        done.finish();
        big.start();
        big.set_chunk(3, 5);
        big.inc(32_000);
        small.start();
        small.inc(1_204);

        let dash = Dashboard {
            inner: Arc::clone(&inner),
        };
        let console = Console::builder().width(100).build();
        let opts = console.options();
        let text: String = dash
            .render(&console, &opts)
            .into_iter()
            .map(|s| s.text.into_owned())
            .collect();
        assert!(text.contains("Backup"), "{text}");
        assert!(text.contains("Reading catalog"), "{text}");
        assert!(text.contains("1/3 tables"), "{text}");
        assert!(text.contains("dbo.Orders"), "{text}");
        assert!(text.contains("chunk 3/5"), "{text}");
        assert!(text.contains("1,204 rows"), "{text}");
        for line in text.lines() {
            assert!(cells_of(line) <= 100, "line too wide: {line}");
        }
    }

    /// Writer that appends to a shared buffer, for capturing a full run.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A whole live run into a buffer: the dashboard is drawn, and closing
    /// with a summary prints the per-table result table.
    #[test]
    fn live_session_draws_and_prints_summary() {
        let capture = Capture::default();
        let console = Console::builder()
            .force_terminal(true)
            .width(100)
            .height(40)
            .file(Box::new(capture.clone()))
            .build()
            .shared();
        let progress = Progress::live_on(console, "Backup", "db -> out");
        assert!(progress.is_live());
        let stage = progress.stage("Dumping table data", "rows");
        let a = stage.task("dbo.Orders", Some(1_000));
        let b = stage.task("dbo.Broken", Some(10));
        a.start();
        a.set_chunk(1, 2);
        a.inc(400);
        b.start();
        b.fail("connection lost");
        std::thread::sleep(Duration::from_millis(350));
        a.inc(600);
        a.finish();
        stage.fail();
        progress.close(true);

        let out = String::from_utf8_lossy(&lock(&capture.0)).into_owned();
        let plain = strip_control_codes(&out);
        assert!(plain.contains("Backup"), "{plain}");
        assert!(plain.contains("dbo.Orders"), "{plain}");
        assert!(plain.contains("2 tables"), "{plain}");
        assert!(plain.contains("failed"), "{plain}");
        assert!(plain.contains("connection lost"), "{plain}");
        println!("{out}");
    }
}
