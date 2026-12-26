//! Pure target-version planner: turns migration files, tracker rows and
//! a target ("apply through V", "revert to V", "revert all") into an
//! ordered [`VersionPlan`] or the complete list of reasons the target is
//! unsafe ([`PlanBlock`]).
//!
//! The planner is deliberately pure: it sees only already-parsed
//! [`MigrationBundle`]s and already-read [`AppliedMigration`] rows — no
//! filesystem access, no database, no clock. Lifecycle state (applied /
//! drifted / missing, including the legacy `legacy-up` checksum rule)
//! is derived by reusing [`compute_status`], so the planner can never
//! disagree with the rest of the tool about drift. Shared by the CLI
//! use case (T7-P3C) and the TUI (T7-P7B).
//!
//! Versions are compared as the `YYYYMMDD_HHMMSS` strings from file
//! names and tracker rows; both share the same fixed-width format, so
//! lexical order equals chronological order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::MigrationBundle;
use super::file::parse_migration_filename;
use super::repository::{AppliedMigration, MigrationState, compute_status};

/// Where a migration run is headed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionTarget {
    /// Apply every pending migration up to and including the version.
    Through(String),
    /// Revert every applied migration newer than the version; the
    /// version itself stays applied.
    RevertTo(String),
    /// Revert every applied migration (revert all).
    Baseline,
}

/// Which way the plan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDirection {
    /// Applying pending migrations, ascending.
    Up,
    /// Reverting applied migrations, descending.
    Down,
}

/// One migration to execute, fully identified for review before any
/// SQL runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStep {
    /// UTC timestamp version `YYYYMMDD_HHMMSS`.
    pub version: String,
    /// File slug from the migration file name.
    pub name: String,
    /// Bundle checksum (`bundle-sha256` or legacy up-section digest).
    pub checksum: String,
    /// Absolute path of the `.sql` file to execute.
    pub sql_path: PathBuf,
}

/// An ordered, reviewable migration plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionPlan {
    /// The target the plan was built for.
    pub target: VersionTarget,
    /// Execution direction implied by the target.
    pub direction: PlanDirection,
    /// Steps in strict execution order (ascending for `Up`,
    /// descending for `Down`).
    pub steps: Vec<PlannedStep>,
    /// Tracker versions the plan was built on, ascending.
    pub applied_before: Vec<String>,
}

/// One reason a target version is unsafe to run. All reasons are
/// collected, never just the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanBlock {
    /// The target version exists neither as a file nor as a tracker
    /// row.
    UnknownTarget(String),
    /// A tracker row in the plan's path has no migration file on disk.
    MissingFile(String),
    /// A tracker row in the plan's path records a checksum that
    /// matches no known digest of the file (legacy-up included).
    Drifted(String),
    /// The tracker contains more than one row for the version.
    DuplicateTrackerRow(String),
    /// An up-plan would apply a pending migration older than one
    /// already recorded as applied.
    PendingBeforeApplied {
        /// The pending version that would run out of order.
        pending: String,
        /// The first applied version that got ahead of it.
        applied: String,
    },
    /// A down-plan would revert a bundle whose rollback class is
    /// `irreversible`.
    Irreversible(String),
    /// A revert-to target that is not recorded as applied.
    TargetNotApplied(String),
}

/// Version of a bundle, from its validated file name.
fn bundle_version(bundle: &MigrationBundle) -> Option<String> {
    bundle
        .sql_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_migration_filename)
        .map(|(version, _)| version)
}

/// Slug of a bundle, from its validated file name.
fn bundle_slug(bundle: &MigrationBundle) -> Option<String> {
    bundle
        .sql_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_migration_filename)
        .map(|(_, slug)| slug)
}

/// The step a plan would run for one bundle.
fn step_from(version: &str, bundle: &MigrationBundle) -> PlannedStep {
    PlannedStep {
        version: version.to_string(),
        name: bundle_slug(bundle).unwrap_or_default(),
        checksum: bundle.checksum.clone(),
        sql_path: bundle.sql_path.clone(),
    }
}

/// Collect the blocks of a down path: tracker rows that cannot be
/// rolled back safely. `path` is ascending; block order follows it.
fn down_path_blocks(
    path: &[String],
    states: &BTreeMap<String, MigrationState>,
    bundles: &BTreeMap<String, &MigrationBundle>,
    blocks: &mut Vec<PlanBlock>,
) {
    for version in path {
        match states.get(version) {
            Some(MigrationState::Missing) => {
                blocks.push(PlanBlock::MissingFile(version.clone()));
            }
            Some(MigrationState::Drifted) => {
                blocks.push(PlanBlock::Drifted(version.clone()));
            }
            _ => {}
        }
        if let Some(bundle) = bundles.get(version) {
            if bundle.rollback == super::RollbackKind::Irreversible {
                blocks.push(PlanBlock::Irreversible(version.clone()));
            }
        }
    }
}

/// Steps of a down path in execution order (newest first).
fn down_steps(path: &[String], bundles: &BTreeMap<String, &MigrationBundle>) -> Vec<PlannedStep> {
    let mut steps = Vec::new();
    for version in path.iter().rev() {
        if let Some(bundle) = bundles.get(version) {
            steps.push(step_from(version, bundle));
        }
    }
    steps
}

/// Plan the migration steps needed to reach `target`, or every reason
/// the target is unsafe.
///
/// - `Through(V)`: the pending files at or below `V`, ascending,
///   `V` inclusive when pending; an already-applied `V` yields an empty
///   plan. Everything at or below `V` must be verifiable: tracker rows
///   without files, drifted rows and pending versions older than an
///   applied one all block.
/// - `RevertTo(V)`: the applied versions above `V`, descending;
///   `V` must be recorded as applied. `Baseline`: every applied
///   version, descending. On the down path, missing files, drift and
///   `irreversible` bundles all block.
/// - Duplicate tracker rows block every target: the plan cannot trust
///   the applied state it was built on.
///
/// Deterministic: blocks are reported with duplicate rows first
/// (ascending), then target problems, then path problems in version
/// order.
pub fn plan_to_version(
    files: &[MigrationBundle],
    applied: &[AppliedMigration],
    target: &VersionTarget,
) -> Result<VersionPlan, Vec<PlanBlock>> {
    // Bundle per version; the version is whatever the file name says.
    let mut bundles: BTreeMap<String, &MigrationBundle> = BTreeMap::new();
    for bundle in files {
        if let Some(version) = bundle_version(bundle) {
            bundles.entry(version).or_insert(bundle);
        }
    }

    // Lifecycle state per version, reusing the tracker comparison
    // rules (including the legacy-up checksum kind).
    let mut states: BTreeMap<String, MigrationState> = BTreeMap::new();
    for status in compute_status(files, applied) {
        states.entry(status.version).or_insert(status.state);
    }

    // Every version the planner knows about: files ∪ tracker rows.
    let mut known: BTreeSet<String> = bundles.keys().cloned().collect();
    for row in applied {
        known.insert(row.version.clone());
    }

    // Tracker rows, ascending; the planner never trusts row order,
    // and each version is considered once (duplicates block above).
    let mut tracker: Vec<String> = applied.iter().map(|row| row.version.clone()).collect();
    tracker.sort();
    tracker.dedup();

    // Global tracker integrity: one row per version.
    let mut blocks: Vec<PlanBlock> = Vec::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in applied {
        *counts.entry(row.version.as_str()).or_insert(0) += 1;
    }
    for (version, count) in &counts {
        if *count > 1 {
            blocks.push(PlanBlock::DuplicateTrackerRow((*version).to_string()));
        }
    }

    let direction = match target {
        VersionTarget::Through(_) => PlanDirection::Up,
        VersionTarget::RevertTo(_) | VersionTarget::Baseline => PlanDirection::Down,
    };

    let mut steps: Vec<PlannedStep> = Vec::new();

    match target {
        VersionTarget::Through(target_version) => {
            if !known.contains(target_version) {
                blocks.push(PlanBlock::UnknownTarget(target_version.clone()));
            }
            // Everything at or below the target is in the plan's path:
            // the steps are the pending files, and every applied
            // record in the range must still be verifiable.
            for (path_version, state) in &states {
                if path_version > target_version {
                    continue;
                }
                match state {
                    MigrationState::Pending => {
                        if let Some(bundle) = bundles.get(path_version) {
                            steps.push(step_from(path_version, bundle));
                        }
                    }
                    MigrationState::Missing => {
                        blocks.push(PlanBlock::MissingFile(path_version.clone()));
                    }
                    MigrationState::Drifted => {
                        blocks.push(PlanBlock::Drifted(path_version.clone()));
                    }
                    MigrationState::Applied => {}
                }
            }
            // A pending migration older than an applied one would run
            // out of order; report each with the first applied version
            // that got ahead of it.
            for (path_version, state) in &states {
                if path_version > target_version || *state != MigrationState::Pending {
                    continue;
                }
                if let Some(ahead) = tracker
                    .iter()
                    .find(|row| row.as_str() > path_version.as_str())
                {
                    blocks.push(PlanBlock::PendingBeforeApplied {
                        pending: path_version.clone(),
                        applied: ahead.clone(),
                    });
                }
            }
        }
        VersionTarget::RevertTo(target_version) => {
            if !known.contains(target_version) {
                blocks.push(PlanBlock::UnknownTarget(target_version.clone()));
            } else if !tracker.contains(target_version) {
                blocks.push(PlanBlock::TargetNotApplied(target_version.clone()));
            }
            let path: Vec<String> = tracker
                .iter()
                .filter(|version| version > &target_version)
                .cloned()
                .collect();
            down_path_blocks(&path, &states, &bundles, &mut blocks);
            steps = down_steps(&path, &bundles);
        }
        VersionTarget::Baseline => {
            down_path_blocks(&tracker, &states, &bundles, &mut blocks);
            steps = down_steps(&tracker, &bundles);
        }
    }

    if blocks.is_empty() {
        Ok(VersionPlan {
            target: target.clone(),
            direction,
            steps,
            applied_before: tracker,
        })
    } else {
        Err(blocks)
    }
}
