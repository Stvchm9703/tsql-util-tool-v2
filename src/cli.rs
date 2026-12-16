//! Thin Clap CLI for the offline commands.
//!
//! This module only parses arguments and dispatches to
//! [`crate::usecases::offline`]; no business logic lives here.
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

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::error::ToolError;
use crate::usecases::offline;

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
    }
}
