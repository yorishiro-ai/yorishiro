//! Baseline: job results, the job queue, pending query embeddings and imports, and the API audit trail.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{
    big_integer_null, boolean, integer, integer_null, string, string_null, text, text_null,
};

use super::helpers::{
    self, CRUD, created_at, grant, json_col, references, timestamps, ts_tz_col, uuid_col, uuid_pk,
    workspace_list_policy, workspace_rls,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(job_results(manager)).await?;
        Box::pin(queue_job_lifecycles(manager)).await?;
        Box::pin(queue_job_dispatch_outbox(manager)).await?;
        Box::pin(query_embedding_requests(manager)).await?;
        Box::pin(import_staging(manager)).await?;
        Box::pin(api_events(manager)).await
    }
}

fn workspace_key(table: &'static str) -> ForeignKeyCreateStatement {
    references(
        table,
        "workspace_id",
        "workspace_workspaces",
        ForeignKeyAction::Cascade,
    )
}

async fn job_results(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("job_results")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "access_key_id"))
                .col(uuid_col(manager, "user_id"))
                .col(text("action"))
                .col(json_col(manager, "detail").not_null())
                .col(created_at(manager))
                .foreign_key(&mut workspace_key("job_results"))
                .foreign_key(&mut references(
                    "job_results",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    "job_results",
                    "user_id",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .check((
                    "job_results_action_check",
                    Expr::cust(
                        "action IN ('undo_migration_job', 'fill_defaults', 'background_job_completed')",
                    ),
                ))
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "job_results_workspace_id_created_at_idx",
        "job_results",
        &["workspace_id", "created_at"],
    )
    .await?;
    workspace_rls(manager, "job_results", false).await?;
    workspace_list_policy(manager, "job_results").await?;
    grant(manager, "SELECT, INSERT", "job_results").await
}

async fn queue_job_lifecycles(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "queue_job_lifecycles";
    let mut table = Table::create();
    table
        .table(TABLE)
        .col(uuid_pk(manager))
        .col(string_null("provider_job_id").unique_key())
        .col(string("job_name"))
        .col(string("worker_class"))
        .col(uuid_col(manager, "workspace_id"))
        .col(string_null("plan"))
        .col(string("status"))
        .col(ts_tz_col(manager, "enqueue_at").not_null());
    for column in [
        "claim_at",
        "admitted_at",
        "lease_until",
        "start_at",
        "retry_at",
        "completed_at",
        "failed_at",
        "cancelled_at",
    ] {
        table.col(ts_tz_col(manager, column));
    }
    table
        .col(integer("attempt").default(0))
        .col(string_null("concurrency_key"))
        .col(integer_null("concurrency_limit"))
        .col(text_null("error"))
        .col(text_null("request_id"))
        .col(text_null("invoked_by"));
    for timestamp in timestamps(manager) {
        table.col(timestamp);
    }
    table
        .col(ts_tz_col(manager, "first_admitted_at"))
        .check(Expr::cust(
            "status IN ('queued', 'running', 'retrying', 'completed', 'failed', 'cancelled', 'unavailable')",
        ));
    manager.create_table(table).await?;

    helpers::index(
        manager,
        "queue_job_lifecycles_status_idx",
        TABLE,
        &["status"],
    )
    .await?;
    helpers::index(
        manager,
        "queue_job_lifecycles_enqueue_at_idx",
        TABLE,
        &["enqueue_at"],
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("queue_startup_reindex_active_workspace_idx")
                .unique()
                .table(TABLE)
                .col("job_name")
                .col("workspace_id")
                .and_where(
                    Expr::col("job_name")
                        .eq("startup_reindex")
                        .and(Expr::col("workspace_id").is_not_null())
                        .and(Expr::col("status").is_in(["queued", "running", "retrying"])),
                )
                .to_owned(),
        )
        .await?;
    helpers::pg_only(
        manager,
        "ALTER TABLE queue_job_lifecycles ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, INSERT, UPDATE ON queue_job_lifecycles TO yorishiro_app;
         CREATE POLICY workspace_lifecycle_select ON queue_job_lifecycles FOR SELECT
             USING (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid);
         CREATE POLICY workspace_lifecycle_insert ON queue_job_lifecycles FOR INSERT
             WITH CHECK (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid);
         CREATE POLICY workspace_lifecycle_update ON queue_job_lifecycles FOR UPDATE
             USING (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid)
             WITH CHECK (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid);",
    )
    .await
}

async fn queue_job_dispatch_outbox(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "queue_job_dispatch_outbox";
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "lifecycle_id").not_null())
                .col(json_col(manager, "payload").not_null())
                .col(string("worker_name"))
                .col(string_null("queue_name"))
                .col(json_col(manager, "tags"))
                .col(ts_tz_col(manager, "last_attempt_at"))
                .col(ts_tz_col(manager, "published_at"))
                .col(string_null("claim_token"))
                .col(ts_tz_col(manager, "claim_until"))
                .col(integer_null("priority"))
                .col(uuid_col(manager, "workspace_id"))
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "queue_job_dispatch_outbox_lifecycle_idx",
        TABLE,
        &["lifecycle_id"],
    )
    .await?;
    workspace_rls(manager, TABLE, true).await?;
    grant(manager, CRUD, TABLE).await
}

async fn query_embedding_requests(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "query_embedding_requests";
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(text("query_text"))
                .col(text("status"))
                .col(json_col(manager, "result_vector"))
                .col(integer_null("dimensions"))
                .col(text_null("model"))
                .col(text_null("error"))
                .col(ts_tz_col(manager, "expires_at").not_null())
                .col(ts_tz_col(manager, "deadline_at").not_null())
                .col(ts_tz_col(manager, "completed_at"))
                .col(created)
                .col(updated)
                .foreign_key(&mut workspace_key(TABLE))
                .check((
                    "query_embedding_requests_status_check",
                    Expr::cust("status IN ('pending', 'succeeded', 'failed', 'expired')"),
                ))
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "query_embedding_requests_workspace_id_idx",
        TABLE,
        &["workspace_id"],
    )
    .await?;
    helpers::index(
        manager,
        "query_embedding_requests_expires_at_idx",
        TABLE,
        &["expires_at"],
    )
    .await?;
    workspace_rls(manager, TABLE, false).await?;
    grant(manager, CRUD, TABLE).await
}

/// The body of an import waits here until its worker has applied it, so the queue payload names it and never carries it.
async fn import_staging(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("import_staging")
                .col(uuid_col(manager, "lifecycle_id").not_null())
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(text("body"))
                .col(created_at(manager))
                .foreign_key(&mut workspace_key("import_staging"))
                .foreign_key(&mut references(
                    "import_staging",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .to_owned(),
        )
        .await?;
    workspace_rls(manager, "import_staging", false).await?;
    grant(manager, "SELECT, INSERT, DELETE", "import_staging").await
}

/// One row per recorded call phase (`started`, `completed`); the application only appends and reads.
/// `tenant_id` has no foreign key so a retired tenant's trail survives the tenant.
async fn api_events(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("api_events")
                .col(uuid_pk(manager))
                .col(text("request_id"))
                .col(text("phase"))
                .col(uuid_col(manager, "tenant_id"))
                .col(uuid_col(manager, "access_key_id"))
                .col(uuid_col(manager, "user_id"))
                .col(uuid_col(manager, "workspace_id"))
                .col(uuid_col(manager, "job_id"))
                .col(text_null("caller"))
                .col(text("transport"))
                .col(text("event_name"))
                .col(boolean("read_only"))
                .col(text_null("source_ip"))
                .col(text("user_agent"))
                .col(json_col(manager, "permissions").not_null())
                .col(text_null("invoked_by"))
                .col(text("identity_type"))
                .col(text("correlation_id"))
                .col(json_col(manager, "resources").not_null())
                .col(json_col(manager, "request_parameters").not_null())
                .col(text_null("outcome"))
                .col(text_null("error_code"))
                .col(text_null("error_message"))
                .col(integer_null("attempt"))
                .col(integer_null("status_code"))
                .col(big_integer_null("latency_ms"))
                .col(created_at(manager))
                .check((
                    "ck_api_events_phase",
                    Expr::cust("phase IN ('started', 'completed')"),
                ))
                .check((
                    "ck_api_events_outcome",
                    Expr::cust(
                        "outcome IS NULL OR outcome IN ('success', 'denied', 'failed', 'cancelled', 'unavailable')",
                    ),
                ))
                .check((
                    "ck_api_events_identity_type",
                    Expr::cust("identity_type IN ('anonymous', 'access_key', 'service', 'operator')"),
                ))
                .to_owned(),
        )
        .await?;
    for (name, column) in [
        ("idx_api_events_tenant_created", "tenant_id"),
        ("idx_api_events_request", "request_id"),
        ("idx_api_events_correlation", "correlation_id"),
    ] {
        helpers::index(manager, name, "api_events", &[column, "created_at"]).await?;
    }
    // The retention purge deletes by age across tenants.
    helpers::index(
        manager,
        "api_events_created_at_idx",
        "api_events",
        &["created_at"],
    )
    .await?;
    helpers::tenant_rls(manager, "api_events", true).await?;
    grant(manager, "SELECT", "api_events").await
}
