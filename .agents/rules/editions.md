# Editions and the `ee/` boundary

## Licences

One repository, two licences. Everything outside `ee/` is BUSL-1.1; `ee/` is the enterprise edition under `ee/LICENSE`, which adds a Competing Use restriction and requires a licence key for production use.

## Boundary

**Only `src/lib.rs` may assemble the enterprise overlay.** Other base modules contain no `cfg(feature = "enterprise")`, no `cfg(not(feature = "enterprise"))`, no `crate::ee`, no path into `ee/`, and no overlay names, queues, branches, or registrations, comments included.
Domain dependencies run from `ee/` into the base, not back.

`make edition-boundary-check` greps every other source module for overlay names, including comments and `cfg` features.
A real reference, through an alias or a path split over lines, also fails the community build, which has no `ee/`.
Both check-all targets and CI run both.

## Classification

Decide ownership and licence requirements separately.
Use `src/` for the baseline that both builds serve, and `ee/` for extensions and features that only the Enterprise build provides.
When EE extends a shared feature, keep its entry point and default behaviour in CE and replace the relevant behaviour at the composition seam.
When only EE provides a feature, add its routes and tools from `ee/`.
Billing, external SaaS integrations and rich UI belong to EE.
Using the user's credentials does not change ownership.
Ask the user before changing which build or licence state serves an existing feature.

## Composition

CE follows Loco's generated directory and file names.
When an overlay changes or extends the same functionality, its path under `ee/` mirrors the path under `src/`.
An enterprise-only feature does not require an empty counterpart in CE.
Fix the base API first, then adapt its overlay; temporary build failures during that change are not a reason to put edition branches into CE.

**`ee/` is a module of the application crate, not a package of its own.**
`src/lib.rs` declares it with `#[path = "../ee/mod.rs"]` behind the `enterprise` feature, and re-exports it through the inline `edition` module for existing callers.
The files stay at the repository root where `ee/LICENSE` scopes them while compiling into the same crate.
The workspace has two packages, `.` and `migration/`; `ee/` is not one, and there is one binary, `yorishiro`.


**There is one `Hooks` impl, in `src/app.rs`, re-exported as `yorishiro::App`.**
It keeps base behaviour in `src/app.rs` and takes overlay contributions from the `edition` module in `src/lib.rs`, using `RouteMounts` and `McpToolSet`.

The active contribution is `ee/app.rs` with the `enterprise` feature and the inline community module otherwise.
They expose identical functions, checked by both builds.
No wiring trait is needed for compile-time selection.
Runtime differences use traits in `shared_store`: `QueuePolicy`, `WorkerClassResolver`, `TenantPolicy`, `DocumentPolicy` and `TemplateSharing`, and `McpToolPolicy` on the MCP tool set.
An absent `DocumentPolicy` or `TemplateSharing` hides nothing from the document and shares no template.
A route that changes state although it arrives as a read method is declared with `Routes::add_write_on_read`.

The overlay calls base wiring directly, as when `ee/app.rs` uses `RouteMounts::guard_credentials` to rate-limit OAuth entry points.

A table keeps its module under `src/models/` even when only `ee/` uses it.
Every build needs an `ActiveModelBehavior` for each generated entity and a redacting `Debug` for entities with secrets.
Enterprise-specific behaviour lives in `ee/models/`.

`YorishiroError` is re-exported at the crate root (`pub use error::YorishiroError;`), so `ee/` code reaches it as `crate::YorishiroError`.

## Licence gate

`ee/controllers/middleware/edition.rs` verifies licence signatures against `ee/keys/licence-public.pem`.
Without an active licence an Enterprise build behaves like the CE build: no enterprise feature, setting or configuration applies.
`ee/app.rs` puts every enterprise route group behind `licence_gate`, and the `DocumentPolicy` in `ee/controllers/openapi/swagger.rs` leaves the `enterprise`-tagged operations out of the served OpenAPI document.
Every enterprise route builder that has MCP tools starts with `Routes::gated()`, and `McpToolPolicy::serves_gated` withholds the tools of those routes without a licence.
Anything else the overlay contributes (resolvers, queue policy, reindex strategy, MCP tools, initializers, tasks) asks `edition::is_active` each time it acts.
An invalid enterprise setting stops a licensed start only.

`LicenceState::is_active` compares `exp` against the current clock so enterprise access ends at expiry without a restart.

A missing, invalid or expired `YORISHIRO_LICENSE_KEY` does not stop an Enterprise start.
Stored enterprise data is kept and applies again once a licence is active.
Queued work and persisted worker targets are not rewritten; the job runs with the base behaviour.
Once the licence lapses, new work from every workspace targets shared compute, so a deployment serving only tenant or official targets then requires a shared worker.

| Capability | CE build | EE without a licence | EE with a licence |
|---|---|---|---|
| Shared REST and MCP operations | Available | Available | Available |
| Tenant cap on PostgreSQL | One tenant | One tenant | Configurable |
| Plan-based quotas and queue policy | Use base limits and queue policy | Use base limits and queue policy | Apply plan rules when enabled |
| Automatic embedding reindex | Check at startup and every minute by default | Same | Same |
| Workspace embedding override, entity columns, origin and schema forks, worker class | Absent | Gated; stored settings not applied | Available |
| Compute nodes, partitioned reindex, start objective | Absent | Gated | Available |
| Official template publishing, enterprise CLI tasks | Absent | Gated | Available |
| Marketplace, Stripe, OAuth | Absent | Gated | Available |
| Other tenants' community templates in the template library | Hidden | Hidden | Visible |

SQLite limits both builds to one tenant.
Raising the tenant cap lets anyone sign up a new tenant, and the cap applies only when a tenant is created, so existing tenants stay usable when it is lowered or the licence lapses.
Gated REST routes return 404 without a licence, and gated MCP tools are omitted from listings and cannot be called.
The one exception is `DELETE /api/workspace/embedding-provider`, which an EE build serves without a licence so a stored API key can always be removed.

Set `scheduler.jobs.reindex_scheduler.schedule` to change the UTC cron for automatic reindexing across all tenants and workspaces.
Provider changes can queue reindexes immediately, independent of this schedule.

Each workspace records the endpoint its vectors came from, with `NULL` meaning the deployment's.
A lapse or renewal can change the endpoint in effect without changing the model, dimensions or document prefix.
Semantic search and embedding writes then refuse the workspace until the next `reindex_scheduler` run has reindexed it, which sends its documents to the endpoint now in effect.
The stored override is kept, and nothing is reindexed when it names the deployment's endpoint.
Changing `settings.embedding.base_url` alone does not reindex workspaces that use the deployment's provider.
Stripe and OAuth SSO are EE-only and require their own configuration in addition to an active licence: Stripe in the deployment settings, SSO as each tenant's identity provider.
The Stripe webhook verifies its signature.
Without OAuth login, users need password credentials for `POST /auth/login`.

## Config file

This application resolves `config/{environment}.yaml` and reads the licence from `initializers.licence_key`.
Shipped configurations interpolate `YORISHIRO_LICENSE_KEY` into that field.
Runtime verification consumes the resolved configuration, not the environment.
