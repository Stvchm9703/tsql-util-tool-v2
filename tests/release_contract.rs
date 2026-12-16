//! Release contract: the CLI must expose every command of the sanitized
//! source inventory (`tests/fixtures/cli-inventory.txt`).
//!
//! One loop test runs `--help` for each inventory line. A line is either a
//! top-level command (`tsql-util parse --help`) or a `migrate` subcommand
//! (`tsql-util migrate up --help`); if neither spelling prints help, the
//! compatibility contract is broken.

use std::process::Command;

/// Run the CLI with `args` and return stdout when help is printed
/// successfully (exit code 0, non-empty output).
fn help(args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_tsql-util-tool-v2"))
        .args(args)
        .output()
        .map_err(|e| format!("failed to run the CLI binary: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("help invocation failed: {stderr}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Err("help printed nothing".to_string());
    }
    Ok(stdout.into_owned())
}

/// Every inventory line must resolve to an existing CLI command: help
/// succeeds either as a top-level command or as a `migrate` subcommand.
/// A missing command fails the release contract.
#[test]
fn command_inventory_matches_contract() {
    let inventory = include_str!("fixtures/cli-inventory.txt");
    for line in inventory.lines().map(str::trim).filter(|l| !l.is_empty()) {
        // Top-level spelling first; `migrate` subcommands fall through to
        // the second attempt (`down` is an alias of `rollback`).
        if help(&[line, "--help"]).is_err() && help(&["migrate", line, "--help"]).is_err() {
            panic!(
                "inventory command `{line}` does not exist: neither \
                 `{line} --help` nor `migrate {line} --help` printed help"
            );
        }
    }
}
