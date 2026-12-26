//! The annotation-only SQL draft: the user's comment-block format over
//! the scoped change records, with stable numbered blocks, source/target
//! field values and routine line hunks, framed by the standard
//! `-- migrate:up` / `-- migrate:down` markers.
//!
//! Block format:
//!
//! ```sql
//! -- 0001 [dbo.table1][AccountCode]
//! ---- [source] :
//! ----    name = "AccountCode"
//! ----    data_type = "nvarchar(20)"
//! ----    nullable = false
//! ---- [target] :
//! ----    name = "AccountCode"
//! ----    data_type = "nvarchar(25)"
//! ----    nullable = true
//! -- 0002 [dbo.procedure][usp_r]
//! ---- line 12:
//! ---- - select * from table_a;
//! ---- + select id from table_a;
//! ```
//!
//! Every annotation line goes through [`comment_line`], so snapshot text
//! (procedure bodies, object names) can never inject a `GO` batch, a
//! `-- migrate:*` section marker, a SQLCMD token or a manual marker into
//! executable batches. With empty SQL maps the draft is annotation-only
//! and parses as a migration with a comment-only up section.

use std::collections::BTreeMap;

use crate::diff::{ChangeRecord, HunkLine};

use super::{ReportContext, ScopedDiff, detail_fields};

/// One numbered annotation block: the change id plus its ready-to-emit
/// comment lines (each already `--`/`----` prefixed and neutralized).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftBlock {
    pub change_id: String,
    /// Complete comment lines, in order.
    pub header: Vec<String>,
}

/// The draft skeleton: up blocks in record order, down blocks reversed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSkeleton {
    pub up: Vec<DraftBlock>,
    pub down: Vec<DraftBlock>,
}

/// Neutralize snapshot-derived `text` so it is inert inside a comment:
/// one physical line (an embedded line break would drop the comment
/// prefix on the continuation), `$(` broken up (it would trip the
/// whole-file SQLCMD scan when the finished draft is published) and a
/// leading sqlcmd `:r` directive spaced apart. `GO`, `-- migrate:*` and
/// manual markers are made inert by the `---- ` comment prefix
/// [`comment_line`] adds.
pub(crate) fn neutralize(text: &str) -> String {
    let flat = text
        .replace("\r\n", " ")
        .replace('\r', " ")
        .replace('\n', " ");
    let flat = flat.replace("$(", "$ (");
    let trimmed = flat.trim_start();
    if let Some(head) = trimmed.get(..2)
        && head.eq_ignore_ascii_case(":r")
        && (trimmed.len() == 2 || trimmed[2..].starts_with(' '))
    {
        let lead = &flat[..flat.len() - trimmed.len()];
        return format!("{lead}: r{}", &trimmed[2..]);
    }
    flat
}

/// One neutralized draft annotation line: `---- ` plus the text.
pub fn comment_line(text: &str) -> String {
    format!("---- {}", neutralize(text))
}

/// The two bracket parts of a block header: `[<container>][<leaf>]`.
/// Columns and indexes carry their owning table as the container
/// (`[dbo.table1][AccountCode]`); every other kind carries
/// `<schema>.<kind>` (`[dbo.procedure][usp_r]`).
fn brackets(record: &ChangeRecord) -> (String, String) {
    let leaf = record
        .object
        .rsplit('.')
        .next()
        .unwrap_or(&record.object)
        .to_string();
    let container = match &record.parent {
        Some(parent) => parent.clone(),
        None => format!(
            "{}.{}",
            record.object.split('.').next().unwrap_or("dbo"),
            record.kind.as_str()
        ),
    };
    (container, leaf)
}

/// The `-- 0001 [dbo.table1][AccountCode]` header line of a block.
fn block_header_line(record: &ChangeRecord) -> String {
    let (container, leaf) = brackets(record);
    format!(
        "-- {} [{}][{}]",
        record.id,
        neutralize(&container),
        neutralize(&leaf)
    )
}

/// Build one draft block for a change record: the header line, then
/// either the routine line hunks (when present) or the `[source]` /
/// `[target]` field sections.
fn block_of(record: &ChangeRecord) -> DraftBlock {
    let mut header = Vec::new();
    header.push(block_header_line(record));
    if !record.type_swap_dependents.is_empty() {
        header.push(comment_line(&format!(
            "dependents: {}",
            record.type_swap_dependents.join(", ")
        )));
    }
    if !record.hunks.is_empty() {
        for hunk in &record.hunks {
            header.push(comment_line(&format!("line {}:", hunk.before_start)));
            for line in &hunk.lines {
                let (tag, text) = match line {
                    HunkLine::Context(text) => (" ", text),
                    HunkLine::Removed(text) => ("-", text),
                    HunkLine::Added(text) => ("+", text),
                };
                header.push(comment_line(&format!("{tag} {text}")));
            }
        }
    } else {
        if let Some(before) = &record.before {
            header.push(comment_line("[source] :"));
            for (field, value) in detail_fields(before) {
                header.push(comment_line(&format!("   {field} = {value}")));
            }
        }
        if let Some(after) = &record.after {
            header.push(comment_line("[target] :"));
            for (field, value) in detail_fields(after) {
                header.push(comment_line(&format!("   {field} = {value}")));
            }
        }
    }
    DraftBlock {
        change_id: record.id.clone(),
        header,
    }
}

/// Build the draft skeleton from a scoped diff: up blocks in record
/// order, down blocks the same blocks reversed (the inverse undoes the
/// work in reverse order).
pub fn draft_skeleton(diff: &ScopedDiff) -> DraftSkeleton {
    let up: Vec<DraftBlock> = diff.records.iter().map(block_of).collect();
    let mut down = up.clone();
    down.reverse();
    DraftSkeleton { up, down }
}

/// Assemble the full draft text: the standard header
/// (version/author/engine/kind/rollback), `-- migrate:up` with the up
/// blocks in record order, `-- migrate:down` with the down blocks
/// reversed, and — when a SQL map carries an entry for a change id — the
/// rendered SQL for that change right after its annotation block. With
/// empty SQL maps the result is the annotation-only draft.
pub fn assemble_draft(
    ctx: &ReportContext,
    skeleton: &DraftSkeleton,
    up_sql: &BTreeMap<String, String>,
    down_sql: &BTreeMap<String, String>,
) -> String {
    let mut out = String::new();
    out.push_str(
        "-- Draft annotated by tsql-util (`migrate new`); finish the manual work, \
         then publish under a migration filename.\n",
    );
    out.push_str(&format!("-- version: {}\n", ctx.version));
    out.push_str(&format!("-- author: {}\n", ctx.author));
    out.push_str("-- engine: sqlserver\n");
    out.push_str("-- kind: schema\n");
    out.push_str("-- rollback: author the down section by hand (empty until then)\n");

    out.push_str("\n-- migrate:up\n");
    for block in &skeleton.up {
        push_block(&mut out, block, up_sql);
    }
    out.push_str("-- migrate:down\n");
    for block in &skeleton.down {
        push_block(&mut out, block, down_sql);
    }
    out
}

/// One block: annotation lines, then the rendered SQL for its change id
/// when present, then a blank separator line.
fn push_block(out: &mut String, block: &DraftBlock, sql: &BTreeMap<String, String>) {
    for line in &block.header {
        out.push_str(line);
        out.push('\n');
    }
    if let Some(rendered) = sql.get(&block.change_id)
        && !rendered.trim().is_empty()
    {
        out.push_str(rendered.trim());
        out.push('\n');
    }
    out.push('\n');
}
