# Knowledge

## Repository overview

Yorishiro uses [Loco](https://loco.rs). See `Cargo.toml` for the pinned version.

## Repository layout

Root crate + `migration/` crate + `ee/` module, assembled in `src/lib.rs`.
`ee/` is an overlay on `src/`: it mirrors CE's folder hierarchy and file names, so a CE path tells you where its enterprise counterpart lives.
CE therefore follows Loco's generator layout exactly; a directory Loco does not generate needs a written reason below.

| Path | Role |
|---|---|
| `src/controllers/` | REST and MCP handlers, request middleware, and extractors |
| `src/tasks/` | CLI commands |
| `src/dtos/` | Request and response types (`dtos/<domain>.rs`) |
| `src/models/` | Table modules, generated entities, and cross-table operations |
| `src/workers/` | Background jobs and runtime routing |
| `src/initializers/` | Process-lifetime wiring |
| `src/data/` | Typed settings and static data |
| `src/services/` | External clients only, such as embedding providers |
| `src/app.rs` | The single Loco `Hooks` implementation for `App`, and edition-neutral wiring |
| `src/lib.rs` | Crate assembly, including the edition seam that selects what `src/app.rs` contributes |
| `.github/packaging/` | Package definitions, service units, install hooks, and checks |

Every entry point (REST, MCP, CLI) authenticates, parses input, calls model operations, and renders.
None of them owns domain logic or builds ordinary queries.

### Edition boundary

`src/` is the community base; only `src/lib.rs` assembles the enterprise overlay.
Follow the [edition rules](.agents/rules/editions.md) when changing base or overlay wiring.

The base still names a few things only the overlay uses, because they belong to the shared schema and to stored data, not to behaviour:
- the table modules for overlay-only tables (see Model ownership);
- the `Action` names in `models/iam/policy.rs`: a policy document is stored data, and a tenant that changes edition must still parse every statement it holds;
- deletion blockers and schema fork reference checks, which read the fork tables so referential integrity holds in every build;
- tenant retirement, which deletes the rows of every tenant-scoped table in the schema, including the schema-fork tables, so a retired tenant leaves nothing behind.

None of these is a branch: the base never calls into the overlay for them.

### Model ownership

`src/models/mod.rs` groups the table modules by domain; look a table up there first.
`src/models/iam/access.rs` owns cross-table authorization decisions shared by REST, MCP, CLI and other model callers.
Credential verification and table persistence remain in their table-owned models; access is not a repository or external service layer.

Cross-table IAM operations live under `src/models/iam/`, and the shared JSONL import and export format lives under `src/models/transfer/`.

- One table has one application-owned extension at `src/models/<table>.rs`, matching Loco's generator layout.
- Regenerate `src/models/_entities/` with `make entities`; never edit it by hand.
- Finders and table-owned persistence live in that table's extension module. Do not add a repository layer.
- `src/models/mod.rs` is the module entry point; keep domain logic out of it.
- A large model may keep private implementation modules under `src/models/<table>/`, declared by `src/models/<table>.rs`.
- Do not add `#[path]` bridges or zero-byte generator sentinels.
- Adding a table means writing a migration under `migration/src/`, running `make entities`, and adding `src/models/<table>.rs` when business logic is needed.

### Not a model

- `migration/src/` and `src/db.rs` are database concerns, not model concerns. They stay outside `models/`.
- `src/data/templates.rs` embeds the official templates from `src/templates/*.json`.
- `Hooks::seed` loads the templates into the Official tenant's template library. On PostgreSQL, Enterprise startup also publishes them as marketplace versions.
- `src/db.rs` handles connection pooling and session primitives (`SET ROLE`, `RESET`, `set_config`); the two pools are described under Architecture.

### Raw SQL

SeaORM is the default. Raw SQL requires an explicit reason:
- JSONB containment (`data @> filter`)
- Vector similarity search with pgvector or sqlite-vec
- Advisory locks
- Query shapes that SeaORM cannot express without obscuring their semantics
- Writes whose correctness depends on executing as a single statement
- Measured performance requirements documented beside the query

Examples:
- `src/db.rs`: connection primitives (`SET ROLE`, `RESET`, advisory locks)
- `src/models/access_keys/authenticate.rs`: `authenticate_access_key($1)`, a SECURITY DEFINER function that bypasses RLS
- `src/models/search/` and `src/models/entity_embeddings/`: vector search and index operations

### MCP placement

MCP is an entry point, so it is a controller: `src/controllers/mcp/` holds `server.rs` (`YorishiroMcpServer`), `policy.rs` (which tools a request may see), `authorize.rs` (bearer key authentication; the IAM policy authorizes each call), `rest.rs` (the bridge that turns a documented REST operation into a tool), and, in `mod.rs`, the router composition and transport mount.
A tool is declared on its REST operation with `document_tool`; a payload the bridge cannot express as JSON (raw JSON Lines) stays hand-written, as in `export.rs` and `import.rs`.
Each tool authenticates, parses its arguments, calls a model operation, and renders a tool result, exactly like a REST handler.

## Architecture

- Loco + SeaORM + sea-query
- Two connection pools: `identity` (control plane, migration-role) and `tenant` (RLS-scoped). See `src/db.rs`.
- Entity API is the default path for reads and writes.

## Database backends

- SQLite supports a single tenant without RLS.
- `src/db.rs::require_min_sqlite_connections` requires at least two connections.
- Vector search uses sqlite-vec (BLOB storage).
- Models create ids and timestamps on both backends through `db::new_id`, `db::ordered_id` and `db::stamped_*`; no database default or trigger supplies them.
- The embedding sync token and the template origin detach are application code, not triggers.
- The embedding column lives in `entity_embeddings` on both backends, with a `(workspace_id, entity_id)` primary key.
- PostgreSQL uses 64 workspace hash partitions, tenant RLS, and scheduled workspace-specific HNSW promotion starting at 2,000 vectors.
- Each promoted workspace has one partial pgvector HNSW index: up to 2,000 dimensions on `embedding::vector(N)`, 2,001 through 4,000 on the normalized `halfvec(N)`, and 4,001 through 4,096 on the normalized first 4,000 dimensions as `halfvec(4000)`.
- The `embedding_index_maintenance` scheduler job builds and retires the workspace indexes.
- Both backends rank by cosine distance and return at most 1,000 candidates. SQLite finds them by exact scan. PostgreSQL HNSW can select a different set, which search reranks using the original full-precision vectors.

### Database-owned behaviour

PostgreSQL owns RLS policies, per-table grants, `authenticate_access_key`, partitions, and fork read functions.
Both backends enforce fork integrity with composite foreign keys.

### Schema and entity versions

`schema_bodies` owns stable schema identity and the counter that prevents reuse of deleted version numbers. `schema_schemas` stores individual versions.
Entities and schema forks refer to exact schema versions. Workspace versioning controls entity snapshots in `entity_versions`.
Marketplace versions store historical source identifiers independently of the source schema's lifetime.

### Migration helpers (`migration/src/helpers.rs`)

- `use_transaction()` forces a transaction on every backend.
- `uuid_pk(manager)` is the `id` column: `UUID PRIMARY KEY` on PG, `BLOB PRIMARY KEY` on SQLite, with no default.
- `uuid_col(manager, name)` is `UUID` on PG, `BLOB` on SQLite.
- `json_col(manager, name)` is `JSONB` on PG, `TEXT` on SQLite.
- `ts_tz_col(manager, name)` is `TIMESTAMPTZ` on PG, `TEXT` on SQLite.
- `created_at(manager)` and `timestamps(manager)` build the application-stamped timestamp columns, without defaults.
- `enable_rls_with_policy()` enables RLS with a strict or lenient policy. No-op on SQLite.
- `grant()` is a per-table GRANT to `yorishiro_app`. No-op on SQLite.
- `pg_only(sql)` runs PostgreSQL-only raw SQL.
- `sqlite_only(sql)` runs SQLite-only raw SQL.
- `by_backend(manager, postgres, sqlite)` picks a value per backend.

## Error handling

- `YorishiroError` is the primary error type. Use `.internal()` for conversion.
- `YorishiroError::not_found()` for NotFound construction.
- `ResultExt` trait provides `.internal()` which wraps into `YorishiroError::Internal`.
- `into_http_parts()` converts errors to HTTP response components.

## Imports

- `use axum::http::StatusCode;` (never fully-qualified).
- Group order: std → external → workspace → crate-internal.

## Rules

Read and follow the applicable rule files before making changes:

- [Glossary](.agents/rules/glossary.md): use when naming domain concepts or writing API and user-facing text.
- [Editions](.agents/rules/editions.md): edition boundaries, licensing, and overlay wiring.
- [Testing](.agents/rules/testing.md): test commands, backend requirements, and request teardown.
- [Git workflow](.agents/rules/git-workflow.md): branches, PRs, CI checks, and releases.
- [Prose](.agents/rules/prose.md): Markdown, comments, commit messages, and PR text.

For every Rust or Rust build configuration change, follow the rust-analyzer diagnostic check in [Testing](.agents/rules/testing.md#lints-and-rust-analyzer).
