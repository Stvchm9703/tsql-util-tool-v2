//! MiniJinja-based template renderer with safe output paths (port of the
//! Python `generate/renderer.py`).
//!
//! Engine: MiniJinja 3.1.0, configured for Jinja2 parity: strict undefined
//! (`UndefinedBehavior::Strict`), `keep_trailing_newline`, and the four
//! source filters `csharp_type`/`python_type`/`pascal_case`/`snake_case`
//! plus the `match` test. If a template uses a Jinja feature the renderer
//! does not support (unknown filter/test/function), the call fails with
//! `ToolError::Unsupported` naming it; undefined variables are errors.
//!
//! Every resolved output path is canonicalized against the canonicalized
//! output directory before anything is written: a path that would escape the
//! output directory aborts the whole run with `ToolError::PathEscape` and
//! nothing is written. Only generated files ending in `.sql` run through
//! `format_sql_or_original`; all other files are written untouched, and a
//! formatting fallback keeps the full original rendered `.sql` text.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use minijinja::syntax::SyntaxConfig;
use minijinja::value::Serde;
use minijinja::{Environment, Template, UndefinedBehavior, Value, context};
use regex::{NoExpand, Regex};

use crate::description::{DescriptionSet, Engine};
use crate::error::ToolError;
use crate::sql::format::format_sql_or_original;
use crate::template::context::build_context;

/// Plural context key -> per-object singular variable, in the Python
/// `_SINGULAR` iteration order: the first token found in a file name wins.
const KEY_PAIRS: [(&str, &str); 7] = [
    ("tables", "table"),
    ("views", "view"),
    ("procedures", "procedure"),
    ("functions", "function"),
    ("synonyms", "synonym"),
    ("indexes", "index"),
    ("types", "type"),
];

/// Per-object file-name token regexes: `\{\{\s*<singular>\.name\s*\}\}`
/// (whitespace tolerant around the whole token, Python parity).
static TOKENS: LazyLock<Vec<(&'static str, &'static str, Regex)>> = LazyLock::new(|| {
    KEY_PAIRS
        .iter()
        .map(|(plural, singular)| {
            let re = Regex::new(&format!(r"\{{\{{\s*{}\.\s*name\s*\}}\}}", singular))
                .expect("static token regex is valid");
            (*plural, *singular, re)
        })
        .collect()
});

// ---------------------------------------------------------------------------
// Type-mapping filters (port of renderer.py)
// ---------------------------------------------------------------------------

/// Base type name of a T-SQL type: everything before whitespace or `(`,
/// lowercased (`"NVARCHAR(255)"` -> `"nvarchar"`).
fn base_type(t: &str) -> String {
    t.trim()
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// `csharp_type` filter: T-SQL type -> C# type (`"INT"` -> `"int"`), unknown
/// types map to `"object"`.
pub fn filter_csharp_type(t: &str) -> String {
    match base_type(t).as_str() {
        "int" => "int",
        "bigint" => "long",
        "smallint" => "short",
        "tinyint" => "byte",
        "bit" => "bool",
        "float" => "double",
        "real" => "float",
        "decimal" | "numeric" | "money" | "smallmoney" => "decimal",
        "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "xml" => "string",
        "datetime" | "datetime2" => "DateTime",
        "date" => "DateOnly",
        "time" => "TimeOnly",
        "datetimeoffset" => "DateTimeOffset",
        "uniqueidentifier" => "Guid",
        "varbinary" | "binary" | "image" => "byte[]",
        _ => "object",
    }
    .to_string()
}

/// `python_type` filter: T-SQL type -> Python type (`"NVARCHAR(255)"` ->
/// `"str"`), unknown types map to `"Any"`.
pub fn filter_python_type(t: &str) -> String {
    match base_type(t).as_str() {
        "int" | "bigint" | "smallint" | "tinyint" => "int",
        "bit" => "bool",
        "float" | "real" => "float",
        "decimal" | "numeric" | "money" | "smallmoney" => "Decimal",
        "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "xml" => "str",
        "datetime" | "datetime2" | "datetimeoffset" => "datetime",
        "date" => "date",
        "time" => "time",
        "uniqueidentifier" => "UUID",
        "varbinary" | "binary" | "image" => "bytes",
        _ => "Any",
    }
    .to_string()
}

/// `pascal_case` filter: split on whitespace/underscore/hyphen and join with
/// each word capitalized (`"my_table"` -> `"MyTable"`).
pub fn filter_pascal_case(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    let mut out: String = first.to_uppercase().collect();
                    out.push_str(&chars.as_str().to_lowercase());
                    out
                }
                None => String::new(),
            }
        })
        .collect()
}

/// `snake_case` filter: insert `_` between camel-case boundaries and lowercase
/// (`"MyTable"` -> `"my_table"`, `"userId"` -> `"user_id"`).
pub fn filter_snake_case(s: &str) -> String {
    let acr = Regex::new(r"([A-Z]+)([A-Z][a-z])").expect("static regex is valid");
    let low = Regex::new(r"([a-z\d])([A-Z])").expect("static regex is valid");
    let s = acr.replace_all(s, "${1}_${2}");
    let s = low.replace_all(&s, "${1}_${2}");
    s.to_lowercase()
}

// ---------------------------------------------------------------------------
// Renderer environment
// ---------------------------------------------------------------------------

pub(crate) fn make_env(template_dir: &Path) -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    let syntax = SyntaxConfig::builder()
        .keep_trailing_newline(true)
        .build()
        .expect("default syntax config is valid");
    env.set_syntax(syntax);

    env.add_filter("csharp_type", |t: String| filter_csharp_type(&t));
    env.add_filter("python_type", |t: String| filter_python_type(&t));
    env.add_filter("pascal_case", |s: String| filter_pascal_case(&s));
    env.add_filter("snake_case", |s: String| filter_snake_case(&s));
    env.add_test("match", |value: &Value, pattern: &str| {
        let text = value
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string());
        Regex::new(pattern)
            .map(|re| re.is_match(&text))
            .unwrap_or(false)
    });

    // Loader for `{% include %}`/`{% extends %}`: resolve names to files
    // inside the template directory only, never above it.
    let root = template_dir.to_path_buf();
    env.set_loader(move |name| {
        if name.split(['/', '\\']).any(|p| p == "..") || Path::new(name).is_absolute() {
            return Ok(None);
        }
        match fs::read_to_string(root.join(name)) {
            Ok(source) => Ok(Some(source)),
            Err(_) => Ok(None),
        }
    });

    env
}

/// Map a MiniJinja error to a tool error; missing Jinja features are
/// `Unsupported` naming the feature, everything else is `Other`.
pub(crate) fn render_err(e: minijinja::Error) -> ToolError {
    use minijinja::ErrorKind;
    match e.kind() {
        ErrorKind::UnknownFilter | ErrorKind::UnknownTest | ErrorKind::UnknownFunction => {
            ToolError::Unsupported(format!("Jinja feature not supported by the renderer: {e}"))
        }
        _ => ToolError::Other(format!("template render error: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Safe output paths
// ---------------------------------------------------------------------------

/// Resolve `rel` under the canonical `root`: normalize `.`/`..` components
/// lexically and reject anything that escapes `root` (or names `root`
/// itself). Prefix/root-dir components inside `rel` (absolute paths) are also
/// rejected.
fn resolve_output(root: &Path, rel: &str) -> Result<PathBuf, ToolError> {
    let escape = || {
        ToolError::PathEscape(format!(
            "output path '{rel}' escapes output directory '{}'",
            root.display()
        ))
    };
    let mut stack: Vec<Component> = root.components().collect();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(c) => stack.push(Component::Normal(c)),
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(escape());
                }
            }
            Component::Prefix(_) | Component::RootDir => return Err(escape()),
        }
    }
    let path: PathBuf = stack.into_iter().collect();
    if !path.starts_with(root) || path == root {
        return Err(escape());
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Template walking
// ---------------------------------------------------------------------------

fn collect_j2(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_j2(&path, out)?;
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("j2"))
        {
            out.push(path);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------

/// Render every `.j2` file in `template_dir` against `set` into `output_dir`
/// and return the written output paths.
///
/// A template file name containing `{{ table.name }}` (or the view /
/// procedure / function / synonym / index / type equivalents) generates one
/// output file per object. Only generated files ending in `.sql` are
/// formatted via `format_sql_or_original` (fallback keeps the entire
/// original rendered text); all other files are written untouched. Any
/// resolved output path outside `output_dir` aborts with
/// `ToolError::PathEscape` before anything is written.
pub fn generate_templates(
    set: &DescriptionSet,
    template_dir: &Path,
    output_dir: &Path,
) -> Result<Vec<PathBuf>, ToolError> {
    let ctx = build_context(set);
    let engine = set.engine()?;
    let env = make_env(template_dir);
    let global = Value::from(Serde(&ctx));

    fs::create_dir_all(output_dir)?;
    let root = output_dir.canonicalize()?;

    let mut j2_paths = Vec::new();
    collect_j2(template_dir, &mut j2_paths)?;
    j2_paths.sort();

    // (dest, content) pairs are validated and rendered first and written
    // only afterwards, so a path escape never leaves a partial tree behind.
    let mut planned: Vec<(PathBuf, String)> = Vec::new();

    for path in &j2_paths {
        let rel = path.strip_prefix(template_dir).map_err(|_| {
            ToolError::Other(format!(
                "template path '{}' is outside the template directory",
                path.display()
            ))
        })?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let out_rel = if rel_str.to_ascii_lowercase().ends_with(".j2") {
            rel_str[..rel_str.len() - 3].to_string()
        } else {
            rel_str.clone()
        };
        let source = fs::read_to_string(path)?;
        let template = env
            .template_from_named_str(&rel_str, &source)
            .map_err(render_err)?;

        let matched = TOKENS.iter().find(|(_, _, re)| re.is_match(&rel_str));
        match matched {
            Some((plural, _, re)) => render_per_object(
                &mut planned,
                &template,
                &root,
                &out_rel,
                &ctx,
                &engine,
                plural,
                re,
                global.clone(),
            )?,
            None => {
                let dest = resolve_output(&root, &out_rel)?;
                let raw = template.render(global.clone()).map_err(render_err)?;
                let content = maybe_format(raw, &out_rel, &engine);
                planned.push((dest, content));
            }
        }
    }

    let written: Vec<PathBuf> = planned.iter().map(|(p, _)| p.clone()).collect();
    for (dest, content) in planned {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dest, content)?;
    }
    Ok(written)
}

/// Expand one per-object template: for every object of the plural kind,
/// substitute its name into the output file name, render with the object
/// exposed as the singular variable, and plan the (path-checked) output.
#[allow(clippy::too_many_arguments)]
fn render_per_object(
    planned: &mut Vec<(PathBuf, String)>,
    template: &Template,
    root: &Path,
    out_rel: &str,
    ctx: &crate::template::context::TemplateContext,
    engine: &Engine,
    plural: &str,
    re: &Regex,
    global: Value,
) -> Result<(), ToolError> {
    macro_rules! emit {
        ($singular:ident, $obj:expr) => {{
            let obj_name: String = $obj.name.clone();
            let obj_value = Value::from(Serde($obj));
            let file_rel = re
                .replace_all(out_rel, NoExpand(obj_name.as_str()))
                .into_owned();
            let dest = resolve_output(root, &file_rel)?;
            let raw = template
                .render(context! { $singular => obj_value, .. global.clone() })
                .map_err(render_err)?;
            let content = maybe_format(raw, &file_rel, engine);
            planned.push((dest, content));
        }};
    }

    match plural {
        "tables" => {
            for t in &ctx.tables {
                emit!(table, t);
            }
        }
        "views" => {
            for v in &ctx.views {
                emit!(view, v);
            }
        }
        "procedures" => {
            for p in &ctx.procedures {
                emit!(procedure, p);
            }
        }
        "functions" => {
            for f in &ctx.functions {
                emit!(function, f);
            }
        }
        "synonyms" => {
            for s in &ctx.synonyms {
                emit!(synonym, s);
            }
        }
        "indexes" => {
            for i in &ctx.indexes {
                emit!(index, i);
            }
        }
        "types" => {
            for t in &ctx.types {
                emit!(type, t);
            }
        }
        _ => {
            return Err(ToolError::Other(format!(
                "unknown per-object template kind '{plural}'"
            )));
        }
    }
    Ok(())
}

/// Format rendered text only when the generated file ends in `.sql`; other
/// files are returned untouched. A formatting fallback already keeps the
/// entire original text inside the `.sql` file.
fn maybe_format(raw: String, file_rel: &str, engine: &Engine) -> String {
    if file_rel.to_ascii_lowercase().ends_with(".sql") {
        match format_sql_or_original(&raw, engine) {
            Ok(formatted) => formatted.sql,
            // Never claim a successful fallback for an I/O-level failure
            // inside the formatter: keep the entire raw text instead.
            Err(_) => raw,
        }
    } else {
        raw
    }
}
