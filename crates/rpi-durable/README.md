# rpi-durable

**Experimental.** The API changes without notice between releases.

A port of the upstream `@earendil-works/pi-durable` package
(`packages/durable` @ `23b38e60` / v1.10.0): the durable task runtime —
storage stack, session kernel, harness/scheduler — plus the tool chain and the
local execution environment.

## Isolation

The crate is a workspace member but is **not part of the default CLI path**:
`crates/rpi` does not depend on `rpi-durable`, no default command is
registered, and the durable storage stack never reads or writes the host's
JSONL session store. Consumers build against it directly (the
`persist/resume` acceptance tests are the integration anchors).

## Storage migration and namespacing

Opening a version 1 SQLite storage migrates it through schema version 2 (the
`sleeping` task status) to version 3: indexed identities (`tasks.kind`,
`submissions.request_id`, `documents.kind` and `documents.key_value`) are stored
as plain text instead of JSON string literals. The v2 → v3 migration refuses a
legacy lone surrogate or NUL and leaves the database untouched. A migrated
database cannot be opened by an earlier rpi version, so keep a copy before
opening a valuable database. JSONL needs no migration and keeps reading
format 1 directories unchanged. Pass `SqliteStorageOptions::prefix` (or
`NodeSqliteStorageOptions::prefix`) to keep every durable table and index under
a validated namespace in a shared database; an invalid or reserved `sqlite_`
prefix fails before the database file is created.

## Layout

- `src/storage/` — Memory / JSONL / SQLite backends over the asynchronous
  SQLite facade, durable schema identifiers and the version 1 → 3 history.
- `src/chord/sqlite/` — portable SQLite driver interfaces, the generic
  migration runner and prefix validation (upstream v1.3+ location); the
  `storage::sqlite` entry points re-export the same names.
- `src/session/` — immutable entry stream, transactions, documents, forks,
  the storage-failure guard and the bound document cache.
- `src/harness/` — registry, scheduler, timers/wakeups, submissions/inbox,
  built-in generation/tool/compaction tasks, live task graph and telemetry.
- `src/codemode.rs` — durable code mode v3: host/sandbox contract,
  `pi.codemode.run`/`journal`, replay of nested calls, pending namespaces and
  nested-output truncation warnings; discovery/naming/ranking is shared with
  `rpi-codemode` (built without its default `sandbox` feature, zero wasmtime).
- `src/tool_search.rs` — deferred-tool discovery over
  `rpi_codemode::discovery::search_catalog`.
- `src/timers.rs` — host timers for the Session and Harness.
- `src/documents.rs` — typed document definitions and the required
  `checkpointWhen`.
- `src/tools/` — `read`, `write`, `edit`, `bash` (and `powershell`) over the
  execution environment.
- `src/env/` — portable `ExecutionEnv` surface: file system, shell, streaming
  decoders, line scanner, snapshot watcher, and the local `NodeExecutionEnv`.

## Verification

- `cargo test -p rpi-durable` — storage conformance (three backends), session
  and scheduler recovery, tool semantics, and the execution-environment
  conformance suite.
- `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo fmt --all -- --check`.