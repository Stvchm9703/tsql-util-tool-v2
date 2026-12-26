//! Prisma view mapping (T7-P3A): catalog-verified view fields carry the
//! mapped scalar type and native attribute; parser-only fields stay flagged
//! placeholders; an unmapped verified type fails naming the view, exactly
//! like a table column.

use tsql_util_tool_v2::description::{
    DESCRIPTION_SCHEMA_VERSION, DescriptionSet, MetaDescription, ViewColumn, ViewColumnsOrigin,
    ViewDescription,
};
use tsql_util_tool_v2::prisma::render_prisma;

fn meta() -> MetaDescription {
    MetaDescription {
        schema_version: DESCRIPTION_SCHEMA_VERSION,
        ..Default::default()
    }
}

fn view_column(name: &str, data_type: Option<&str>, nullable: Option<bool>) -> ViewColumn {
    ViewColumn {
        name: name.to_string(),
        data_type: data_type.map(str::to_string),
        nullable,
        ..Default::default()
    }
}

fn view(origin: Option<ViewColumnsOrigin>, columns: Vec<ViewColumn>) -> ViewDescription {
    ViewDescription {
        schema: "dbo".to_string(),
        name: "v_items".to_string(),
        body: "CREATE VIEW dbo.v_items AS SELECT id, name FROM dbo.items".to_string(),
        columns_origin: origin,
        columns,
        ..Default::default()
    }
}

fn set_with(view: ViewDescription) -> DescriptionSet {
    DescriptionSet {
        meta: Some(meta()),
        views: vec![view],
        ..Default::default()
    }
}

#[test]
fn prisma_view_uses_verified_types() {
    // Catalog-verified fields map through the same function as table
    // columns, with `?` following nullability and no `@id`.
    let verified = view(
        Some(ViewColumnsOrigin::Catalog),
        vec![
            view_column("id", Some("int"), Some(false)),
            view_column("name", Some("nvarchar(50)"), Some(true)),
        ],
    );
    let text = render_prisma(&set_with(verified)).expect("render succeeds");
    assert!(text.contains("view v_items {"), "{text}");
    assert!(text.contains("  id Int\n"), "{text}");
    assert!(text.contains("  name String? @db.NVarChar(50)\n"), "{text}");
    assert!(!text.contains("TODO: verify type"), "{text}");

    // A parser-only view keeps the flagged placeholder fields.
    let parser_only = view(
        Some(ViewColumnsOrigin::Parser),
        vec![view_column("id", None, None)],
    );
    let text = render_prisma(&set_with(parser_only)).expect("render succeeds");
    assert!(text.contains("  id String?\n"), "{text}");
    assert!(text.contains("TODO: verify type"), "{text}");

    // An unmapped verified type fails naming the view, like a table column.
    let unmapped = view(
        Some(ViewColumnsOrigin::Catalog),
        vec![view_column("geom", Some("futuretype"), Some(true))],
    );
    let err = render_prisma(&set_with(unmapped)).expect_err("unmapped type must fail");
    let msg = err.to_string();
    assert!(msg.contains("v_items"), "{msg}");
    assert!(msg.contains("futuretype"), "{msg}");
}
