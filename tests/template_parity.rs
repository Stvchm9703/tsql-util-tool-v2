//! Template generation parity and security tests (Task 6.A).

use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::description::{Column, DescriptionSet, MetaDescription, TableDescription};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::template::generate_templates;

/// Per-test scratch directory, cleaned before use.
fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tsql-t1-p6a-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_template(dir: &Path, file_name: &str, content: &str) {
    let path = dir.join(file_name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
}

fn set_with_tables(tables: Vec<TableDescription>) -> DescriptionSet {
    DescriptionSet {
        meta: Some(MetaDescription::default()),
        tables,
        ..DescriptionSet::default()
    }
}

fn table(name: &str) -> TableDescription {
    TableDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        columns: vec![
            Column {
                name: "Id".to_string(),
                data_type: "INT".to_string(),
                ..Column::default()
            },
            Column {
                name: "Label".to_string(),
                data_type: "NVARCHAR(50)".to_string(),
                nullable: true,
                ..Column::default()
            },
        ],
        ..TableDescription::default()
    }
}

#[test]
fn generated_path_cannot_escape_root() -> Result<(), ToolError> {
    let root = workdir("escape");
    let templates = root.join("templates");
    let dest = root.join("dest");
    fs::create_dir_all(&templates)?;
    fs::create_dir_all(&dest)?;
    write_template(
        &templates,
        "{{ table.name }}.sql.j2",
        "SELECT * FROM dbo.{{ table.name }};\n",
    );

    // Malicious object name: the generated path would land outside dest.
    let malicious = set_with_tables(vec![table("../x")]);

    let result = generate_templates(&malicious, &templates, &dest);
    assert!(
        result.is_err(),
        "escaping object name must be rejected, got {result:?}"
    );
    assert!(
        !root.join("x.sql").exists(),
        "must not write outside the output directory"
    );
    assert!(
        fs::read_dir(&dest)?.count() == 0,
        "a rejected run must write nothing"
    );
    Ok(())
}

#[test]
fn renders_object_template() -> Result<(), ToolError> {
    let root = workdir("render");
    let templates = root.join("templates");
    let dest = root.join("dest");
    fs::create_dir_all(&templates)?;
    fs::create_dir_all(&dest)?;
    write_template(
        &templates,
        "{{ table.name }}.sql.j2",
        "SELECT * FROM dbo.{{ table.name }};\n",
    );

    let set = set_with_tables(vec![table("Users"), table("Orders")]);

    let written = generate_templates(&set, &templates, &dest)?;
    assert_eq!(written.len(), 2, "one output per object: {written:?}");

    let users = dest.join("Users.sql");
    let orders = dest.join("Orders.sql");
    assert!(users.exists(), "Users.sql must be generated");
    assert!(orders.exists(), "Orders.sql must be generated");

    let users_text = fs::read_to_string(&users)?;
    assert!(
        users_text.to_lowercase().contains("users"),
        "rendered output must name the object: {users_text}"
    );
    let orders_text = fs::read_to_string(&orders)?;
    assert!(
        orders_text.to_lowercase().contains("orders"),
        "rendered output must name the object: {orders_text}"
    );
    Ok(())
}
