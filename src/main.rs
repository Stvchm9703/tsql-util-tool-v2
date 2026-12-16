//! Binary entry point: delegates to the CLI and exits with its code.

fn main() {
    std::process::exit(tsql_util_tool_v2::cli::run());
}
