//! Baseline: the tenant role, tenants, users and memberships, billing, and the control-plane records.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{boolean, integer, integer_null, text, text_null};
use sea_orm_migration::sea_orm::prelude::DateTimeUtc;

use super::helpers::{
    self, created_at, grant, json_col, references, tenant_rls, timestamps, ts_tz_col, uuid_col,
    uuid_pk,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(tenants(manager)).await?;
        Box::pin(users(manager)).await?;
        Box::pin(billing(manager)).await?;
        Box::pin(operator_records(manager)).await
    }
}

async fn tenants(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    helpers::pg_only(
        manager,
        "DO $$ BEGIN \
             CREATE ROLE yorishiro_app NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION \
             NOBYPASSRLS NOLOGIN; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$; \
             GRANT yorishiro_app TO CURRENT_USER;",
    )
    .await?;

    manager
        .create_table(
            Table::create()
                .table("tenant_tenants")
                .col(uuid_pk(manager))
                .col(integer_null("max_workspaces"))
                .col(created_at(manager))
                .col(ts_tz_col(manager, "disabled_at"))
                .col(ts_tz_col(manager, "delete_scheduled_at"))
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "tenant_tenants",
        "tenant_isolation",
        "id",
        "app.current_tenant",
        false,
    )
    .await
}

/// A user is either a person who signs in by email or OAuth, or a user a tenant created by name.
#[expect(
    clippy::too_many_lines,
    reason = "ordered migration DDL keeps table definitions, constraints, and grants together"
)]
async fn users(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("user_users")
                .col(uuid_pk(manager))
                .col(text_null("email").unique_key())
                .col(text_null("password_hash"))
                .col(text_null("oauth_provider"))
                .col(text_null("oauth_subject_id"))
                .col(uuid_col(manager, "tenant_id"))
                .col(text_null("user_name"))
                // The lowercase form of `user_name`, so names are unique per tenant regardless of case.
                .col(text_null("user_name_key"))
                .col(created_at(manager))
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .col(integer_null("session_seconds"))
                .foreign_key(&mut references(
                    "user_users",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .check((
                    "user_users_auth_method_check",
                    Expr::cust(
                        "(password_hash IS NOT NULL AND oauth_provider IS NULL AND oauth_subject_id IS NULL) \
                         OR (oauth_provider IS NOT NULL AND oauth_subject_id IS NOT NULL)",
                    ),
                ))
                .check((
                    "user_users_kind_check",
                    Expr::cust(
                        "(tenant_id IS NULL AND user_name IS NULL AND email IS NOT NULL) \
                         OR (tenant_id IS NOT NULL AND user_name IS NOT NULL AND email IS NULL \
                             AND password_hash IS NOT NULL AND oauth_provider IS NULL)",
                    ),
                ))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("uq_user_users_tenant_id_user_name_key")
                .unique()
                .table("user_users")
                .col("tenant_id")
                .col("user_name_key")
                .and_where(Expr::col("tenant_id").is_not_null())
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("user_users_oauth_identity_idx")
                .unique()
                .table("user_users")
                .col("oauth_provider")
                .col("oauth_subject_id")
                .and_where(Expr::col("oauth_provider").is_not_null())
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table("tenant_memberships")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "user_id").not_null())
                .col(created_at(manager))
                .foreign_key(&mut references(
                    "tenant_memberships",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "tenant_memberships",
                    "user_id",
                    "user_users",
                    ForeignKeyAction::Cascade,
                ))
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "uq_tenant_memberships_tenant_id_user_id",
        "tenant_memberships",
        &["tenant_id", "user_id"],
    )
    .await?;
    helpers::unique_index(
        manager,
        "uq_tenant_memberships_user_id",
        "tenant_memberships",
        &["user_id"],
    )
    .await?;
    tenant_rls(manager, "tenant_memberships", false).await
}

async fn billing(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [billing_created, billing_updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("tenant_billing")
                .col(uuid_col(manager, "tenant_id").not_null().primary_key())
                .col(text_null("plan"))
                .col(text_null("stripe_customer_id").unique_key())
                .col(billing_created)
                .col(billing_updated)
                .foreign_key(&mut references(
                    "tenant_billing",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "tenant_billing",
        "tenant_billing_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;

    manager
        .create_table(
            Table::create()
                .table("stripe_events")
                .col(text("event_id").primary_key())
                .col(text("event_type"))
                .col(text_null("customer_id"))
                .col(ts_tz_col(manager, "stripe_created").not_null())
                .col(created_at(manager))
                .col(text_null("subscription_id"))
                .col(text_null("subscription_plan"))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("stripe_events_customer_id_idx")
                .table("stripe_events")
                .col("customer_id")
                .col("stripe_created")
                .and_where(Expr::col("customer_id").is_not_null())
                .to_owned(),
        )
        .await
}

/// The maintenance switch, with its one row, and the evidence of retired tenants.
async fn operator_records(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("system_maintenance")
                .col(boolean("id").primary_key().default(true))
                .col(text("mode").default("off"))
                .col(integer("retry_after").default(300))
                .col(text_null("reason"))
                .col(ts_tz_col(manager, "updated_at").not_null())
                .col(boolean("guard_owned").default(false))
                .check(("maintenance_id_check", Expr::cust("id")))
                .check((
                    "maintenance_mode_check",
                    Expr::cust("mode IN ('off', 'read_only', 'full_lock')"),
                ))
                .check((
                    "maintenance_retry_after_check",
                    Expr::cust("retry_after > 0"),
                ))
                .to_owned(),
        )
        .await?;
    manager
        .get_connection()
        .execute(
            &Query::insert()
                .into_table("system_maintenance")
                .columns(["id", "updated_at"])
                .values_panic([
                    true.into(),
                    DateTimeUtc::from(std::time::SystemTime::now())
                        .fixed_offset()
                        .into(),
                ])
                .to_owned(),
        )
        .await?;
    grant(manager, "SELECT", "system_maintenance").await?;

    // No cascading foreign keys: retirement evidence outlives the tenant and its users.
    manager
        .create_table(
            Table::create()
                .table("tenant_retirement_events")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "actor_user_id"))
                .col(text("action"))
                .col(created_at(manager))
                .check((
                    "tenant_retirement_events_action_check",
                    Expr::cust("action IN ('disabled', 'delete_scheduled', 'deleted')"),
                ))
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "idx_tenant_retirement_events_tenant_id",
        "tenant_retirement_events",
        &["tenant_id"],
    )
    .await?;
    // Operator-only control-plane evidence is never granted to the tenant role.
    tenant_rls(manager, "tenant_retirement_events", false).await
}
