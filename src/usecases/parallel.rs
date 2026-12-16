//! Shared worker-limit rule for the parallel data-transfer commands.
//!
//! One rule, three consumers: `backup`, `restore` and `datasync` all take
//! `-j/--jobs N`. The allowed range is `1..=max_jobs()` where
//! `max_jobs() = max(1, floor(logical_cores * 3 / 4))` — e.g. 12 logical
//! cores allow up to 9 workers, a single-core machine allows exactly 1.
//! The default is `min(4, max_jobs())`.
//!
//! The limit is enforced in two places: the CLI rejects out-of-range
//! values at parse time through [`jobs_value_parser`] (a clap usage
//! error, exit code 2) carrying the range message
//! `--jobs must be between 1 and {max} (75% of {cores} logical cores`;
//! [`validate_jobs`] re-checks the same range for callers that receive a
//! worker count through other channels (the TUI, library use).
//!
//! For `backup` and `restore` the worker count is also the number of
//! database sessions the command opens (see
//! [`crate::usecases::live`]); this module only computes and validates
//! the number, never opens anything.

use crate::error::ToolError;

/// Number of logical cores available to the process (fallback 1).
pub fn logical_cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Pure bounds math: the worker limit for a given logical-core count,
/// `max(1, cores * 3 / 4)` (integer floor).
pub fn max_jobs_for(cores: usize) -> usize {
    (cores * 3 / 4).max(1)
}

/// Maximum number of parallel workers on this machine.
pub fn max_jobs() -> usize {
    max_jobs_for(logical_cores())
}

/// Default worker count: 4, capped by [`max_jobs`] and never below 1.
pub fn default_jobs() -> usize {
    4.min(max_jobs())
}

/// Validate a worker count against the machine limit (`1..=max_jobs()`).
///
/// The rejection message is the same range message the CLI prints, so
/// every path names the identical limit.
pub fn validate_jobs(n: usize) -> Result<usize, ToolError> {
    if n == 0 || n > max_jobs() {
        Err(ToolError::Validation(jobs_range_message()))
    } else {
        Ok(n)
    }
}

/// The human-facing range message shared by [`validate_jobs`] and
/// [`jobs_value_parser`].
fn jobs_range_message() -> String {
    let cores = logical_cores();
    format!(
        "--jobs must be between 1 and {} (75% of {cores} logical cores)",
        max_jobs_for(cores)
    )
}

/// Clap `value_parser` for the `-j/--jobs` argument: an integer in
/// `1..=max_jobs()`. Anything else — non-numeric, 0, or above the
/// machine limit — is a usage error (exit code 2) carrying the range
/// message, so out-of-range values never reach the command logic.
pub fn jobs_value_parser(value: &str) -> Result<usize, String> {
    let n: usize = value.parse().map_err(|_| jobs_range_message())?;
    if n == 0 || n > max_jobs() {
        Err(jobs_range_message())
    } else {
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_jobs_bounds() {
        // floor(cores * 0.75), clamped to at least 1.
        assert_eq!(max_jobs_for(1), 1);
        assert_eq!(max_jobs_for(2), 1);
        assert_eq!(max_jobs_for(4), 3);
        assert_eq!(max_jobs_for(12), 9);
        assert_eq!(max_jobs_for(64), 48);
    }

    #[test]
    fn validate_jobs_rejects_out_of_range() {
        let max = max_jobs();
        assert!(matches!(validate_jobs(0), Err(ToolError::Validation(_))));
        assert!(validate_jobs(max + 1).is_err());
        assert_eq!(validate_jobs(1).unwrap(), 1);
        assert_eq!(validate_jobs(max).unwrap(), max);
        // The rejection names the machine's own range.
        let msg = validate_jobs(0).unwrap_err().to_string();
        let expected = jobs_range_message();
        assert!(msg.contains(&expected), "message was: {msg}");
    }

    #[test]
    fn value_parser_matches_the_same_range() {
        assert_eq!(jobs_value_parser("1").unwrap(), 1);
        assert!(jobs_value_parser("0").is_err());
        assert!(jobs_value_parser("-1").is_err());
        assert!(jobs_value_parser("not-a-number").is_err());
        let max = max_jobs();
        assert_eq!(jobs_value_parser(&max.to_string()).unwrap(), max);
        assert!(jobs_value_parser(&(max + 1).to_string()).is_err());
        // Every rejection carries the range message.
        assert_eq!(jobs_value_parser("0").unwrap_err(), jobs_range_message());
    }

    #[test]
    fn default_jobs_stays_within_one_to_four() {
        let d = default_jobs();
        assert!((1..=4).contains(&d));
        assert!(d <= max_jobs());
    }
}
