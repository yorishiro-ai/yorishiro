//! Baseline: IAM policies, groups and roles, access keys with their lookup function, and MCP OAuth clients.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{boolean, integer, integer_null, string_null, text};
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers::{
    self, CRUD, created_at, grant, json_col, references, tenant_rls, timestamps, ts_tz_col,
    uuid_col, uuid_pk,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(principals(manager)).await?;
        Box::pin(roles(manager)).await?;
        Box::pin(attachments(manager)).await?;
        Box::pin(access_keys(manager)).await?;
        Box::pin(access_key_functions(manager)).await?;
        manager
            .create_table(
                Table::create()
                    .table("mcp_oauth_clients")
                    .col(uuid_pk(manager))
                    .col(json_col(manager, "redirect_uris").not_null())
                    .col(created_at(manager))
                    .to_owned(),
            )
            .await
    }
}

/// Forced-isolation by tenant and the grant, which every IAM table gets.
async fn isolate(manager: &SchemaManager<'_>, table: &str, privileges: &str) -> Result<(), DbErr> {
    tenant_rls(manager, table, false).await?;
    grant(manager, privileges, table).await
}

fn cascading_tenant_key(table: &'static str) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from(table, "tenant_id")
        .to("tenant_tenants", "id")
        .on_delete(ForeignKeyAction::Cascade)
        .to_owned()
}

/// A key that carries the tenant, so a row cannot reference another tenant's row.
fn tenant_scoped_key(
    table: &'static str,
    column: &'static str,
    target: &'static str,
    target_column: &'static str,
) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from_tbl(table)
        .from_col("tenant_id")
        .from_col(column)
        .to_tbl(target)
        .to_col("tenant_id")
        .to_col(target_column)
        .to_owned()
}

#[expect(
    clippy::too_many_lines,
    reason = "ordered migration DDL keeps table definitions, constraints, and grants together"
)]
async fn principals(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("iam_tenant_roots")
                .col(uuid_col(manager, "tenant_id").primary_key())
                .col(uuid_col(manager, "user_id").not_null().unique_key())
                .foreign_key(&mut tenant_scoped_key(
                    "iam_tenant_roots",
                    "user_id",
                    "tenant_memberships",
                    "user_id",
                ))
                .to_owned(),
        )
        .await?;
    isolate(manager, "iam_tenant_roots", "SELECT, INSERT").await?;

    let [group_created, group_updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("iam_groups")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(text("name"))
                .col(text("name_key"))
                .col(group_created)
                .col(group_updated)
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .foreign_key(&mut cascading_tenant_key("iam_groups"))
                .to_owned(),
        )
        .await?;

    let mut name_key = text("name_key");
    // Only SQLite declares an empty default; the application always writes the key.
    if manager.get_database_backend() == DbBackend::Sqlite {
        name_key.default("");
    }
    let [policy_created, policy_updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("iam_policies")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(text("name"))
                .col(policy_created)
                .col(policy_updated)
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .col(name_key)
                .foreign_key(&mut cascading_tenant_key("iam_policies"))
                .to_owned(),
        )
        .await?;

    for (table, id_index, name_index) in [
        (
            "iam_groups",
            "uq_iam_groups_tenant_id_id",
            "uq_iam_groups_tenant_id_name_key",
        ),
        (
            "iam_policies",
            "uq_iam_policies_tenant_id_id",
            "uq_iam_policies_tenant_id_name_key",
        ),
    ] {
        helpers::unique_index(manager, id_index, table, &["tenant_id", "id"]).await?;
        helpers::unique_index(manager, name_index, table, &["tenant_id", "name_key"]).await?;
        isolate(manager, table, CRUD).await?;
    }

    manager
        .create_table(
            Table::create()
                .table("iam_policy_versions")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "policy_id").not_null())
                .col(integer("version_number"))
                .col(json_col(manager, "document").not_null())
                .col(boolean("is_default"))
                .col(created_at(manager))
                .foreign_key(
                    tenant_scoped_key("iam_policy_versions", "policy_id", "iam_policies", "id")
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "uq_iam_policy_versions_policy_number",
        "iam_policy_versions",
        &["tenant_id", "policy_id", "version_number"],
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("uq_iam_policy_versions_default")
                .table("iam_policy_versions")
                .col("tenant_id")
                .col("policy_id")
                .unique()
                .and_where(Expr::col("is_default").eq(true))
                .to_owned(),
        )
        .await?;
    isolate(manager, "iam_policy_versions", CRUD).await
}

async fn roles(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("iam_workload_roles")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(text("issuer"))
                .col(text("audience"))
                .col(text("subject"))
                .col(text("public_key_pem"))
                .col(text("policy"))
                .col(integer_null("session_seconds"))
                .col(created_at(manager))
                .foreign_key(&mut cascading_tenant_key("iam_workload_roles"))
                .to_owned(),
        )
        .await
}

async fn attachments(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // Managed policies have no row, so no attachment references `iam_policies`.
    let user_key = |table| {
        tenant_scoped_key(table, "user_id", "tenant_memberships", "user_id")
            .on_delete(ForeignKeyAction::Cascade)
            .to_owned()
    };
    let group_key = |table| {
        tenant_scoped_key(table, "group_id", "iam_groups", "id")
            .on_delete(ForeignKeyAction::Cascade)
            .to_owned()
    };
    for (table, left, right, keys) in [
        (
            "iam_group_memberships",
            "group_id",
            "user_id",
            vec![
                group_key("iam_group_memberships"),
                user_key("iam_group_memberships"),
            ],
        ),
        (
            "iam_user_policy_attachments",
            "user_id",
            "policy_id",
            vec![user_key("iam_user_policy_attachments")],
        ),
        (
            "iam_group_policy_attachments",
            "group_id",
            "policy_id",
            vec![group_key("iam_group_policy_attachments")],
        ),
    ] {
        let mut create = Table::create();
        create
            .table(table)
            .col(uuid_pk(manager))
            .col(uuid_col(manager, "tenant_id").not_null())
            .col(uuid_col(manager, left).not_null())
            .col(uuid_col(manager, right).not_null())
            .col(created_at(manager));
        for mut key in keys {
            create.foreign_key(&mut key);
        }
        manager.create_table(create).await?;
        helpers::unique_index(
            manager,
            &format!("uq_{table}_subjects"),
            table,
            &["tenant_id", left, right],
        )
        .await?;
        helpers::index(
            manager,
            &format!("idx_{table}_reverse"),
            table,
            &["tenant_id", right],
        )
        .await?;
        isolate(manager, table, CRUD).await?;
    }
    Ok(())
}

async fn access_keys(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("access_keys")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "user_id"))
                .col(ColumnDef::new("key_hash").binary().not_null().unique_key())
                .col(text("key_prefix"))
                .col(created_at(manager))
                .col(ts_tz_col(manager, "last_used_at"))
                .col(ts_tz_col(manager, "expires_at"))
                .col(ts_tz_col(manager, "revoked_at"))
                .col(boolean("enabled").default(true))
                .col(text("kind").default("legacy"))
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .col(string_null("session_source"))
                .col(uuid_col(manager, "session_issuer_key_id"))
                .col(uuid_col(manager, "workload_role_id"))
                .foreign_key(&mut references(
                    "access_keys",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "access_keys",
                    "user_id",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .to_owned(),
        )
        .await?;
    for (name, column) in [
        ("access_keys_tenant_id_idx", "tenant_id"),
        ("idx_access_keys_workload_role", "workload_role_id"),
    ] {
        helpers::index(manager, name, "access_keys", &[column]).await?;
    }
    tenant_rls(manager, "access_keys", true).await?;
    grant(manager, CRUD, "access_keys").await
}

/// The only way to find a key before the tenant is known; it bypasses RLS.
async fn access_key_functions(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    helpers::tenant_role_function(
        manager,
        "authenticate_access_key(bytea, text)",
        "CREATE FUNCTION authenticate_access_key(p_key_hash bytea, p_kind text)
         RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid)
         LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
         AS $$
              SELECT k.id, k.tenant_id, k.user_id FROM public.access_keys k
              WHERE k.key_hash = p_key_hash AND k.kind = p_kind AND k.revoked_at IS NULL
                AND k.enabled AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
            $$",
    )
    .await
}
