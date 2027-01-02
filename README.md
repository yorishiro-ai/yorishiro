# Yorishiro (依り代)

**English** | [日本語](README.jp.md)

[![codecov](https://codecov.io/gh/yorishiro-ai/yorishiro/graph/badge.svg)](https://codecov.io/gh/yorishiro-ai/yorishiro) [![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/yorishiro-ai/yorishiro)

[Install](#get-started) · [Quick start](https://yorishiro-ai.github.io/wiki/installation/first-run/) · [Documentation](https://yorishiro-ai.github.io/wiki/) · [Releases](https://github.com/yorishiro-ai/yorishiro/releases)

**A knowledge store for AI agents, with schemas you define.**

Use [MCP tools](https://yorishiro-ai.github.io/wiki/reference/mcp-tools/) to define schemas, read and write entities, manage relations, and search by meaning.
Use [templates](https://yorishiro-ai.github.io/wiki/guides/templates/) as a starting point for schemas.
SQLite supports a [single tenant](https://yorishiro-ai.github.io/wiki/guides/sqlite/); PostgreSQL isolates tenants with row-level security.

---

## Get started

Run the server, embedding worker, application-jobs worker, and scheduler with Docker Compose.
Save a configuration from the [Docker Compose guide](https://yorishiro-ai.github.io/wiki/installation/docker-compose/) as `compose.yml` and replace the image's `<VERSION>` with the release tag you want to use.
Run this in the directory containing that file:

```bash
docker compose up -d
```

Connect to the running server at `http://localhost:5150`.
Follow the [first-run guide](https://yorishiro-ai.github.io/wiki/installation/first-run/) to create your first account and API key.

To change settings, write only those in `production.yaml`; [config/production.yaml](config/production.yaml) lists every default.
Packages read it from `/etc/yorishiro`.

For installation without Docker, see [packages](https://yorishiro-ai.github.io/wiki/installation/packages/) or [building from source](https://yorishiro-ai.github.io/wiki/installation/build/).

## Documentation

[Installation](https://yorishiro-ai.github.io/wiki/installation/) · [Configuration](https://yorishiro-ai.github.io/wiki/configuration/) · [Embeddings](https://yorishiro-ai.github.io/wiki/configuration/embedding/) · [Workers and queues](https://yorishiro-ai.github.io/wiki/configuration/workers-and-queues/) · [MCP tools](https://yorishiro-ai.github.io/wiki/reference/mcp-tools/)

## Audit trail

REST and MCP calls, background jobs and CLI tasks are recorded in `api_events`.
A call with no authenticated caller and no resolvable tenant goes to the server log only.
A tenant reads its own trail with `GET /api/api-events` or the `list_api_events` MCP tool.
An operator reads any trail, including rows of retired tenants, with `yorishiro task read_audit_events tenant_id:<uuid|none> [limit:<n>] [before:<api_event_id>]`.
Rows are kept for `settings.limits.audit_retention_days` (default 365, at least 1), after which `purge_audit_events` deletes them.
The application only appends and purges rows, but the trail is not tamper-proof: the application's migration role and a database administrator can change it.
Ship the rows elsewhere if you need evidence that survives them.

## Agent instructions

AI agents working on this repository should read [AGENTS.md](AGENTS.md) first.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for the development environment, tests, and checks before submitting changes.
See [dependency patches](patches/README.md) for local fixes.

## License

Licensed under the [Business Source License 1.1](LICENSE).
Self-hosting is permitted.
On 2030-07-14 this version converts to the GNU General Public License, Version 2.0 or later.
