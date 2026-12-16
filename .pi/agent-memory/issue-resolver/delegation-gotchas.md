---
name: delegation-gotchas
description: Subagent launch and ledger quirks seen while resolving T2-P5A-I1
type: project
---
- Model "claude-opus-5" is not in the registry; use `opencode/claude-opus-5-5:high` for opus/high escalation.
- Builder must launch with `async: true` (foreground children can't load extension tools such as task_ledger/codegraph); wait with bg_wait. A "failed" status may only mean missing tools: check git log and the output file before rerunning.
- Binary name: target/debug/tsql-util-tool-v2.exe.
- When a fix task `supersedes` an original, rewrite downstream `depends_on` entries from the original id to the fix id, otherwise they become unclaimable.
- dotenvy 0.15.7 LineParse Display echoes the raw .env line (credential leak risk).
