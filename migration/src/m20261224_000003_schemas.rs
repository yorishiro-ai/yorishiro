//! Baseline: the template library and marketplace, schema bodies and versions, and workspace schema forks.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{boolean, integer, small_integer, text, text_null};
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers::{
    self, CRUD, by_backend, created_at, grant, json_col, references, timestamps, ts_tz_col,
    uuid_col, uuid_pk, workspace_list_policy, workspace_rls,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(templates(manager)).await?;
        Box::pin(template_catalog(manager)).await?;
        Box::pin(schema_bodies(manager)).await?;
        Box::pin(schema_versions(manager)).await?;
        Box::pin(forks(manager)).await?;
        Box::pin(fork_heads(manager)).await?;
        Box::pin(fork_functions(manager)).await
    }
}

/// Deployed databases created this table with `tags` and `name` columns, whose names PostgreSQL keeps on their NOT NULL constraints.
/// It is created the same way and the two columns renamed.
async fn templates(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // SQLite cannot widen a check constraint, so it still refuses `unlisted`; the marketplace does too.
    let visibility = by_backend(
        manager,
        (
            "template_templates_visibility_check",
            "visibility IN ('tenant', 'unlisted', 'community')",
        ),
        ("", "visibility IN ('tenant', 'community')"),
    );
    let mut table = Table::create();
    table
        .table("template_templates")
        .col(uuid_pk(manager))
        .col(json_col(manager, "tags").not_null().default("[]"))
        .col(uuid_col(manager, "tenant_id").not_null())
        .col(text("name"))
        .col(text_null("description"))
        .col(json_col(manager, "definition").not_null())
        .col(text_null("locale"))
        .col(text("visibility").default("tenant"))
        .col(text_null("author"))
        .col(uuid_col(manager, "fork_of"))
        .col(uuid_col(manager, "created_by"));
    for timestamp in timestamps(manager) {
        table.col(timestamp);
    }
    table
        .col(json_col(manager, "resource_tags").not_null().default("{}"))
        .col(text_null("listing_description"))
        .col(json_col(manager, "listing_tags"));
    if manager.get_database_backend() == DbBackend::Sqlite {
        table.check(Expr::cust(visibility.1));
    } else {
        table.check((visibility.0, Expr::cust(visibility.1)));
    }
    for (column, target, on_delete) in [
        ("tenant_id", "tenant_tenants", ForeignKeyAction::NoAction),
        ("fork_of", "template_templates", ForeignKeyAction::SetNull),
        ("created_by", "user_users", ForeignKeyAction::SetNull),
    ] {
        table.foreign_key(&mut references(
            "template_templates",
            column,
            target,
            on_delete,
        ));
    }
    manager.create_table(table).await?;
    for (from, to) in [("tags", "categories"), ("name", "title")] {
        manager
            .alter_table(
                Table::alter()
                    .table("template_templates")
                    .rename_column(from, to)
                    .to_owned(),
            )
            .await?;
    }
    Ok(())
}

async fn template_catalog(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("template_versions")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "template_id").not_null())
                .col(integer("version"))
                .col(json_col(manager, "definition").not_null())
                .col(text_null("changelog"))
                .col(text("status").default("draft"))
                .col(uuid_col(manager, "created_by"))
                .col(created_at(manager))
                // The source is a historical identity, so deleting it neither clears these nor blocks.
                .col(uuid_col(manager, "source_schema_id"))
                .col(uuid_col(manager, "source_tenant_id"))
                .col(text_null("source_schema_name"))
                .check(Expr::cust("status IN ('draft', 'pre', 'stable')"))
                .index(
                    Index::create()
                        .name("template_versions_template_id_version_key")
                        .unique()
                        .col("template_id")
                        .col("version"),
                )
                .foreign_key(&mut references(
                    "template_versions",
                    "template_id",
                    "template_templates",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "template_versions",
                    "created_by",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .to_owned(),
        )
        .await?;

    let [review_created, review_updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("template_reviews")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "template_id").not_null())
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(small_integer("rating"))
                .col(text_null("comment"))
                .col(uuid_col(manager, "created_by"))
                .col(review_created)
                .col(review_updated)
                .check(Expr::cust("rating BETWEEN 1 AND 5"))
                .index(
                    Index::create()
                        .name("template_reviews_template_id_tenant_id_key")
                        .unique()
                        .col("template_id")
                        .col("tenant_id"),
                )
                .foreign_key(&mut references(
                    "template_reviews",
                    "template_id",
                    "template_templates",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "template_reviews",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "template_reviews",
                    "created_by",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .to_owned(),
        )
        .await
}

/// Row-level security, the workspace list policy and the grant of a schema table.
async fn isolate(manager: &SchemaManager<'_>, table: &str, policy: &str) -> Result<(), DbErr> {
    helpers::enable_rls_with_policy(
        manager,
        table,
        policy,
        "workspace_id",
        "app.current_workspace",
        true,
    )
    .await?;
    grant(manager, CRUD, table).await
}

/// The stable identity of a workspace's schema, and the counter that keeps a deleted version's number unused.
async fn schema_bodies(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("schema_bodies")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null().unique_key())
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .col(integer("last_issued_version").default(0))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(text("name"))
                .col(text("name_key"))
                .foreign_key(&mut references(
                    "schema_bodies",
                    "workspace_id",
                    "workspace_workspaces",
                    ForeignKeyAction::Cascade,
                ))
                .index(
                    Index::create()
                        .name("schema_bodies_workspace_body_key")
                        .unique()
                        .col("workspace_id")
                        .col("id"),
                )
                .index(
                    Index::create()
                        .name("uq_schema_bodies_tenant_id_name_key")
                        .unique()
                        .col("tenant_id")
                        .col("name_key"),
                )
                .to_owned(),
        )
        .await?;
    workspace_rls(manager, "schema_bodies", true).await?;
    workspace_list_policy(manager, "schema_bodies").await?;
    grant(manager, CRUD, "schema_bodies").await?;
    // Import writes through workspace-isolated RLS but names are unique per tenant.
    helpers::tenant_role_function(
        manager,
        "schema_body_name_taken(uuid, text)",
        "CREATE FUNCTION schema_body_name_taken(p_tenant_id uuid, p_name_key text)
         RETURNS boolean
         LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
         AS $$
              SELECT EXISTS (
                SELECT 1 FROM public.schema_bodies b
                WHERE b.tenant_id = p_tenant_id
                  AND b.name_key = p_name_key
                  AND (NULLIF(current_setting('app.current_tenant', true), '') IS NULL
                       OR b.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid)
              )
            $$",
    )
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "ordered migration DDL keeps table definitions, constraints, and grants together"
)]
async fn schema_versions(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("schema_schemas")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(text("name"))
                .col(integer("version").default(1))
                .col(json_col(manager, "definition").not_null())
                .col(text("status").default("active"))
                .col(uuid_col(manager, "origin_template_id"))
                .col(text("origin_status").default("detached"))
                .col(json_col(manager, "origin_snapshot"))
                .col(ts_tz_col(manager, "origin_updated_at"))
                .col(created_at(manager))
                .col(ts_tz_col(manager, "updated_at").null())
                .col(uuid_col(manager, "schema_body_id").not_null())
                .check(Expr::cust("status IN ('active', 'archived')"))
                .check(Expr::cust("origin_status IN ('linked', 'detached')"))
                .foreign_key(&mut references(
                    "schema_schemas",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "schema_schemas",
                    "workspace_id",
                    "workspace_workspaces",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "schema_schemas",
                    "origin_template_id",
                    "template_templates",
                    ForeignKeyAction::SetNull,
                ))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_schema_schemas_body")
                        .from_tbl("schema_schemas")
                        .from_col("workspace_id")
                        .from_col("schema_body_id")
                        .to_tbl("schema_bodies")
                        .to_col("workspace_id")
                        .to_col("id")
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "schema_schemas_workspace_name_version_key",
        "schema_schemas",
        &["workspace_id", "name", "version"],
    )
    .await?;
    helpers::unique_index(
        manager,
        "schema_schemas_body_version_key",
        "schema_schemas",
        &["schema_body_id", "version"],
    )
    .await?;
    // Entities and versions reference a schema version with its workspace, and forks with its tenant too.
    helpers::unique_key(
        manager,
        "schema_schemas",
        "schema_schemas_workspace_body_version_key",
        "schema_schemas_workspace_body_version_key",
        "workspace_id, schema_body_id, version",
    )
    .await?;
    helpers::unique_key(
        manager,
        "schema_schemas",
        "schema_schemas_workspace_id_tenant_id_schema_body_id_versio_key",
        "schema_schemas_workspace_tenant_body_version_key",
        "workspace_id, tenant_id, schema_body_id, version",
    )
    .await?;
    manager
        .get_connection()
        .execute_unprepared(
            "CREATE UNIQUE INDEX schema_schemas_one_active_version
             ON schema_schemas (workspace_id) WHERE status = 'active'",
        )
        .await?;
    helpers::index(
        manager,
        "schema_schemas_tenant_id_idx",
        "schema_schemas",
        &["tenant_id"],
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("schema_schemas_origin_template_idx")
                .table("schema_schemas")
                .col("origin_template_id")
                .and_where(Expr::col("origin_template_id").is_not_null())
                .to_owned(),
        )
        .await?;
    isolate(manager, "schema_schemas", "workspace_isolation").await?;
    workspace_list_policy(manager, "schema_schemas").await
}

/// A key to one exact schema version of the workspace and tenant in the leading columns.
fn schema_version_key(
    table: &'static str,
    [workspace, body, version]: [&'static str; 3],
) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from_tbl(table)
        .from_col(workspace)
        .from_col("tenant_id")
        .from_col(body)
        .from_col(version)
        .to_tbl("schema_schemas")
        .to_col("workspace_id")
        .to_col("tenant_id")
        .to_col("schema_body_id")
        .to_col("version")
        .on_delete(ForeignKeyAction::Restrict)
        .to_owned()
}

#[expect(
    clippy::too_many_lines,
    reason = "ordered migration DDL keeps table definitions, constraints, and grants together"
)]
async fn forks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // The two backends hold these columns in different orders, which deployed databases must keep.
    let sqlite = manager.get_database_backend() == DbBackend::Sqlite;
    let [created, updated] = timestamps(manager);
    let stamps = [
        boolean("customized").default(false).to_owned(),
        created,
        updated,
    ];
    let source = uuid_col(manager, "source_schema_body_id")
        .not_null()
        .to_owned();
    let fork = [
        uuid_col(manager, "fork_schema_body_id")
            .not_null()
            .to_owned(),
        integer("fork_schema_version"),
    ];
    let source_version = [integer("source_schema_version"), text("source_schema_name")];

    let mut table = Table::create();
    table
        .table("workspace_schema_forks")
        .col(uuid_pk(manager))
        .col(uuid_col(manager, "tenant_id").not_null())
        .col(uuid_col(manager, "workspace_id").not_null())
        .col(uuid_col(manager, "source_workspace_id").not_null());
    let columns: Vec<ColumnDef> = if sqlite {
        std::iter::once(source)
            .chain(source_version)
            .chain(fork)
            .chain(stamps)
            .collect()
    } else {
        source_version
            .into_iter()
            .chain(stamps)
            .chain(std::iter::once(source))
            .chain(fork)
            .collect()
    };
    for column in columns {
        table.col(column);
    }
    for (column, target, on_delete) in [
        ("tenant_id", "tenant_tenants", ForeignKeyAction::Cascade),
        (
            "workspace_id",
            "workspace_workspaces",
            ForeignKeyAction::Cascade,
        ),
        (
            "source_workspace_id",
            "workspace_workspaces",
            ForeignKeyAction::Restrict,
        ),
    ] {
        table.foreign_key(&mut references(
            "workspace_schema_forks",
            column,
            target,
            on_delete,
        ));
    }
    for workspace in ["source_workspace_id", "workspace_id"] {
        table.foreign_key(
            ForeignKey::create()
                .from_tbl("workspace_schema_forks")
                .from_col(workspace)
                .from_col("tenant_id")
                .to_tbl("workspace_workspaces")
                .to_col("id")
                .to_col("tenant_id"),
        );
    }
    for columns in [
        [
            "source_workspace_id",
            "source_schema_body_id",
            "source_schema_version",
        ],
        ["workspace_id", "fork_schema_body_id", "fork_schema_version"],
    ] {
        table.foreign_key(&mut schema_version_key("workspace_schema_forks", columns));
    }
    table.index(
        Index::create()
            .unique()
            .col("id")
            .col("workspace_id")
            .col("tenant_id"),
    );
    // Deployed SQLite databases have no check here.
    if !sqlite {
        table.check((
            "workspace_schema_forks_source_schema_version_check",
            Expr::cust("source_schema_version > 0"),
        ));
    }
    manager.create_table(table).await?;

    helpers::unique_index(
        manager,
        "workspace_schema_forks_workspace_source_version_key",
        "workspace_schema_forks",
        &[
            "workspace_id",
            "source_workspace_id",
            "source_schema_body_id",
            "source_schema_version",
        ],
    )
    .await?;
    helpers::index(
        manager,
        "workspace_schema_forks_source_schema_idx",
        "workspace_schema_forks",
        &["source_schema_body_id", "source_schema_version"],
    )
    .await?;
    helpers::index(
        manager,
        "workspace_schema_forks_fork_schema_idx",
        "workspace_schema_forks",
        &["fork_schema_body_id", "fork_schema_version"],
    )
    .await?;
    isolate(
        manager,
        "workspace_schema_forks",
        "workspace_schema_forks_isolation",
    )
    .await?;
    workspace_list_policy(manager, "workspace_schema_forks").await
}

async fn fork_heads(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let version = [
        uuid_col(manager, "schema_body_id").not_null().to_owned(),
        integer("schema_version"),
    ];
    // As for the forks, the column order differs by backend.
    let columns: Vec<ColumnDef> = if manager.get_database_backend() == DbBackend::Sqlite {
        version.into_iter().chain([created_at(manager)]).collect()
    } else {
        std::iter::once(created_at(manager))
            .chain(version)
            .collect()
    };
    let mut table = Table::create();
    table
        .table("workspace_schema_fork_heads")
        .col(uuid_pk(manager))
        .col(uuid_col(manager, "tenant_id").not_null())
        .col(uuid_col(manager, "workspace_id").not_null())
        .col(uuid_col(manager, "fork_id").not_null());
    for column in columns {
        table.col(column);
    }
    table
        .foreign_key(
            ForeignKey::create()
                .from_tbl("workspace_schema_fork_heads")
                .from_col("fork_id")
                .from_col("workspace_id")
                .from_col("tenant_id")
                .to_tbl("workspace_schema_forks")
                .to_col("id")
                .to_col("workspace_id")
                .to_col("tenant_id")
                .on_delete(ForeignKeyAction::Cascade),
        )
        .foreign_key(&mut schema_version_key(
            "workspace_schema_fork_heads",
            ["workspace_id", "schema_body_id", "schema_version"],
        ));
    manager.create_table(table).await?;
    helpers::unique_index(
        manager,
        "workspace_schema_fork_heads_fork_schema_key",
        "workspace_schema_fork_heads",
        &["fork_id", "schema_body_id", "schema_version"],
    )
    .await?;
    helpers::index(
        manager,
        "workspace_schema_fork_heads_workspace_idx",
        "workspace_schema_fork_heads",
        &["workspace_id"],
    )
    .await?;
    isolate(
        manager,
        "workspace_schema_fork_heads",
        "workspace_schema_fork_heads_isolation",
    )
    .await
}

/// Lookups that cross a workspace's row-level boundary within one tenant.
async fn fork_functions(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for (signature, header, body) in [
        (
            "workspace_schema_fork_source_by_id(uuid, uuid, uuid)",
            "workspace_schema_fork_source_by_id(p_tenant_id uuid, p_source_workspace_id uuid, p_source_schema_id uuid)
             RETURNS SETOF schema_schemas",
            "
                   SELECT s.* FROM schema_schemas s
                    WHERE s.tenant_id = p_tenant_id
                      AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
                      AND s.workspace_id = p_source_workspace_id
                      AND s.id = p_source_schema_id;
                 ",
        ),
        (
            "workspace_schema_fork_latest_source(uuid, uuid)",
            "workspace_schema_fork_latest_source(p_tenant_id uuid, p_source_workspace_id uuid)
             RETURNS SETOF schema_schemas",
            "
               SELECT s.* FROM schema_schemas s
                WHERE s.tenant_id = p_tenant_id
                  AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
                  AND s.workspace_id = p_source_workspace_id
                  AND s.status = 'active'
                ORDER BY s.version DESC
                LIMIT 1;
             ",
        ),
        (
            "workspace_schema_fork_edges(uuid, uuid)",
            "workspace_schema_fork_edges(p_tenant_id uuid, p_workspace_id uuid)
             RETURNS TABLE(source_workspace_id uuid)",
            "
                   SELECT f.source_workspace_id
                     FROM workspace_schema_forks f
                    WHERE f.tenant_id = p_tenant_id
                      AND f.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
                      AND f.workspace_id = p_workspace_id;
                 ",
        ),
        (
            "workspace_schema_fork_source_version(uuid, uuid, uuid, integer)",
            "workspace_schema_fork_source_version(uuid, uuid, uuid, integer)
             RETURNS SETOF schema_schemas",
            "
        SELECT s.* FROM schema_schemas s
        WHERE s.tenant_id = $1
          AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
          AND (s.workspace_id, s.schema_body_id, s.version) = ($2, $3, $4);
    ",
        ),
        // Only counts leave the destination workspace's RLS boundary, never fork contents or identifiers.
        (
            "schema_fork_reference_counts(uuid)",
            "schema_fork_reference_counts(p_schema_id uuid)
             RETURNS TABLE(forks bigint, fork_heads bigint)",
            "
        SELECT
            (SELECT count(*) FROM workspace_schema_forks f WHERE f.tenant_id = s.tenant_id AND (
                (f.source_workspace_id, f.source_schema_body_id, f.source_schema_version) =
                    (s.workspace_id, s.schema_body_id, s.version) OR
                (f.workspace_id, f.fork_schema_body_id, f.fork_schema_version) =
                    (s.workspace_id, s.schema_body_id, s.version))),
            (SELECT count(*) FROM workspace_schema_fork_heads h WHERE h.tenant_id = s.tenant_id AND
                (h.workspace_id, h.schema_body_id, h.schema_version) = (s.workspace_id, s.schema_body_id, s.version))
        FROM schema_schemas s WHERE s.id = p_schema_id
            AND s.workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid
            AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid;
    ",
        ),
    ] {
        helpers::tenant_role_function(
            manager,
            signature,
            &format!(
                "CREATE FUNCTION {header}
                 LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
                 AS $${body}$$"
            ),
        )
        .await?;
    }
    Ok(())
}
