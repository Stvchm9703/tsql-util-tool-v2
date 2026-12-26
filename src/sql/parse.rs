//! DDL directory parser: turns a directory of `.sql` DDL files into a
//! `DescriptionSet` without losing the original SQL bodies.
//!
//! Procedure, function and view bodies are stored verbatim (raw batch text);
//! table/index DDL is interpreted with the `sqlparser` T-SQL dialect. View
//! column provenance (aliases, `*`, synonyms, view-of-view) is resolved after
//! the whole directory is parsed, in dependency order. If a statement cannot
//! be interpreted and has no body to preserve, `ToolError::Unsupported` is
//! reported — DDL is never invented.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use sqlparser::ast::{
    ColumnOption, Expr, ObjectName, ObjectNamePart, OrderBySort, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor,
};
use sqlparser::dialect::MsSqlDialect;
use sqlparser::parser::Parser;

use crate::description::{
    AliasTypeDescription, Column, Constraint, DescriptionSet, FunctionDescription, IndexColumn,
    IndexDescription, MetaDescription, Parameter, ProcedureDescription, SynonymDescription,
    TableDescription, TableTypeDescription, TypeDescription, ViewColumn, ViewDescription,
};
use crate::error::ToolError;
use crate::sql::batch::split_go_batches;

/// Default schema assumed for unqualified object names (SQL Server default).
const DEFAULT_SCHEMA: &str = "dbo";

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Parse every `.sql` file under `root` (recursive, sorted for determinism)
/// into a `DescriptionSet`.
///
/// `db_name` is accepted for API parity with the description pipeline; the
/// version-2 `MetaDescription` carries only engine/dialect/compatibility level.
pub fn parse_ddl_dir(root: &Path, db_name: &str) -> Result<DescriptionSet, ToolError> {
    let _ = db_name;

    let mut files: Vec<PathBuf> = Vec::new();
    collect_sql_files(root, &mut files)?;
    files.sort();

    let mut set = DescriptionSet {
        meta: Some(MetaDescription::default()),
        ..DescriptionSet::default()
    };

    for path in &files {
        let text = read_sql_file(path)?;
        for batch in split_go_batches(&text)? {
            if batch.sql.is_empty() {
                continue;
            }
            dispatch_batch(&batch.sql, &mut set)?;
        }
    }

    let rank = rank_objects(&set);
    expand_view_columns(&mut set, &rank);
    order_by_dependencies(&mut set, &rank);
    Ok(set)
}

// ---------------------------------------------------------------------------
// File discovery
// ---------------------------------------------------------------------------

fn collect_sql_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ToolError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_sql_files(&path, out)?;
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sql"))
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Read a `.sql` file as text, tolerating the UTF-8 BOM common from SSMS.
fn read_sql_file(path: &Path) -> Result<String, ToolError> {
    let text = fs::read_to_string(path)?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

// ---------------------------------------------------------------------------
// Batch dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Head {
    Database,
    Table,
    View,
    Procedure,
    Function,
    Index,
    Type,
    Synonym,
}

fn dispatch_batch(batch: &str, set: &mut DescriptionSet) -> Result<(), ToolError> {
    // Comment-only batches carry no statement to interpret.
    let mut probe: &str = batch;
    if next_word(&mut probe).is_none() {
        return Ok(());
    }
    let Some((head, rest)) = scan_head(batch) else {
        return Err(unsupported_head(batch));
    };
    match head {
        Head::Database => Ok(()), // accepted, not modelled by the description set
        Head::Table => {
            set.tables.push(parse_table_batch(batch)?);
            Ok(())
        }
        Head::View => {
            set.views.push(parse_view_batch(batch, rest)?);
            Ok(())
        }
        Head::Procedure => {
            set.procedures.push(parse_procedure_batch(batch, rest)?);
            Ok(())
        }
        Head::Function => {
            set.functions.push(parse_function_batch(batch, rest)?);
            Ok(())
        }
        Head::Index => {
            set.indexes.push(parse_index_batch(batch)?);
            Ok(())
        }
        Head::Type => {
            set.types.push(parse_type_batch(batch, rest)?);
            Ok(())
        }
        Head::Synonym => {
            set.synonyms.push(parse_synonym_batch(batch, rest)?);
            Ok(())
        }
    }
}

/// Consume `[CREATE [OR ALTER] | ALTER] <modifiers> KIND` and return the head
/// plus the text remaining after the kind keyword. `None` = not object DDL.
fn scan_head<'a>(batch: &'a str) -> Option<(Head, &'a str)> {
    let mut rest: &'a str = batch;
    let first = next_word(&mut rest)?;
    if !first.eq_ignore_ascii_case("CREATE") && !first.eq_ignore_ascii_case("ALTER") {
        return None;
    }
    for _ in 0..5 {
        match next_word(&mut rest) {
            Some(w) if w.eq_ignore_ascii_case("OR") => {
                let w2 = next_word(&mut rest)?;
                if !w2.eq_ignore_ascii_case("ALTER") {
                    return None;
                }
            }
            Some(w)
                if w.eq_ignore_ascii_case("ALTER")
                    || w.eq_ignore_ascii_case("UNIQUE")
                    || w.eq_ignore_ascii_case("CLUSTERED")
                    || w.eq_ignore_ascii_case("NONCLUSTERED") => {}
            Some(w) => {
                let head = kind_head(&w)?;
                return Some((head, rest));
            }
            None => {
                return None;
            }
        }
    }
    None
}

fn kind_head(word: &str) -> Option<Head> {
    Some(match word.to_ascii_uppercase().as_str() {
        "DATABASE" => Head::Database,
        "TABLE" => Head::Table,
        "VIEW" => Head::View,
        "PROCEDURE" | "PROC" => Head::Procedure,
        "FUNCTION" => Head::Function,
        "INDEX" => Head::Index,
        "TYPE" => Head::Type,
        "SYNONYM" => Head::Synonym,
        _ => return None,
    })
}

fn unsupported_head(batch: &str) -> ToolError {
    ToolError::Unsupported(format!(
        "statement cannot be interpreted: {}",
        first_line(batch)
    ))
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

// ---------------------------------------------------------------------------
// Word / identifier scanning helpers
// ---------------------------------------------------------------------------

/// Advance past one word (skipping whitespace, `--`/`/* */` comments and
/// bracketed identifier chunks) and return it upper-cased raw text.
fn next_word(rest: &mut &str) -> Option<String> {
    let mut s: &str = rest;
    let mut guard = 0usize;
    loop {
        guard += 1;
        if guard > 64 {
            *rest = s;
            return None;
        }
        s = s.trim_start();
        if let Some(r) = s.strip_prefix("--") {
            s = match r.find('\n') {
                Some(n) => &r[n + 1..],
                None => "",
            };
            continue;
        }
        if let Some(r) = s.strip_prefix("/*") {
            s = match r.find("*/") {
                Some(n) => &r[n + 2..],
                None => "",
            };
            continue;
        }
        if let Some(r) = s.strip_prefix('[') {
            s = match r.find(']') {
                Some(n) => &r[n + 1..],
                None => "",
            };
            continue;
        }
        let mut it = s.char_indices();
        match it.next() {
            None => {
                *rest = s;
                return None;
            }
            Some((_, c)) if c.is_alphabetic() || c == '_' => {
                let end = s
                    .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
                    .unwrap_or(s.len());
                let word = s[..end].to_string();
                *rest = &s[end..];
                return Some(word);
            }
            Some((i, c)) => {
                s = &s[i + c.len_utf8()..];
            }
        }
    }
}

/// Skip whitespace and comments; `None` when nothing (but those) remains.
fn skip_ws_comments(s: &str) -> Option<&str> {
    let mut t = s;
    loop {
        t = t.trim_start();
        if let Some(r) = t.strip_prefix("--") {
            t = match r.find('\n') {
                Some(n) => &r[n + 1..],
                None => "",
            };
            continue;
        }
        if let Some(r) = t.strip_prefix("/*") {
            t = match r.find("*/") {
                Some(n) => &r[n + 2..],
                None => "",
            };
            continue;
        }
        if t.is_empty() {
            return None;
        }
        return Some(t);
    }
}

/// Read one identifier (bracketed or plain) from the front of `s`.
fn read_one_ident(s: &str) -> Option<(String, &str)> {
    if let Some(r) = s.strip_prefix('[') {
        let close = r.find(']')?;
        return Some((r[..close].to_string(), &r[close + 1..]));
    }
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((s[..end].to_string(), &s[end..]))
}

/// Read a possibly schema-qualified object name, leaving `rest` just after it.
/// A single-part name gets the default schema.
fn read_qualified_name(rest: &mut &str) -> Option<(String, String)> {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let s = skip_ws_comments(rest)?;
        let (part, after) = read_one_ident(s)?;
        parts.push(part);
        *rest = after;
        match skip_ws_comments(after) {
            Some(t) if t.starts_with('.') => *rest = &t[1..],
            _ => break,
        }
    }
    let name = parts.pop()?;
    let schema = parts.pop().unwrap_or_else(|| DEFAULT_SCHEMA.to_string());
    Some((schema, name))
}

// ---------------------------------------------------------------------------
// State-aware text scanning (strings, brackets, comments)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanSt {
    Normal,
    Str,
    Line,
    Block,
    Bracket,
}

/// Byte offset of the first case-insensitive top-level occurrence of `word`
/// (outside strings, brackets, comments and at paren depth 0).
fn find_top_level_word(text: &str, word: &str) -> Option<usize> {
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let n = cs.len();
    let mut st = ScanSt::Normal;
    let mut depth: i32 = 0;
    let mut word_start: Option<usize> = None;
    let mut k = 0usize;
    while k < n {
        let (off, c) = cs[k];
        match st {
            ScanSt::Normal => {
                let is_ident = c.is_alphanumeric() || c == '_' || c == '$';
                if is_ident {
                    if word_start.is_none() {
                        word_start = Some(off);
                    }
                } else {
                    if let Some(ws) = word_start {
                        if text[ws..off].eq_ignore_ascii_case(word) && depth == 0 {
                            return Some(ws);
                        }
                        word_start = None;
                    }
                    match c {
                        '\'' => st = ScanSt::Str,
                        '[' => st = ScanSt::Bracket,
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        '-' if k + 1 < n && cs[k + 1].1 == '-' => st = ScanSt::Line,
                        '/' if k + 1 < n && cs[k + 1].1 == '*' => st = ScanSt::Block,
                        _ => {}
                    }
                }
            }
            ScanSt::Str => {
                if c == '\'' {
                    if k + 1 < n && cs[k + 1].1 == '\'' {
                        k += 1;
                    } else {
                        st = ScanSt::Normal;
                    }
                }
            }
            ScanSt::Line => {
                if c == '\n' {
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Block => {
                if c == '*' && k + 1 < n && cs[k + 1].1 == '/' {
                    k += 1;
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Bracket => {
                if c == ']' {
                    st = ScanSt::Normal;
                }
            }
        }
        k += 1;
    }
    if let Some(ws) = word_start
        && text[ws..].eq_ignore_ascii_case(word)
        && depth == 0
    {
        return Some(ws);
    }
    None
}

/// Byte offset of the first top-level `=` (outside strings, brackets, comments
/// and at paren depth 0), used to split `@p TYPE = DEFAULT`.
fn find_top_level_eq(text: &str) -> Option<usize> {
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let n = cs.len();
    let mut st = ScanSt::Normal;
    let mut depth: i32 = 0;
    let mut k = 0usize;
    while k < n {
        let (off, c) = cs[k];
        match st {
            ScanSt::Normal => match c {
                '\'' => st = ScanSt::Str,
                '[' => st = ScanSt::Bracket,
                '(' => depth += 1,
                ')' => depth -= 1,
                '=' if depth == 0 => return Some(off),
                '-' if k + 1 < n && cs[k + 1].1 == '-' => {
                    st = ScanSt::Line;
                    k += 1;
                }
                '/' if k + 1 < n && cs[k + 1].1 == '*' => {
                    st = ScanSt::Block;
                    k += 1;
                }
                _ => {}
            },
            ScanSt::Str => {
                if c == '\'' {
                    if k + 1 < n && cs[k + 1].1 == '\'' {
                        k += 1;
                    } else {
                        st = ScanSt::Normal;
                    }
                }
            }
            ScanSt::Line => {
                if c == '\n' {
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Block => {
                if c == '*' && k + 1 < n && cs[k + 1].1 == '/' {
                    k += 1;
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Bracket => {
                if c == ']' {
                    st = ScanSt::Normal;
                }
            }
        }
        k += 1;
    }
    None
}

/// Split on top-level commas (paren-aware; strings/brackets/comments atomic).
fn split_top_level_commas(text: &str) -> Vec<String> {
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let n = cs.len();
    let mut st = ScanSt::Normal;
    let mut depth: i32 = 0;
    let mut segments: Vec<String> = Vec::new();
    let mut last = 0usize;
    let mut k = 0usize;
    while k < n {
        let (off, c) = cs[k];
        match st {
            ScanSt::Normal => match c {
                '\'' => st = ScanSt::Str,
                '[' => st = ScanSt::Bracket,
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    segments.push(text[last..off].to_string());
                    last = off + 1;
                }
                '-' if k + 1 < n && cs[k + 1].1 == '-' => {
                    st = ScanSt::Line;
                    k += 1;
                }
                '/' if k + 1 < n && cs[k + 1].1 == '*' => {
                    st = ScanSt::Block;
                    k += 1;
                }
                _ => {}
            },
            ScanSt::Str => {
                if c == '\'' {
                    if k + 1 < n && cs[k + 1].1 == '\'' {
                        k += 1;
                    } else {
                        st = ScanSt::Normal;
                    }
                }
            }
            ScanSt::Line => {
                if c == '\n' {
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Block => {
                if c == '*' && k + 1 < n && cs[k + 1].1 == '/' {
                    k += 1;
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Bracket => {
                if c == ']' {
                    st = ScanSt::Normal;
                }
            }
        }
        k += 1;
    }
    segments.push(text[last..].to_string());
    segments
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Byte offsets of the first top-level paren group: `(open, close)`.
fn paren_group(text: &str) -> Option<(usize, usize)> {
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let n = cs.len();
    let mut st = ScanSt::Normal;
    let mut depth: i32 = 0;
    let mut open: Option<usize> = None;
    let mut k = 0usize;
    while k < n {
        let (off, c) = cs[k];
        match st {
            ScanSt::Normal => match c {
                '\'' => st = ScanSt::Str,
                '[' => st = ScanSt::Bracket,
                '(' if open.is_none() => {
                    open = Some(off);
                    depth = 1;
                }
                '(' => depth += 1,
                ')' if open.is_some() => {
                    depth -= 1;
                    if depth == 0 {
                        return Some((open?, off));
                    }
                }
                '-' if k + 1 < n && cs[k + 1].1 == '-' => {
                    st = ScanSt::Line;
                    k += 1;
                }
                '/' if k + 1 < n && cs[k + 1].1 == '*' => {
                    st = ScanSt::Block;
                    k += 1;
                }
                _ => {}
            },
            ScanSt::Str => {
                if c == '\'' {
                    if k + 1 < n && cs[k + 1].1 == '\'' {
                        k += 1;
                    } else {
                        st = ScanSt::Normal;
                    }
                }
            }
            ScanSt::Line => {
                if c == '\n' {
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Block => {
                if c == '*' && k + 1 < n && cs[k + 1].1 == '/' {
                    k += 1;
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Bracket => {
                if c == ']' {
                    st = ScanSt::Normal;
                }
            }
        }
        k += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Object reference extraction (dependency edges)
// ---------------------------------------------------------------------------

/// Extract sorted `schema.name` references from `FROM`/`JOIN`/`INTO`/
/// `EXEC[UTE]` clauses in raw T-SQL, excluding `exclude` (the object itself).
/// Strings, brackets and comments are masked so refs inside them never match.
fn extract_object_refs(sql: &str, exclude: &str) -> Vec<String> {
    let mut refs = BTreeSet::new();
    let cs: Vec<char> = sql.chars().collect();
    let n = cs.len();
    let mut st = ScanSt::Normal;
    let mut word = String::new();
    let mut i = 0usize;
    while i < n {
        let c = cs[i];
        match st {
            ScanSt::Normal => {
                if c.is_alphanumeric() || c == '_' || c == '$' {
                    word.push(c);
                    i += 1;
                    continue;
                }
                if !word.is_empty() {
                    let w = word.to_ascii_uppercase();
                    word.clear();
                    if matches!(w.as_str(), "FROM" | "JOIN" | "INTO" | "EXEC" | "EXECUTE")
                        && let Some(r) = read_ref(&cs[i..])
                        && !r.eq_ignore_ascii_case(exclude)
                    {
                        refs.insert(r);
                    }
                }
                match c {
                    '\'' => st = ScanSt::Str,
                    '[' => st = ScanSt::Bracket,
                    '-' if i + 1 < n && cs[i + 1] == '-' => {
                        st = ScanSt::Line;
                        i += 1;
                    }
                    '/' if i + 1 < n && cs[i + 1] == '*' => {
                        st = ScanSt::Block;
                        i += 1;
                    }
                    _ => {}
                }
            }
            ScanSt::Str => {
                if c == '\'' {
                    if i + 1 < n && cs[i + 1] == '\'' {
                        i += 1;
                    } else {
                        st = ScanSt::Normal;
                    }
                }
            }
            ScanSt::Line => {
                if c == '\n' {
                    st = ScanSt::Normal;
                }
            }
            ScanSt::Block => {
                if c == '*' && i + 1 < n && cs[i + 1] == '/' {
                    st = ScanSt::Normal;
                    i += 1;
                }
            }
            ScanSt::Bracket => {
                if c == ']' {
                    st = ScanSt::Normal;
                }
            }
        }
        i += 1;
    }
    refs.into_iter().collect()
}

/// Read a `schema.name` reference from the front of `cs`, if present.
fn read_ref(cs: &[char]) -> Option<String> {
    let mut i = 0usize;
    while i < cs.len() && cs[i].is_whitespace() {
        i += 1;
    }
    let first = read_ident_cs(cs, &mut i)?;
    while i < cs.len() && cs[i].is_whitespace() {
        i += 1;
    }
    if i >= cs.len() || cs[i] != '.' {
        return None; // bare names are not qualified references
    }
    i += 1;
    while i < cs.len() && cs[i].is_whitespace() {
        i += 1;
    }
    let second = read_ident_cs(cs, &mut i)?;
    Some(format!("{first}.{second}"))
}

fn read_ident_cs(cs: &[char], i: &mut usize) -> Option<String> {
    if *i >= cs.len() {
        return None;
    }
    if cs[*i] == '[' {
        *i += 1;
        let mut s = String::new();
        while *i < cs.len() && cs[*i] != ']' {
            s.push(cs[*i]);
            *i += 1;
        }
        if *i < cs.len() {
            *i += 1;
        }
        return Some(s);
    }
    let mut s = String::new();
    while *i < cs.len() && (cs[*i].is_alphanumeric() || cs[*i] == '_' || cs[*i] == '$') {
        s.push(cs[*i]);
        *i += 1;
    }
    if s.is_empty() { None } else { Some(s) }
}

// ---------------------------------------------------------------------------
// sqlparser-backed object interpretation (tables, indexes)
// ---------------------------------------------------------------------------

fn parse_statements(sql: &str) -> Result<Vec<Statement>, ToolError> {
    Parser::parse_sql(&MsSqlDialect {}, sql)
        .map_err(|e| ToolError::Unsupported(format!("T-SQL could not be parsed: {e}")))
}

/// Split an `ObjectName` into (schema, name); single part => default schema.
fn object_name_parts(name: &ObjectName) -> (String, String) {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(id) => Some(id.value.clone()),
            _ => None,
        })
        .collect();
    match parts.len() {
        0 => (String::new(), String::new()),
        1 => (DEFAULT_SCHEMA.to_string(), parts[0].clone()),
        _ => (
            parts[parts.len() - 2].clone(),
            parts[parts.len() - 1].clone(),
        ),
    }
}

fn parse_table_batch(batch: &str) -> Result<TableDescription, ToolError> {
    let stmts = parse_statements(batch)?;
    let Some(Statement::CreateTable(ct)) = stmts.first() else {
        return Err(ToolError::Unsupported(
            "expected CREATE TABLE statement".to_string(),
        ));
    };
    let (schema, name) = object_name_parts(&ct.name);
    let qn = format!("{schema}.{name}");
    let mut columns: Vec<Column> = Vec::new();
    let mut constraints: Vec<Constraint> = Vec::new();
    for def in &ct.columns {
        let mut col = Column {
            name: def.name.value.clone(),
            data_type: def.data_type.to_string(),
            ..Column::default()
        };
        let mut primary_key = false;
        let mut unique = false;
        for opt in &def.options {
            match &opt.option {
                ColumnOption::NotNull => col.nullable = false,
                ColumnOption::Null => col.nullable = true,
                ColumnOption::Default(e) => col.default = Some(e.to_string()),
                ColumnOption::PrimaryKey(..) => primary_key = true,
                ColumnOption::Unique(..) => unique = true,
                _ => {}
            }
        }
        if primary_key {
            constraints.push(Constraint {
                constraint_type: "PRIMARY KEY".to_string(),
                columns: vec![col.name.clone()],
                ..Constraint::default()
            });
        }
        if unique {
            constraints.push(Constraint {
                constraint_type: "UNIQUE".to_string(),
                columns: vec![col.name.clone()],
                ..Constraint::default()
            });
        }
        columns.push(col);
    }
    Ok(TableDescription {
        schema,
        name,
        columns,
        constraints,
        dependencies_references: Vec::new(),
    })
    .map(|mut t| {
        t.dependencies_references = extract_object_refs(batch, &qn);
        t
    })
}

fn parse_index_batch(batch: &str) -> Result<IndexDescription, ToolError> {
    let stmts = parse_statements(batch)?;
    let Some(Statement::CreateIndex(ci)) = stmts.first() else {
        return Err(ToolError::Unsupported(
            "expected CREATE INDEX statement".to_string(),
        ));
    };
    let (schema, table) = object_name_parts(&ci.table_name);
    let name = ci
        .name
        .as_ref()
        .map(|n| object_name_parts(n).1)
        .unwrap_or_default();
    let columns: Vec<IndexColumn> = ci
        .columns
        .iter()
        .map(|c| IndexColumn {
            name: expr_name(&c.column.expr),
            direction: match c.column.options.sort {
                Some(OrderBySort::Desc) => "DESC".to_string(),
                _ => "ASC".to_string(),
            },
        })
        .collect();
    let include: Vec<String> = ci.include.iter().map(|i| i.value.clone()).collect();
    let filter = ci.predicate.as_ref().map(|p| p.to_string());
    Ok(IndexDescription {
        schema: schema.clone(),
        table: table.clone(),
        name,
        unique: ci.unique,
        clustered: false,
        columns,
        include,
        filter,
        dependencies_references: vec![format!("{schema}.{table}")],
    })
}

fn expr_name(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(id) => id.value.clone(),
        Expr::CompoundIdentifier(parts) => {
            parts.last().map(|p| p.value.clone()).unwrap_or_default()
        }
        _ => expr.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Body-preserving light parsers (views, procedures, functions, synonyms, types)
// ---------------------------------------------------------------------------

fn parse_view_batch(batch: &str, rest: &str) -> Result<ViewDescription, ToolError> {
    let mut r = rest;
    let (schema, name) = read_qualified_name(&mut r).ok_or_else(|| unsupported_head(batch))?;
    let qn = format!("{schema}.{name}");
    Ok(ViewDescription {
        schema,
        name,
        body: batch.to_string(),
        columns: Vec::new(),
        dependencies_references: extract_object_refs(batch, &qn),
        ..Default::default()
    })
}

fn parse_procedure_batch(batch: &str, rest: &str) -> Result<ProcedureDescription, ToolError> {
    let mut r = rest;
    let (schema, name) = read_qualified_name(&mut r).ok_or_else(|| unsupported_head(batch))?;
    let qn = format!("{schema}.{name}");
    let header = match find_top_level_word(r, "AS") {
        Some(pos) => &r[..pos],
        None => {
            return Err(ToolError::Unsupported(format!(
                "procedure {qn}: no AS body marker"
            )));
        }
    };
    let parameters = parse_parameters(header);
    Ok(ProcedureDescription {
        schema,
        name,
        body: batch.to_string(),
        parameters,
        dependencies_references: extract_object_refs(batch, &qn),
    })
}

fn parse_function_batch(batch: &str, rest: &str) -> Result<FunctionDescription, ToolError> {
    let mut r = rest;
    let (schema, name) = read_qualified_name(&mut r).ok_or_else(|| unsupported_head(batch))?;
    let qn = format!("{schema}.{name}");
    let (parameters, after_params) = match paren_group(r) {
        Some((open, close)) => (parse_parameters(&r[open + 1..close]), &r[close + 1..]),
        None => (Vec::new(), r),
    };
    let returns_pos = find_top_level_word(after_params, "RETURNS")
        .ok_or_else(|| ToolError::Unsupported(format!("function {qn}: no RETURNS clause")))?;
    let after_returns = &after_params[returns_pos + "RETURNS".len()..];
    let end = match (
        find_top_level_word(after_returns, "AS"),
        find_top_level_word(after_returns, "BEGIN"),
    ) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => after_returns.len(),
    };
    let return_type = after_returns[..end].trim().to_string();
    Ok(FunctionDescription {
        schema,
        name,
        body: batch.to_string(),
        parameters,
        return_type: (!return_type.is_empty()).then_some(return_type),
        dependencies_references: extract_object_refs(batch, &qn),
    })
}

fn parse_synonym_batch(batch: &str, rest: &str) -> Result<SynonymDescription, ToolError> {
    let mut r = rest;
    let (schema, name) = read_qualified_name(&mut r).ok_or_else(|| unsupported_head(batch))?;
    let qn = format!("{schema}.{name}");
    let for_pos = find_top_level_word(r, "FOR")
        .ok_or_else(|| ToolError::Unsupported(format!("synonym {qn}: no FOR target")))?;
    let mut after = &r[for_pos + "FOR".len()..];
    let (target_schema, target_name) = read_qualified_name(&mut after)
        .ok_or_else(|| ToolError::Unsupported(format!("synonym {qn}: unparseable FOR target")))?;
    Ok(SynonymDescription {
        schema,
        name,
        target_schema: target_schema.clone(),
        target_name: target_name.clone(),
        dependencies_references: vec![format!("{target_schema}.{target_name}")],
    })
}

fn parse_type_batch(batch: &str, rest: &str) -> Result<TypeDescription, ToolError> {
    let mut r = rest;
    let (schema, name) = read_qualified_name(&mut r).ok_or_else(|| unsupported_head(batch))?;
    let qn = format!("{schema}.{name}");
    let t = skip_ws_comments(r)
        .ok_or_else(|| ToolError::Unsupported(format!("type {qn}: incomplete definition")))?;
    let tb = t.as_bytes();
    if tb.len() >= 4 && tb[..4].eq_ignore_ascii_case(b"FROM") {
        let (base_type, nullable) = split_type_nullability(&t[4..]);
        return Ok(TypeDescription::Alias(AliasTypeDescription {
            schema,
            name,
            base_type,
            nullable,
        }));
    }
    if tb.len() >= 2 && tb[..2].eq_ignore_ascii_case(b"AS") {
        let table_pos = find_top_level_word(t, "TABLE").ok_or_else(|| {
            ToolError::Unsupported(format!("type {qn}: expected FROM or AS TABLE"))
        })?;
        let after_table = &t[table_pos + "TABLE".len()..];
        let (open, close) = paren_group(after_table).ok_or_else(|| {
            ToolError::Unsupported(format!("type {qn}: expected AS TABLE column list"))
        })?;
        let columns: Vec<Column> = split_top_level_commas(&after_table[open + 1..close])
            .iter()
            .filter_map(|item| parse_light_column(item))
            .collect();
        return Ok(TypeDescription::Table(TableTypeDescription {
            schema,
            name,
            columns,
            dependencies_references: Vec::new(),
        }));
    }
    Err(ToolError::Unsupported(format!(
        "type {qn}: expected FROM or AS TABLE"
    )))
}

/// Strip a trailing `NOT NULL` / `NULL` marker from a base type text.
fn split_type_nullability(base_text: &str) -> (String, bool) {
    let mut base = base_text.trim().to_string();
    let upper = base.to_ascii_uppercase();
    let mut nullable = true;
    if upper.ends_with("NOT NULL") {
        base.truncate(base.len() - 8);
        nullable = false;
    } else if upper.ends_with("NULL") {
        base.truncate(base.len() - 4);
    }
    (base.trim().to_string(), nullable)
}

/// Light column definition: `name TYPE [NULL|NOT NULL] [PRIMARY KEY]`.
fn parse_light_column(item: &str) -> Option<Column> {
    let s = item.trim();
    let (name, after) = read_one_ident(s)?;
    let mut type_text = after.trim().to_string();
    let upper = type_text.to_ascii_uppercase();
    let mut nullable = true;
    if upper.ends_with("PRIMARY KEY") {
        type_text.truncate(type_text.len() - 11);
        nullable = false;
    }
    if upper.ends_with("NOT NULL") {
        type_text.truncate(type_text.len() - 8);
        nullable = false;
    } else if upper.ends_with("NULL") {
        type_text.truncate(type_text.len() - 4);
    }
    let col = Column {
        name,
        data_type: type_text.trim().to_string(),
        nullable,
        ..Column::default()
    };
    if col.data_type.is_empty() {
        return None;
    }
    Some(col)
}

// ---------------------------------------------------------------------------
// Parameter list parsing (procedures and functions)
// ---------------------------------------------------------------------------

fn parse_parameters(header: &str) -> Vec<Parameter> {
    let t = header.trim();
    let t = t
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map(|s| s.trim())
        .unwrap_or(t);
    if !t.contains('@') {
        return Vec::new();
    }
    split_top_level_commas(t)
        .iter()
        .filter_map(|item| parse_parameter(item))
        .collect()
}

fn parse_parameter(item: &str) -> Option<Parameter> {
    let t = item.trim();
    let rest = t.strip_prefix('@')?;
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(rest.len());
    let name = format!("@{}", &rest[..end]);
    let mut tail = rest[end..].trim().to_string();
    let mut direction = "in".to_string();
    for marker in ["READONLY", "OUTPUT", "OUT"] {
        let upper = tail.to_ascii_uppercase();
        if upper.ends_with(marker)
            && (upper.len() == marker.len() || upper[..upper.len() - marker.len()].ends_with(' '))
        {
            if marker != "READONLY" {
                direction = "out".to_string();
            }
            tail.truncate(tail.len() - marker.len());
            tail = tail.trim_end().to_string();
            break;
        }
    }
    let mut data_type = tail.clone();
    let mut default = None;
    if let Some(pos) = find_top_level_eq(&tail) {
        data_type = tail[..pos].trim().to_string();
        default = Some(tail[pos + 1..].trim().to_string());
    }
    Some(Parameter {
        name,
        data_type,
        direction,
        default,
    })
}

// ---------------------------------------------------------------------------
// View column provenance
// ---------------------------------------------------------------------------

struct Entry {
    schema: String,
    name: String,
    /// "table" | "view" | "synonym"
    kind: &'static str,
    columns: Vec<String>,
    target_schema: String,
    target_name: String,
}

struct Catalog {
    entries: Vec<Entry>,
    by_qualified: HashMap<(String, String), usize>,
    by_name: HashMap<String, Vec<usize>>,
}

impl Catalog {
    fn add(
        &mut self,
        schema: String,
        name: String,
        kind: &'static str,
        columns: Vec<String>,
        target_schema: String,
        target_name: String,
    ) {
        let idx = self.entries.len();
        self.entries.push(Entry {
            schema: schema.clone(),
            name: name.clone(),
            kind,
            columns,
            target_schema,
            target_name,
        });
        self.by_qualified
            .insert((schema.to_lowercase(), name.to_lowercase()), idx);
        self.by_name
            .entry(name.to_lowercase())
            .or_default()
            .push(idx);
    }

    /// Resolve an object reference, preferring an exact (schema, name) match;
    /// a bare-name match is used only when unambiguous.
    fn lookup(&self, schema: Option<&str>, name: &str) -> Option<usize> {
        if let Some(s) = schema
            && let Some(&i) = self
                .by_qualified
                .get(&(s.to_lowercase(), name.to_lowercase()))
        {
            return Some(i);
        }
        let candidates = self.by_name.get(&name.to_lowercase())?;
        if candidates.len() == 1 {
            Some(candidates[0])
        } else {
            None
        }
    }
}

#[derive(Clone, Default)]
struct Resolved {
    schema: String,
    object: String,
    kind: String,
    columns: Vec<String>,
}

/// Follow a catalog entry through synonyms to the final resolvable object.
fn follow(mut idx: usize, catalog: &Catalog) -> Resolved {
    for _ in 0..16 {
        let e = &catalog.entries[idx];
        if e.kind != "synonym" {
            return Resolved {
                schema: e.schema.clone(),
                object: e.name.clone(),
                kind: e.kind.to_string(),
                columns: e.columns.clone(),
            };
        }
        let key = (e.target_schema.to_lowercase(), e.target_name.to_lowercase());
        match catalog.by_qualified.get(&key) {
            Some(&n) => idx = n,
            None => {
                return Resolved {
                    schema: String::new(),
                    object: String::new(),
                    kind: String::new(),
                    columns: Vec::new(),
                };
            }
        }
    }
    Resolved::default()
}

fn build_catalog(set: &DescriptionSet) -> Catalog {
    let mut catalog = Catalog {
        entries: Vec::new(),
        by_qualified: HashMap::new(),
        by_name: HashMap::new(),
    };
    for t in &set.tables {
        catalog.add(
            t.schema.clone(),
            t.name.clone(),
            "table",
            t.columns.iter().map(|c| c.name.clone()).collect(),
            String::new(),
            String::new(),
        );
    }
    for v in &set.views {
        // Columns are filled in by `expand_view_columns` as views resolve.
        catalog.add(
            v.schema.clone(),
            v.name.clone(),
            "view",
            Vec::new(),
            String::new(),
            String::new(),
        );
    }
    for s in &set.synonyms {
        catalog.add(
            s.schema.clone(),
            s.name.clone(),
            "synonym",
            Vec::new(),
            s.target_schema.clone(),
            s.target_name.clone(),
        );
    }
    catalog
}

/// Resolve every view's columns with provenance, in dependency order, feeding
/// resolved columns back so a later view can expand `earlierview.*`.
fn expand_view_columns(set: &mut DescriptionSet, rank: &HashMap<String, usize>) {
    if set.views.is_empty() {
        return;
    }
    let mut catalog = build_catalog(set);
    let mut view_order: Vec<usize> = (0..set.views.len()).collect();
    view_order.sort_by_key(|&i| {
        let v = &set.views[i];
        rank.get(&format!("{}.{}", v.schema, v.name).to_lowercase())
            .copied()
            .unwrap_or(usize::MAX)
    });
    for &i in &view_order {
        let (schema, name) = {
            let v = &set.views[i];
            (v.schema.clone(), v.name.clone())
        };
        let resolved = resolve_view_columns(&set.views[i], &catalog);
        set.views[i].columns = resolved;
        let key = (schema.to_lowercase(), name.to_lowercase());
        if let Some(&idx) = catalog.by_qualified.get(&key) {
            catalog.entries[idx].columns = set.views[i]
                .columns
                .iter()
                .map(|c| c.name.clone())
                .collect();
        }
    }
}

/// Run the offline view-provenance resolver over a description set whose
/// views already carry raw server bodies (catalog extraction), so
/// alias-expanded view columns and their sources are recorded.
pub(crate) fn resolve_view_provenance(set: &mut DescriptionSet) {
    let rank = rank_objects(set);
    expand_view_columns(set, &rank);
}

/// Resolve one view's SELECT list into ordered columns with provenance. If the
/// body cannot be parsed, the view keeps its verbatim body and empty columns
/// (never invented).
fn resolve_view_columns(view: &ViewDescription, catalog: &Catalog) -> Vec<ViewColumn> {
    let stmts = match Parser::parse_sql(&MsSqlDialect {}, &view.body) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let Some(Statement::CreateView(cv)) = stmts.first() else {
        return Vec::new();
    };
    let select = match cv.query.body.as_ref() {
        SetExpr::Select(s) => s,
        _ => return Vec::new(),
    };
    let alias_map = build_alias_map(select, catalog);
    let mut out: Vec<ViewColumn> = Vec::new();
    for item in &select.projection {
        resolve_select_item(item, &alias_map, select, &mut out);
    }
    out
}

fn build_alias_map(select: &Select, catalog: &Catalog) -> HashMap<String, Resolved> {
    let mut map: HashMap<String, Resolved> = HashMap::new();
    let mut add = |factor: &TableFactor| {
        if let TableFactor::Table { name, alias, .. } = factor {
            let parts: Vec<String> = name
                .0
                .iter()
                .filter_map(|p| match p {
                    ObjectNamePart::Identifier(id) => Some(id.value.clone()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                return;
            }
            let obj = parts.last().cloned().unwrap_or_default();
            let schema: Option<String> = if parts.len() >= 2 {
                Some(parts[parts.len() - 2].clone())
            } else {
                None
            };
            let alias_name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_else(|| obj.clone());
            let resolved = match catalog.lookup(schema.as_deref(), &obj) {
                Some(idx) => follow(idx, catalog),
                None => Resolved {
                    schema: schema.unwrap_or_default(),
                    object: obj.clone(),
                    kind: String::new(),
                    columns: Vec::new(),
                },
            };
            map.insert(alias_name.to_lowercase(), resolved);
        }
    };
    for twj in &select.from {
        add(&twj.relation);
        for j in &twj.joins {
            add(&j.relation);
        }
    }
    map
}

fn resolve_select_item(
    item: &SelectItem,
    alias_map: &HashMap<String, Resolved>,
    select: &Select,
    out: &mut Vec<ViewColumn>,
) {
    match item {
        SelectItem::Wildcard(_) => match single_source(alias_map, select) {
            Some(r) => expand_star(&r, out),
            None => out.push(ViewColumn {
                name: "*".to_string(),
                ..ViewColumn::default()
            }),
        },
        SelectItem::QualifiedWildcard(kind, _) => {
            let qualifier: Option<String> = match kind {
                SelectItemQualifiedWildcardKind::ObjectName(o) => {
                    let parts: Vec<String> =
                        o.0.iter()
                            .filter_map(|p| match p {
                                ObjectNamePart::Identifier(id) => Some(id.value.clone()),
                                _ => None,
                            })
                            .collect();
                    parts.last().cloned()
                }
                SelectItemQualifiedWildcardKind::Expr(Expr::Identifier(id)) => {
                    Some(id.value.clone())
                }
                SelectItemQualifiedWildcardKind::Expr(Expr::CompoundIdentifier(v)) => {
                    v.last().map(|i| i.value.clone())
                }
                _ => None,
            };
            match qualifier {
                Some(q) => {
                    if let Some(r) = alias_map.get(&q.to_lowercase())
                        && (r.kind == "table" || r.kind == "view")
                        && !r.columns.is_empty()
                    {
                        expand_star(r, out);
                        return;
                    }
                    out.push(ViewColumn {
                        name: format!("{q}.*"),
                        ..ViewColumn::default()
                    });
                }
                None => out.push(ViewColumn {
                    name: "*".to_string(),
                    ..ViewColumn::default()
                }),
            }
        }
        SelectItem::ExprWithAlias { expr, alias } => {
            let mut base: Vec<ViewColumn> = Vec::new();
            resolve_expr(expr, alias_map, &mut base);
            let mut vc = base.pop().unwrap_or_default();
            vc.name = alias.value.clone();
            out.push(vc);
        }
        SelectItem::UnnamedExpr(expr) => resolve_expr(expr, alias_map, out),
        SelectItem::ExprWithAliases { aliases, .. } => {
            for a in aliases {
                out.push(ViewColumn {
                    name: a.value.clone(),
                    ..ViewColumn::default()
                });
            }
        }
    }
}

fn resolve_expr(expr: &Expr, alias_map: &HashMap<String, Resolved>, out: &mut Vec<ViewColumn>) {
    match expr {
        Expr::Identifier(id) => out.push(column_provenance(&id.value, None, alias_map)),
        Expr::CompoundIdentifier(parts) => {
            let values: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
            let col = values.last().cloned().unwrap_or_default();
            let table = if values.len() >= 2 {
                Some(values[values.len() - 2].clone())
            } else {
                None
            };
            out.push(column_provenance(&col, table.as_deref(), alias_map));
        }
        // Unnameable expression without an alias: dropped, never invented.
        _ => {}
    }
}

fn column_provenance(
    name: &str,
    table: Option<&str>,
    alias_map: &HashMap<String, Resolved>,
) -> ViewColumn {
    if let Some(t) = table {
        if let Some(r) = alias_map.get(&t.to_lowercase())
            && !r.kind.is_empty()
        {
            return ViewColumn {
                name: name.to_string(),
                source_schema: r.schema.clone(),
                source_object: r.object.clone(),
                source_column: name.to_string(),
                source_kind: r.kind.clone(),
                ..ViewColumn::default()
            };
        }
        return ViewColumn {
            name: name.to_string(),
            ..ViewColumn::default()
        };
    }
    // Unqualified column with exactly one resolvable source owning it.
    let sources: Vec<&Resolved> = alias_map
        .values()
        .filter(|r| {
            (r.kind == "table" || r.kind == "view")
                && r.columns.iter().any(|c| c.eq_ignore_ascii_case(name))
        })
        .collect();
    if sources.len() == 1 {
        let r = sources[0];
        return ViewColumn {
            name: name.to_string(),
            source_schema: r.schema.clone(),
            source_object: r.object.clone(),
            source_column: name.to_string(),
            source_kind: r.kind.clone(),
            ..ViewColumn::default()
        };
    }
    ViewColumn {
        name: name.to_string(),
        ..ViewColumn::default()
    }
}

/// The sole resolvable table/view source when there are no joins.
fn single_source(alias_map: &HashMap<String, Resolved>, select: &Select) -> Option<Resolved> {
    if select.from.iter().any(|t| !t.joins.is_empty()) {
        return None;
    }
    let mut it = alias_map
        .values()
        .filter(|r| r.kind == "table" || r.kind == "view");
    let first = it.next()?;
    if it.next().is_some() {
        None
    } else {
        Some(first.clone())
    }
}

fn expand_star(r: &Resolved, out: &mut Vec<ViewColumn>) {
    for col in &r.columns {
        out.push(ViewColumn {
            name: col.clone(),
            source_schema: r.schema.clone(),
            source_object: r.object.clone(),
            source_column: col.clone(),
            source_kind: r.kind.clone(),
            ..ViewColumn::default()
        });
    }
}

// ---------------------------------------------------------------------------
// Dependency ordering
// ---------------------------------------------------------------------------

struct DepNode {
    qn: String,
    refs: Vec<String>,
}

/// Topological rank of every object: dependencies before dependents; nodes are
/// seeded in kind tiers (tables, types, synonyms, indexes, views, procedures,
/// functions) so independent objects still come out tables/types first.
pub(crate) fn rank_objects(set: &DescriptionSet) -> HashMap<String, usize> {
    let mut nodes: Vec<DepNode> = Vec::new();
    let push = |nodes: &mut Vec<DepNode>, qn: String, refs: Vec<String>| {
        nodes.push(DepNode {
            qn: qn.to_lowercase(),
            refs: refs.into_iter().map(|r| r.to_lowercase()).collect(),
        });
    };
    for t in &set.tables {
        push(
            &mut nodes,
            format!("{}.{}", t.schema, t.name),
            t.dependencies_references.clone(),
        );
    }
    for ty in &set.types {
        let qn = match ty {
            TypeDescription::Alias(a) => format!("{}.{}", a.schema, a.name),
            TypeDescription::Table(t) => format!("{}.{}", t.schema, t.name),
        };
        push(&mut nodes, qn, Vec::new());
    }
    for s in &set.synonyms {
        push(
            &mut nodes,
            format!("{}.{}", s.schema, s.name),
            s.dependencies_references.clone(),
        );
    }
    for i in &set.indexes {
        push(
            &mut nodes,
            format!("{}.{}", i.schema, i.name),
            i.dependencies_references.clone(),
        );
    }
    for v in &set.views {
        push(
            &mut nodes,
            format!("{}.{}", v.schema, v.name),
            v.dependencies_references.clone(),
        );
    }
    for p in &set.procedures {
        push(
            &mut nodes,
            format!("{}.{}", p.schema, p.name),
            p.dependencies_references.clone(),
        );
    }
    for f in &set.functions {
        push(
            &mut nodes,
            format!("{}.{}", f.schema, f.name),
            f.dependencies_references.clone(),
        );
    }

    // Kahn's algorithm, deterministic by insertion order.
    let qn_index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.qn.as_str(), i))
        .collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut indegree = vec![0usize; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        for r in &n.refs {
            if let Some(&j) = qn_index.get(r.as_str())
                && j != i
            {
                dependents[j].push(i);
                indegree[i] += 1;
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..nodes.len()).filter(|&i| indegree[i] == 0).collect();
    let mut order: Vec<usize> = Vec::new();
    while let Some(&i) = ready.iter().next() {
        ready.remove(&i);
        order.push(i);
        for &d in &dependents[i] {
            indegree[d] -= 1;
            if indegree[d] == 0 {
                ready.insert(d);
            }
        }
    }
    // Cycle leftovers appended in insertion order (best-effort, not an error).
    let mut pushed = vec![false; nodes.len()];
    for i in &order {
        pushed[*i] = true;
    }
    for (i, seen) in pushed.iter().enumerate() {
        if !seen {
            order.push(i);
        }
    }

    order
        .into_iter()
        .enumerate()
        .map(|(rank, i)| (nodes[i].qn.clone(), rank))
        .collect()
}

fn rank_of(rank: &HashMap<String, usize>, schema: &str, name: &str) -> usize {
    rank.get(&format!("{schema}.{name}").to_lowercase())
        .copied()
        .unwrap_or(usize::MAX)
}

/// Order each object bucket by its dependency rank so consumers iterating the
/// set see dependencies first (tables/types before views/procedures).
fn order_by_dependencies(set: &mut DescriptionSet, rank: &HashMap<String, usize>) {
    set.tables
        .sort_by_key(|t| rank_of(rank, &t.schema, &t.name));
    set.types.sort_by_key(|ty| match ty {
        TypeDescription::Alias(a) => rank_of(rank, &a.schema, &a.name),
        TypeDescription::Table(t) => rank_of(rank, &t.schema, &t.name),
    });
    set.synonyms
        .sort_by_key(|s| rank_of(rank, &s.schema, &s.name));
    set.indexes
        .sort_by_key(|i| rank_of(rank, &i.schema, &i.name));
    set.views.sort_by_key(|v| rank_of(rank, &v.schema, &v.name));
    set.procedures
        .sort_by_key(|p| rank_of(rank, &p.schema, &p.name));
    set.functions
        .sort_by_key(|f| rank_of(rank, &f.schema, &f.name));
}
