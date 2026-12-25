# Contributing

User documentation: [English and Japanese wiki](https://yorishiro-ai.github.io/wiki/).
The repository layout, model ownership and the edition boundary are in [AGENTS.md](AGENTS.md).

## Database pools

Database connection pools are unrelated to worker pools and the queue.
On PostgreSQL, `AppContext.db` and `DbHandle.identity` share the migration-role pool; `TenantDb` is the separate RLS pool that sets `ROLE yorishiro_app`.
The Loco queue provider owns another independent pool.
SQLite has no `DbHandle`; it uses `AppContext.db` plus the queue provider's separate SQLite pool.

Pool limits and timeouts live in `config/production.yaml` and `config/test.yaml`; CI supplies its overrides in `.github/workflows/ci.yml`.
These limits apply per independent pool, so aggregate database connections are the sum of the pools a process creates.

## Tests

Run the local development stack with `docker compose -f dev/docker-compose.yaml up --build`.
The Makefile starts only test dependencies from `tests/docker-compose.yaml` when using the default local URLs.
The separate `docker-compose.yaml` deploys published images and requires a release `TAG` and a production `DATABASE_URL`.

Use `make test-postgres` or `make test-sqlite` to run the suite against either backend; `EDITION=ce` selects the community edition.
See the [testing guide](.agents/rules/testing.md) for database requirements, request teardown, and licence checks.

Stripe tests run in the ordinary EE suite, install their own test licence state and require no Stripe account.

## Editor diagnostics

`make analyzer` runs the same strict Enterprise Clippy check as CI.
VS Code and Zed load the repository's check-on-save settings automatically.
For other editors, use the rust-analyzer initialization options in [`.zed/settings.json`](.zed/settings.json).
Rust-analyzer 1.100.0 reads local diagnostic settings from `rust-analyzer.toml`, but takes check-on-save settings from the editor.

## Before you push

Linux builds use the repository `.cargo/config.toml`, which requires `mold`.
Install it, and `uv` for the Python checks, before running Cargo locally.
Run `make -j2 build-ce build-ee` to build both editions concurrently.
Make writes the CE binary under `target/debug` and the EE binary under `target/ee/debug` by default.
Set `CARGO_TARGET_DIR` or `CARGO_EE_TARGET_DIR` to override either output location.
Run `make docker-image EDITION=ce` for one local image, or `make docker-release` to package the release binaries in `dist-binary/ce` and `dist-binary/ee` into both release images with Bake.

```console
$ make check-all
$ make check-all-ee
```

## Official templates

The templates in `src/templates/` follow one naming form.

- The `name` is lowercase ASCII letters and digits in words joined by single hyphens, matching `^[a-z0-9]+(-[a-z0-9]+)*$`, such as `general-notes`.
- The file is named after it, as `<name>.json`.
- The library title of an official template is its `name`.
- The `description` is preferably one short English sentence.

`tests/data/templates.rs` checks the name and the file name.
This form applies to official templates only, and a tenant's own templates keep any title and any non-blank definition name.

## Git workflow

Branch from `develop`.
For an independent change, open a single pull request against `develop`.
For dependent changes in this repository, prefer a [stack of small pull requests](https://docs.github.com/en/pull-requests/get-started/about-stacked-prs).
GitHub does not support cross-fork stacks, so a regular pull request from a fork is welcome.
See the [Git workflow](.agents/rules/git-workflow.md) for CI and merge rules.
Manage user documentation separately in the [wiki repository](https://github.com/yorishiro-ai/wiki).

## Release recovery

If publishing fails after the workflow pushes the release tag, address the cause and rerun the failed jobs from the original Actions run while its artifacts are available.
The publish job resumes image and release publication only if the tag points to the verified commit.
A rerun reuses the original artifacts, image digests, and workflow revision, so changes after dispatch do not apply.
