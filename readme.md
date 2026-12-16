# init

/skill:brainstorming 
based on the design spec and overall project structure and function in @C:\repos\tsql-util-tool-source , to create a migration plan for rewriting the whole project in rust; and I expect the new util-tool may have following thrid party cratess for better process:
     - `serde` related (may include serde-json , serde-yaml, serde-toml;)
     - sql linter and formater that support most of sql like syntex, e.g. `sqruff`, `tree-sitter`
     - sql executor, e.g. sqlx
     - tokio multi-thread
     - polars with data read/write , with support parquet, csv, excel and json
     - CLI (clap)
     - TUI (ratatui.rs), for current all exist command in orginal cli, and manage the migration versioning and template generate
     - better stragrgy and file composing for sql migration : data migration should include `if data not exit then insert, else update the keyed data to set value`, and versioning in the header comment with developer info
