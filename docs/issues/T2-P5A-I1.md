---
id: T2-P5A-I1
task: T2-P5A
title: ".env load silently aborts on unquoted values containing spaces (dotenvy)"
agent: builder
model: glm-5.3
effort: standard
created: 2026-12-16
---

# Issue T2-P5A-I1 — `.env` load silently aborts on unquoted values containing spaces

- Task: T2-P5A (Live CLI use cases: backup and restore)
- Status: open
- Filed: 2026-12-16
- Files affected: `src/usecases/live.rs` (`session_from_env`), `Cargo.toml` (dotenvy 0.15.7)

## Observed behavior

The `backup`/`restore` commands read `DATABASE_CONNECTION` via
`let _ = dotenvy::dotenv();` followed by `std::env::var("DATABASE_CONNECTION")`.

`dotenvy 0.15.7`'s `dotenv()` returns a parse error for a `.env` line whose
value contains a space and is NOT quoted, and it aborts loading the whole
file on that error. The `let _ =` discards the error, so no variables from
`.env` are set and the command reports the misleading error:

```
error: validation error: DATABASE_CONNECTION is not set (export it or add it to .env)
```

This is the failure mode for the most natural connection-string form a user
would paste into `.env` (unquoted, containing `User Id=...` with a space).

## Reproduction (run from a directory containing `.env`, `DATABASE_CONNECTION` unset)

| `.env` content | `tsql-util backup -o out` output | verdict |
| --- | --- | --- |
| `DATABASE_CONNECTION=x` | `connection string: missing Server` | loaded |
| `DATABASE_CONNECTION=UserId=sa` | `connection string: missing Server` | loaded |
| `DATABASE_CONNECTION=Server=x;Password=p` | `connection string: missing User Id` | loaded |
| `DATABASE_CONNECTION="User Id=sa;Password=p"` | `connection string: missing Server` | loaded (quoted) |
| `DATABASE_CONNECTION=User Id=sa` | `DATABASE_CONNECTION is not set` | **broken** |
| `DATABASE_CONNECTION=Server=h,1433;User Id=sa;Password=p` | `DATABASE_CONNECTION is not set` | **broken** |

Verified by running the built binary directly from the `.env` directory
(and from a native Windows path) — the bug is in dotenvy line parsing, not
in cwd/path discovery.

## Expected behavior (spec)

docs/tasks/T2/P5-A_live_cli_use_cases_backup_and_restore.mdx: credentials
come from "`DATABASE_CONNECTION` like the Python tool, or `.env`". A
`.env` line with an unquoted value containing spaces is accepted by
python-dotenv (the tool being ported), so such a file must load, or at
minimum the user must get the real reason it did not.

## Implementation state at time of filing (uncommitted working tree)

- `src/usecases/live.rs` — created (full backup/restore use cases).
- `src/usecases/mod.rs` — `pub mod live;` added.
- `src/cli.rs` — Backup/Restore subcommands + tokio runtime helper added.
- `Cargo.toml` / `Cargo.lock` — dotenvy 0.15.7 added.
- Verified passing: `cargo build` (no warnings in task files);
  `backup --help` and `restore --help` match the spec surface exactly;
  wrong-password / missing-env / malformed-string all exit 1 with no
  password or connection string in stderr; quoted `.env` values load.
- Not yet run: `cargo fmt --check`, `cargo clippy --all-targets
  --all-features`, `cargo test`, live round-trip. No commit was made.
