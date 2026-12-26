//! T7-P2C contract tests for the pure target-version planner. All
//! fixtures are synthetic in-memory bundles and tracker rows; the
//! planner performs no I/O, so no files are ever written.

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use tsql_util_tool_v2::migration::plan::{
    PlanBlock, PlanDirection, PlannedStep, VersionTarget, plan_to_version,
};
use tsql_util_tool_v2::migration::{AppliedMigration, MigrationBundle, RollbackKind};

const V0: &str = "20231231_120000";
const V1: &str = "20240101_120000";
const V2: &str = "20240102_120000";
const V3: &str = "20240103_120000";
const V4: &str = "20240104_120000";
const V5: &str = "20240105_120000";
const V6: &str = "20240106_120000";

fn bundle(version: &str, slug: &str, checksum: &str, rollback: RollbackKind) -> MigrationBundle {
    MigrationBundle {
        sql_path: PathBuf::from(format!("migrations/{version}_{slug}.sql")),
        up_sql: format!("-- migrate:up\nUPDATE dbo.{slug} SET done = 1;\n"),
        down_sql: Some(format!(
            "-- migrate:down\nUPDATE dbo.{slug} SET done = 0;\n"
        )),
        rollback,
        checksum: checksum.to_string(),
        sidecars: Vec::new(),
    }
}

fn row(version: &str, checksum: &str) -> AppliedMigration {
    AppliedMigration {
        version: version.to_string(),
        name: format!("row-{version}"),
        applied_at: "2026-12-25T00:00:00Z".to_string(),
        checksum: checksum.to_string(),
        checksum_kind: "bundle-sha256".to_string(),
    }
}

/// The step the planner must produce for a synthetic bundle.
fn expected_step(version: &str, slug: &str, checksum: &str) -> PlannedStep {
    PlannedStep {
        version: version.to_string(),
        name: slug.to_string(),
        checksum: checksum.to_string(),
        sql_path: PathBuf::from(format!("migrations/{version}_{slug}.sql")),
    }
}

#[test]
fn through_selected_applies_pending_ascending_inclusive() {
    let files = vec![
        bundle(V0, "baseline_tables", "c0", RollbackKind::Exact),
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
        bundle(V3, "create_extra", "c3", RollbackKind::Exact),
    ];
    let applied = vec![row(V0, "c0")];

    let plan = plan_to_version(&files, &applied, &VersionTarget::Through(V2.to_string())).unwrap();

    assert_eq!(plan.target, VersionTarget::Through(V2.to_string()));
    assert_eq!(plan.direction, PlanDirection::Up);
    assert_eq!(
        plan.steps,
        vec![
            expected_step(V1, "create_gizmo", "c1"),
            expected_step(V2, "create_wombat", "c2"),
        ]
    );
    assert_eq!(plan.applied_before, vec![V0.to_string()]);
}

#[test]
fn through_already_applied_is_empty_plan() {
    let files = vec![bundle(V1, "create_gizmo", "c1", RollbackKind::Exact)];
    let applied = vec![row(V1, "c1")];

    let plan = plan_to_version(&files, &applied, &VersionTarget::Through(V1.to_string())).unwrap();

    assert_eq!(plan.direction, PlanDirection::Up);
    assert!(plan.steps.is_empty());
    assert_eq!(plan.applied_before, vec![V1.to_string()]);
}

#[test]
fn revert_to_keeps_selected_applied() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
        bundle(V3, "create_extra", "c3", RollbackKind::Exact),
    ];
    let applied = vec![row(V1, "c1"), row(V2, "c2"), row(V3, "c3")];

    let plan = plan_to_version(&files, &applied, &VersionTarget::RevertTo(V1.to_string())).unwrap();

    assert_eq!(plan.direction, PlanDirection::Down);
    assert_eq!(
        plan.steps,
        vec![
            expected_step(V3, "create_extra", "c3"),
            expected_step(V2, "create_wombat", "c2"),
        ]
    );
    assert_eq!(
        plan.applied_before,
        vec![V1.to_string(), V2.to_string(), V3.to_string()]
    );
}

#[test]
fn baseline_reverts_everything_descending() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
        bundle(V3, "create_extra", "c3", RollbackKind::Exact),
    ];
    let applied = vec![row(V1, "c1"), row(V2, "c2"), row(V3, "c3")];

    let plan = plan_to_version(&files, &applied, &VersionTarget::Baseline).unwrap();

    assert_eq!(plan.direction, PlanDirection::Down);
    assert_eq!(
        plan.steps,
        vec![
            expected_step(V3, "create_extra", "c3"),
            expected_step(V2, "create_wombat", "c2"),
            expected_step(V1, "create_gizmo", "c1"),
        ]
    );
    assert_eq!(
        plan.applied_before,
        vec![V1.to_string(), V2.to_string(), V3.to_string()]
    );
}

#[test]
fn revert_to_pending_version_is_blocked() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
    ];
    // V2 exists only as a file: reverting "to" it is meaningless.
    let applied = vec![row(V1, "c1")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::RevertTo(V2.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::TargetNotApplied(V2.to_string())]);
}

#[test]
fn missing_file_in_path_blocks() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
    ];
    // V3 is recorded as applied but its file is gone.
    let applied = vec![row(V1, "c1"), row(V2, "c2"), row(V3, "c3")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::RevertTo(V1.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::MissingFile(V3.to_string())]);
}

#[test]
fn drift_in_path_blocks() {
    // Both rows are drifted, but only V2 is inside the revert path;
    // drift on the kept version V1 must not block.
    let files = vec![
        bundle(V1, "create_gizmo", "c1-real", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2-real", RollbackKind::Exact),
    ];
    let applied = vec![row(V1, "c1-wrong"), row(V2, "c2-wrong")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::RevertTo(V1.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::Drifted(V2.to_string())]);
}

#[test]
fn duplicate_tracker_rows_block() {
    let files = vec![bundle(V1, "create_gizmo", "c1", RollbackKind::Exact)];
    let applied = vec![row(V1, "c1"), row(V1, "c1")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::Through(V1.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::DuplicateTrackerRow(V1.to_string())]);
}

#[test]
fn pending_before_applied_blocks() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
    ];
    // V2 is applied while the older V1 is still pending.
    let applied = vec![row(V2, "c2")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::Through(V1.to_string())).unwrap_err();

    assert_eq!(
        blocks,
        vec![PlanBlock::PendingBeforeApplied {
            pending: V1.to_string(),
            applied: V2.to_string(),
        }]
    );
}

#[test]
fn irreversible_down_in_path_blocks() {
    let files = vec![
        bundle(V1, "create_gizmo", "c1", RollbackKind::Exact),
        bundle(V2, "create_wombat", "c2", RollbackKind::Irreversible),
    ];
    let applied = vec![row(V1, "c1"), row(V2, "c2")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::RevertTo(V1.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::Irreversible(V2.to_string())]);
}

#[test]
fn unknown_target_blocks() {
    let files = vec![bundle(V1, "create_gizmo", "c1", RollbackKind::Exact)];
    let applied = vec![row(V1, "c1")];
    let ghost = "20240999_999999";

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::Through(ghost.to_string())).unwrap_err();
    assert_eq!(blocks, vec![PlanBlock::UnknownTarget(ghost.to_string())]);

    let blocks = plan_to_version(
        &files,
        &applied,
        &VersionTarget::RevertTo(ghost.to_string()),
    )
    .unwrap_err();
    assert_eq!(blocks, vec![PlanBlock::UnknownTarget(ghost.to_string())]);
}

#[test]
fn through_missing_file_in_range_blocks() {
    let files = vec![bundle(V1, "create_gizmo", "c1", RollbackKind::Exact)];
    // The applied baseline V0 has no file: the up-range is not
    // verifiable, so applying through V1 is blocked.
    let applied = vec![row(V0, "c0-orphan")];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::Through(V1.to_string())).unwrap_err();

    assert_eq!(blocks, vec![PlanBlock::MissingFile(V0.to_string())]);
}

#[test]
fn legacy_up_row_is_not_drifted() {
    // A Python-era tracker row (SHA-256 of the trimmed up section,
    // checksum kind `legacy-up`) must count as applied.
    let file = bundle(
        V1,
        "create_gizmo",
        "unused-bundle-checksum",
        RollbackKind::Exact,
    );
    let legacy: String = Sha256::digest(file.up_sql.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut legacy_row = row(V1, &legacy);
    legacy_row.checksum_kind = "legacy-up".to_string();

    let plan = plan_to_version(
        &[file],
        &[legacy_row],
        &VersionTarget::Through(V1.to_string()),
    )
    .unwrap();

    assert!(plan.steps.is_empty());
    assert_eq!(plan.applied_before, vec![V1.to_string()]);
}

#[test]
fn all_blocks_are_reported_together() {
    let files = vec![
        bundle(V2, "create_wombat", "c2", RollbackKind::Exact),
        bundle(V4, "create_extra", "c4", RollbackKind::Irreversible),
        bundle(V6, "create_last", "c6", RollbackKind::Exact),
    ];
    // Deliberately unsorted, with a duplicate V6 row: the planner must
    // not trust row order and must report every problem at once.
    let applied = vec![
        row(V6, "c6-wrong"), // drifted file
        row(V2, "c2"),
        row(V6, "c6-wrong"),  // duplicate of the first row
        row(V5, "c5-orphan"), // applied with no file
        row(V4, "c4"),
    ];

    let blocks =
        plan_to_version(&files, &applied, &VersionTarget::RevertTo(V2.to_string())).unwrap_err();

    assert_eq!(
        blocks,
        vec![
            PlanBlock::DuplicateTrackerRow(V6.to_string()),
            PlanBlock::Irreversible(V4.to_string()),
            PlanBlock::MissingFile(V5.to_string()),
            PlanBlock::Drifted(V6.to_string()),
        ]
    );
}
