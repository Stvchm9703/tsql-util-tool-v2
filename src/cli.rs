//! Thin Clap CLI for the offline and live commands.
//!
//! This module only parses arguments and dispatches to
//! [`crate::usecases::offline`] / [`crate::usecases::live`]; no business
//! logic lives here.
//!
//! Intentional differences vs the Python CLI
//! (`C:\repos\tsql-util-tool-source\src\tsql_util\cli.py`):
//!
//! 1. The Python source repository was not available on this machine, so
//!    help wording and the `generate`/`init-template` success messages are
//!    reconstructed from the task spec rather than copied verbatim. The
//!    strings the spec fixes are reproduced exactly:
//!    `parsed N objects to <output>`, `wrote migration (<source> ->
//!    <target>) to <output>` and the three `version-check` lines.
//! 2. `--pretty-body` / `--no-pretty-body` are accepted for compatibility
//!    but IGNORED: canonical TOML descriptions always store raw SQL
//!    bodies; formatted SQL is a separate export.
//! 3. `version-check` prints `unknown` when a side's `meta.toml` is missing
//!    or unreadable (the Python text for that case could not be verified
//!    without the source).
//! 4. `init-template` refuses to overwrite existing files; the Python
//!    `generate/init_template.py` file list could not be copied, so a
//!    minimal example set exercising all context keys and filters is
//!    scaffolded instead.
//! 5. Exit codes: 0 success, 1 runtime error (printed as `error: ...` on
//!    stderr), 2 usage error (Clap's default, matching argparse).
//! 6. `backup`/`restore` (live commands) take no credentials on the
//!    command line: the connection comes from the `DATABASE_CONNECTION`
//!    environment variable (optionally via `.env`, loaded with
//!    `dotenvy`), and no error path echoes the connection string or
//!    password. The Tokio runtime is built inside this module (only for
//!    the live commands) so `main` stays synchronous.
//! 7. The Rust backup stack aborts on the first failing object, so
//!    `backup` reports `(0 failed)` on success and exits non-zero on any
//!    object failure; see `usecases::live` for the remaining
//!    intentional differences vs the Python `backup`/`restore`.

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::error::ToolError;
use crate::restore::RestoreOptions;
use crate::table_filter;
use crate::usecases::migrate::{
    ConvertCsvArgs, DatasyncArgs, DownArgs, HistoryArgs, InitArgs, LoadArgs, NewArgs, NewOutcome,
    SnapshotArgs, SnapshotSlot, StatusArgs, UpArgs,
};
use crate::usecases::parallel::{default_jobs, jobs_value_parser};
use crate::usecases::{live, migrate, offline};

/// Offline T-SQL description, diff and generation tooling.
#[derive(Parser)]
#[command(name = "tsql-util", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse a directory of DDL .sql files into TOML descriptions.
    Parse {
        /// Directory containing the DDL .sql files to parse.
        ddl_dir: PathBuf,

        /// Description directory to write.
        #[arg(short, long)]
        output: PathBuf,

        /// Database name recorded with the description.
        #[arg(long)]
        db_name: String,

        /// Optional path to also write a Prisma schema to.
        #[arg(long)]
        prisma: Option<PathBuf>,

        /// Accepted for compatibility but ignored: canonical TOML
        /// descriptions always keep raw SQL bodies.
        #[arg(long = "pretty-body")]
        pretty_body: bool,

        /// Accepted for compatibility but ignored: canonical TOML
        /// descriptions always keep raw SQL bodies.
        #[arg(long = "no-pretty-body")]
        no_pretty_body: bool,
    },

    /// Compute the migration SQL from SOURCE to TARGET descriptions.
    Diff {
        /// Source (before) description directory.
        source: PathBuf,

        /// Target (after) description directory.
        target: PathBuf,

        /// File to write the migration SQL to.
        #[arg(short, long)]
        output: PathBuf,

        /// Fail on any unreadable object file instead of skipping it with
        /// a warning on stderr.
        #[arg(long)]
        strict: bool,
    },

    /// Render a template directory against a description directory.
    Generate {
        /// Description directory (as produced by `parse`).
        desc_dir: PathBuf,

        /// Template directory containing .j2 files.
        #[arg(long)]
        template: PathBuf,

        /// Directory to write the rendered files to.
        #[arg(short, long)]
        output: PathBuf,
    },

    /// Scaffold a minimal example template directory.
    InitTemplate {
        /// Directory to write the example templates to.
        #[arg(short, long)]
        output: PathBuf,
    },

    /// Check the description schema versions of SOURCE and TARGET.
    VersionCheck {
        /// Source description directory.
        source: PathBuf,

        /// Target description directory.
        target: PathBuf,
    },

    /// Back up a live SQL Server database into a description tree plus
    /// complete, validated Parquet snapshots.
    Backup {
        /// Directory to write the backup into (created if missing).
        #[arg(short, long)]
        output: PathBuf,

        /// Database to back up; overrides the connection string's
        /// database. Credentials come from DATABASE_CONNECTION only.
        #[arg(long)]
        db_name: Option<String>,

        /// Dump only tables whose `schema.name` or bare name starts with
        /// this prefix: a case-insensitive literal, or a searched regex
        /// with the `re:` prefix (re:^dbo\.Log). The selection also
        /// scopes the schema export — descriptions, SQL sidecars, data
        /// files and the manifest cover only the selected objects.
        /// Cannot be combined with --include-object.
        #[arg(long)]
        table_prefix: Option<String>,

        /// Back up only the objects matching these patterns: a
        /// case-insensitive glob with `*` wildcards (dbo.Log*, *Report)
        /// or, with the `re:` prefix, a regex (re:^dbo\.(Log|Audit)),
        /// tested on the bare name and schema.name of every object kind
        /// (tables, views, procedures, functions, types, indexes,
        /// synonyms). Repeatable or comma-separated (commas inside (),
        /// [] or {} do not split). An explicit selection is recorded as
        /// [coverage] in meta.toml; a selection matching nothing aborts
        /// with an error. Cannot be combined with --table-prefix.
        #[arg(long = "include-object", value_name = "PATTERN")]
        include_object: Vec<String>,

        /// Skip the data of tables matching this case-insensitive pattern
        /// (tested on `schema.name` and the bare name): a glob with `*`
        /// wildcards (`dbo.Log*`, `*_bk_*`) or, with the `re:` prefix, a
        /// regex (`re:^dbo\.(Log|Audit)`). Repeatable or comma-separated
        /// (commas inside (), [] or {} do not split); descriptions still
        /// cover every table.
        #[arg(long = "exclude-table")]
        exclude_tables: Vec<String>,

        /// Description-only backup: write the TOML tree but no data files
        /// and no manifest.toml.
        #[arg(long)]
        skip_data: bool,

        /// Also export formatted .sql sidecars under <output>/sql/.
        #[arg(long)]
        emit_sql: bool,

        /// Parallel workers, 1 to max(1, 75% of this machine's logical
        /// cores); default 4 capped by that max. For backup this is
        /// also the number of database connections opened.
        #[arg(short = 'j', long, value_parser = jobs_value_parser, default_value_t = default_jobs())]
        jobs: usize,

        /// After a successful backup, pack the output directory into a
        /// verified <output>.7z archive and remove the directory.
        #[arg(long)]
        archive: bool,

        /// Maximum rows per data file. A larger table is written as
        /// ordered chunk files (`data/<schema>.<table>.part00001.parquet`,
        /// ...), each validated on its own, so a table of billions of rows
        /// never becomes one giant file. 0 = one file per table.
        #[arg(long, default_value_t = crate::data::DEFAULT_CHUNK_ROWS)]
        chunk_rows: u64,

        /// Split a table larger than --chunk-rows into contiguous
        /// clustered-key ranges (read from index statistics, no table
        /// scan), each dumped as its own job so one huge table no longer
        /// occupies a single worker. Opt-in: the ranges are read at
        /// different moments, so a split table is not one point in time.
        #[arg(long)]
        split_tables: bool,

        /// Back up from a SQL Server database snapshot: requires the
        /// CREATE DATABASE permission (the snapshot is created and
        /// dropped by the run); every table and every range is read from
        /// that one point in time.
        #[arg(long)]
        db_snapshot: bool,

        /// Only plan: read the catalog, estimate every selected table and
        /// print how it would be chunked (rows, files per table); nothing
        /// is written.
        #[arg(long)]
        plan_only: bool,
    },

    /// Recreate the objects of a description directory in the live
    /// database, in dependency order; the source may also be a `.7z`
    /// backup archive (extracted to a temp dir).
    Restore {
        /// Description directory (as produced by `backup` or `parse`) or
        /// a `.7z` backup archive.
        desc_dir: PathBuf,

        /// Abort at the first failing object instead of collecting
        /// failures.
        #[arg(long)]
        strict: bool,

        /// Skip loading table data from the backup's Parquet snapshots.
        #[arg(long)]
        skip_data: bool,

        /// Do not load the data of tables matching this pattern (glob
        /// with `*`, or `re:<regex>`; see `backup --exclude-table`). The
        /// tables are still created. Repeatable or comma-separated.
        #[arg(long = "exclude-table")]
        exclude_tables: Vec<String>,

        /// Parallel workers, 1 to max(1, 75% of this machine's logical
        /// cores); default 4 capped by that max. For restore this is
        /// also the number of database connections opened.
        #[arg(short = 'j', long, value_parser = jobs_value_parser, default_value_t = default_jobs())]
        jobs: usize,
    },

    /// Author and apply auditable migrations (see `migrate --help`).
    Migrate {
        #[command(subcommand)]
        command: MigrateCommand,
    },

    /// Plan a keyed data change between two snapshots into a migration
    /// bundle (SQL + `.data/` sidecars; no MERGE).
    Datasync {
        /// Source (before) snapshot directory (`manifest.toml` + data).
        source: PathBuf,

        /// Target (after) snapshot directory (`manifest.toml` + data).
        target: PathBuf,

        /// Directory to write the migration bundle(s) into.
        #[arg(short, long)]
        output: PathBuf,

        /// Migration project dir holding migrate.toml (default: the
        /// current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Plan only tables whose qualified or bare name starts with
        /// this prefix.
        #[arg(long)]
        table_prefix: Option<String>,

        /// Do not plan tables matching this pattern (glob with `*`, or
        /// `re:<regex>`; see `backup --exclude-table`). Repeatable or
        /// comma-separated.
        #[arg(long = "exclude-table")]
        exclude_tables: Vec<String>,

        /// Parallel workers, 1 to max(1, 75% of this machine's logical
        /// cores); default 4 capped by that max.
        #[arg(short = 'j', long, value_parser = jobs_value_parser, default_value_t = default_jobs())]
        jobs: usize,
    },

    /// Convert a legacy complete CSV snapshot into validated Parquet.
    ConvertCsv {
        /// Legacy complete CSV snapshot file.
        source_csv: PathBuf,

        /// TOML description of the table.
        #[arg(long)]
        table: PathBuf,

        /// Snapshot directory to write the Parquet and manifest into.
        #[arg(short, long)]
        dest: PathBuf,

        /// Confirm the source CSV is a COMPLETE snapshot; without it
        /// nothing is written.
        #[arg(long)]
        confirm_complete: bool,
    },

    /// Interactive terminal UI for the offline (and, in later tasks, the
    /// live and migration) commands.
    Tui {
        /// Project directory the TUI resolves relative input paths
        /// against (default: the current directory).
        #[arg(long)]
        project: Option<PathBuf>,
    },
}

/// Subcommands of `migrate`.
#[derive(Subcommand)]
enum MigrateCommand {
    /// Create migrate.toml, migrations/ and .gitignore in a new project.
    Init {
        /// Project directory (default: the current directory).
        project: Option<PathBuf>,

        /// Overwrite an existing migrate.toml.
        #[arg(long)]
        force: bool,
    },

    /// Author a new schema migration file.
    New {
        /// Migration name (slugified into the file name).
        name: String,

        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Source (before) description dir; requires --from-target;
        /// wins over the [snapshots] pair in migrate.toml.
        #[arg(long)]
        from_source: Option<PathBuf>,

        /// Target (after) description dir; requires --from-source;
        /// wins over the [snapshots] pair in migrate.toml.
        #[arg(long)]
        from_target: Option<PathBuf>,

        /// Author identity; defaults to migrate.toml default_author.
        #[arg(long)]
        author: Option<String>,

        /// Write an empty scaffold: ignores the [snapshots] pair and
        /// cannot be combined with --from-source/--from-target.
        #[arg(long)]
        blank: bool,
    },

    /// Apply every pending migration in version order.
    Up {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Keep applying after a failed migration (the exit code still
        /// reports the failures at the end).
        #[arg(long)]
        continue_on_error: bool,
    },

    /// Roll back the last N applied migrations.
    #[command(alias = "down")]
    Rollback {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Number of migrations to roll back (newest first).
        #[arg(long, default_value_t = 1)]
        steps: u32,
    },

    /// List applied/pending/drifted/missing migrations.
    Status {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Exit non-zero when anything is pending, drifted or missing.
        #[arg(long)]
        exit_code: bool,

        /// Print nothing; only the exit code reflects the state.
        #[arg(short, long)]
        quiet: bool,
    },

    /// Baseline a database's schema without stamping data bundles.
    Load {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Schema-only SQL script to execute first (e.g. a `diff`
        /// output).
        #[arg(long)]
        schema: Option<PathBuf>,
    },

    /// List the append-only migration history and failed-run diagnostics.
    History {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,
    },

    /// Capture a database profile's selected schema into a snapshot
    /// slot (schema only: no data, no manifest).
    Snapshot {
        /// Migration project dir (default: the current directory).
        #[arg(short = 'C', long)]
        project: Option<PathBuf>,

        /// Database profile to capture from (`[database.source|target]`).
        #[arg(long)]
        from: SnapshotSlot,

        /// Snapshot slot to write into (`[snapshots].source|target`).
        #[arg(long = "as")]
        into: SnapshotSlot,
    },
}

/// Parse process arguments, run the requested command and return the exit
/// code (0 success, 1 runtime error).
pub fn run() -> i32 {
    let cli = Cli::parse();
    let result = dispatch(cli.command);
    // Buffered stdout must reach the terminal before `process::exit`.
    let _ = std::io::stdout().flush();
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

fn dispatch(command: Command) -> Result<(), ToolError> {
    // Progress bars for CLI long tasks. The TUI owns its own screen and
    // must not get terminal-control noise on stderr.
    if !matches!(command, Command::Tui { .. }) {
        crate::progress::enable();
    }
    match command {
        Command::Parse {
            ddl_dir,
            output,
            db_name,
            prisma,
            // Accepted for compatibility only; canonical TOML always keeps
            // raw SQL bodies.
            pretty_body: _,
            no_pretty_body: _,
        } => {
            offline::parse_to_dir(&ddl_dir, &output, &db_name)?;
            if let Some(prisma_path) = prisma {
                offline::prisma_from_dir(&output, &prisma_path)?;
            }
            Ok(())
        }
        Command::Diff {
            source,
            target,
            output,
            strict,
        } => {
            // Strict failures return Err before anything is written, so no
            // partial output file can appear.
            let sql = offline::diff_to_sql(&source, &target, strict)?;
            fs::write(&output, sql)?;
            println!(
                "wrote migration ({} -> {}) to {}",
                source.display(),
                target.display(),
                output.display()
            );
            Ok(())
        }
        Command::Generate {
            desc_dir,
            template,
            output,
        } => {
            let written = offline::generate_from_dirs(&desc_dir, &template, &output)?;
            println!("generated {written} files to {}", output.display());
            Ok(())
        }
        Command::InitTemplate { output } => {
            offline::init_template(&output)?;
            println!("initialized example template in {}", output.display());
            Ok(())
        }
        Command::VersionCheck { source, target } => offline::version_check(&source, &target),
        Command::Backup {
            output,
            db_name,
            table_prefix,
            include_object,
            exclude_tables,
            skip_data,
            emit_sql,
            jobs,
            archive,
            chunk_rows,
            split_tables,
            db_snapshot,
            plan_only,
        } => {
            let args = live::BackupArgs {
                output,
                db_name,
                table_prefix,
                include_objects: table_filter::split_all(&include_object),
                exclude_tables: table_filter::split_all(&exclude_tables),
                skip_data,
                emit_sql,
                jobs,
                archive,
                chunk_rows,
                split_tables,
                db_snapshot,
            };
            if plan_only {
                return tokio_runtime()?.block_on(live::run_backup_plan(args));
            }
            tokio_runtime()?.block_on(live::run_backup(args))?;
            Ok(())
        }
        Command::Restore {
            desc_dir,
            strict,
            skip_data,
            exclude_tables,
            jobs,
        } => {
            let report = tokio_runtime()?.block_on(live::run_restore(
                &desc_dir,
                jobs,
                &RestoreOptions {
                    strict,
                    load_data: !skip_data,
                    exclude_tables: table_filter::split_all(&exclude_tables),
                },
            ))?;
            if report.failed.is_empty() {
                Ok(())
            } else {
                // Non-strict collected failures: the printed report lists
                // them; the exit code must still report the failure.
                Err(ToolError::Db(format!(
                    "{} object(s) failed to restore",
                    report.failed.len()
                )))
            }
        }
        Command::Migrate { command } => match command {
            MigrateCommand::Init { project, force } => migrate::run_init(InitArgs {
                project: cwd_dir(project)?,
                force,
            }),
            MigrateCommand::New {
                name,
                project,
                from_source,
                from_target,
                author,
                blank,
            } => {
                let outcome = migrate::run_new(NewArgs {
                    project: cwd_dir(project)?,
                    name,
                    from_source,
                    from_target,
                    author,
                    blank,
                })?;
                print_new_outcome(&outcome);
                Ok(())
            }
            MigrateCommand::Up {
                project,
                continue_on_error,
            } => {
                tokio_runtime()?.block_on(migrate::run_up(UpArgs {
                    project: cwd_dir(project)?,
                    continue_on_error,
                }))?;
                Ok(())
            }
            MigrateCommand::Rollback { project, steps } => {
                tokio_runtime()?.block_on(migrate::run_down(DownArgs {
                    project: cwd_dir(project)?,
                    steps,
                }))?;
                Ok(())
            }
            MigrateCommand::Status {
                project,
                exit_code,
                quiet,
            } => {
                tokio_runtime()?.block_on(migrate::run_status(StatusArgs {
                    project: cwd_dir(project)?,
                    exit_code,
                    quiet,
                }))?;
                Ok(())
            }
            MigrateCommand::Load { project, schema } => {
                tokio_runtime()?.block_on(migrate::run_load(LoadArgs {
                    project: cwd_dir(project)?,
                    schema,
                }))?;
                Ok(())
            }
            MigrateCommand::History { project } => {
                tokio_runtime()?.block_on(migrate::run_history(HistoryArgs {
                    project: cwd_dir(project)?,
                }))?;
                Ok(())
            }
            MigrateCommand::Snapshot {
                project,
                from,
                into,
            } => {
                let dest = tokio_runtime()?.block_on(migrate::run_snapshot(SnapshotArgs {
                    project: cwd_dir(project)?,
                    from,
                    into,
                }))?;
                println!("snapshot written to {}", dest.display());
                Ok(())
            }
        },
        Command::Datasync {
            source,
            target,
            output,
            project,
            table_prefix,
            exclude_tables,
            jobs,
        } => migrate::run_datasync(DatasyncArgs {
            source,
            target,
            output,
            project: cwd_dir(project)?,
            table_prefix,
            exclude_tables: table_filter::split_all(&exclude_tables),
            jobs,
        }),
        Command::ConvertCsv {
            source_csv,
            table,
            dest,
            confirm_complete,
        } => migrate::run_convert_csv(ConvertCsvArgs {
            source_csv,
            table,
            dest,
            confirm_complete,
        }),
        Command::Tui { project } => {
            // The TUI is a library call (never a subprocess); the runtime
            // is only needed for run_tui's async signature.
            let dir = match project {
                Some(dir) => dir,
                None => std::env::current_dir()?,
            };
            tokio_runtime()?.block_on(crate::tui::run_tui(&dir))?;
            Ok(())
        }
    }
}

/// Resolve an optional `-C PROJECT` argument, defaulting to the current
/// directory.
fn cwd_dir(project: Option<PathBuf>) -> Result<PathBuf, ToolError> {
    match project {
        Some(dir) => Ok(dir),
        None => std::env::current_dir()
            .map_err(|e| ToolError::Other(format!("cannot resolve the current directory: {e}"))),
    }
}

/// One stdout line per `migrate new` outcome, each naming its artifact
/// paths; the exit code stays zero for every `Ok` outcome.
fn print_new_outcome(outcome: &NewOutcome) {
    match outcome {
        NewOutcome::Published {
            sql,
            report,
            record,
        } => {
            println!(
                "published {} (report {}, generation log {})",
                sql.display(),
                report.display(),
                record.display()
            );
        }
        NewOutcome::Draft {
            draft,
            report,
            record,
            failures,
        } => {
            println!(
                "draft {} with {failures} unresolved manual step(s) (report {}, generation log {})",
                draft.display(),
                report.display(),
                record.display()
            );
        }
        NewOutcome::NoChanges { report, record } => {
            println!(
                "no schema changes (report {}, generation log {})",
                report.display(),
                record.display()
            );
        }
        NewOutcome::Blank { sql } => {
            println!("created blank scaffold {}", sql.display());
        }
    }
}

/// Build the Tokio runtime for the live commands.
///
/// `main` stays synchronous, so the runtime is constructed here — inside
/// `cli::run`, as the task spec allows — and only when a live command
/// actually runs.
fn tokio_runtime() -> Result<tokio::runtime::Runtime, ToolError> {
    tokio::runtime::Runtime::new()
        .map_err(|e| ToolError::Other(format!("cannot start the tokio runtime: {e}")))
}
