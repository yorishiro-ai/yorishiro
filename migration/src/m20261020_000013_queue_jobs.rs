use super::helpers;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(up_queue_job_lifecycles(manager)).await?;
        Box::pin(up_queue_job_dispatch_outbox(manager)).await?;
        Box::pin(up_query_embedding_requests(manager)).await?;
        Box::pin(up_import_staging(manager)).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(down_import_staging(manager)).await?;
        Box::pin(down_query_embedding_requests(manager)).await?;
        Box::pin(down_queue_job_dispatch_outbox(manager)).await?;
        Box::pin(down_queue_job_lifecycles(manager)).await?;
        Ok(())
    }
}

async fn up_queue_job_lifecycles(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);
    manager
            .create_table(
                Table::create()
                    .table(Alias::new("queue_job_lifecycles"))
                    .col(helpers::uuidv7_pk(manager))
                    .col(ColumnDef::new(Alias::new("provider_job_id")).string().unique_key())
                    .col(ColumnDef::new(Alias::new("job_name")).string().not_null())
                    .col(ColumnDef::new(Alias::new("worker_class")).string().not_null())
                    .col(helpers::uuid_col(manager, Alias::new("workspace_id")))
                    .col(ColumnDef::new(Alias::new("plan")).string())
                    .col(ColumnDef::new(Alias::new("status")).string().not_null())
                    .col(helpers::ts_tz_col(manager, Alias::new("enqueue_at")).not_null())
                    .col(helpers::ts_tz_col(manager, Alias::new("claim_at")))
.col(helpers::ts_tz_col(manager, Alias::new("admitted_at")))
.col(helpers::ts_tz_col(manager, Alias::new("lease_until")))
                    .col(helpers::ts_tz_col(manager, Alias::new("start_at")))
                    .col(helpers::ts_tz_col(manager, Alias::new("retry_at")))
                    .col(helpers::ts_tz_col(manager, Alias::new("completed_at")))
                    .col(helpers::ts_tz_col(manager, Alias::new("failed_at")))
                    .col(helpers::ts_tz_col(manager, Alias::new("cancelled_at")))
                    .col(ColumnDef::new(Alias::new("attempt")).integer().not_null().default(0))
                    .col(ColumnDef::new(Alias::new("concurrency_key")).string())
                    .col(ColumnDef::new(Alias::new("concurrency_limit")).integer())
                    .col(ColumnDef::new(Alias::new("error")).text())
                    .col(ColumnDef::new(Alias::new("request_id")).text())
                    .col(ColumnDef::new(Alias::new("invoked_by")).text())
                    .col(created_at)
                    .col(updated_at)
                    .check(Expr::cust("status IN ('queued', 'running', 'retrying', 'completed', 'failed', 'cancelled', 'unavailable')"))
                    .to_owned(),
            )
            .await?;
    for (name, column) in [
        ("queue_job_lifecycles_status_idx", "status"),
        ("queue_job_lifecycles_enqueue_at_idx", "enqueue_at"),
    ] {
        manager
            .create_index(
                Index::create()
                    .name(name)
                    .table(Alias::new("queue_job_lifecycles"))
                    .col(Alias::new(column))
                    .to_owned(),
            )
            .await?;
    }
    manager
        .create_index(
            Index::create()
                .name(ACTIVE_REINDEX_INDEX)
                .unique()
                .table(Alias::new("queue_job_lifecycles"))
                .col(Alias::new("job_name"))
                .col(Alias::new("workspace_id"))
                .and_where(
                    Expr::col(Alias::new("job_name"))
                        .eq("startup_reindex")
                        .and(Expr::col(Alias::new("workspace_id")).is_not_null())
                        .and(
                            Expr::col(Alias::new("status"))
                                .is_in(["queued", "running", "retrying"]),
                        ),
                )
                .to_owned(),
        )
        .await?;
    helpers::pg_only(
        manager,
        "ALTER TABLE queue_job_lifecycles ENABLE ROW LEVEL SECURITY; GRANT SELECT, INSERT, UPDATE ON queue_job_lifecycles TO yorishiro_app; CREATE POLICY workspace_lifecycle_select ON queue_job_lifecycles AS PERMISSIVE FOR SELECT USING (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid); CREATE POLICY workspace_lifecycle_insert ON queue_job_lifecycles AS PERMISSIVE FOR INSERT WITH CHECK (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid); CREATE POLICY workspace_lifecycle_update ON queue_job_lifecycles AS PERMISSIVE FOR UPDATE USING (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid) WITH CHECK (workspace_id IS NOT NULL AND workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid);",
    )
    .await?;

    Ok(())
}

async fn down_queue_job_lifecycles(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("queue_job_lifecycles"))
                .to_owned(),
        )
        .await?;

    Ok(())
}

async fn up_queue_job_dispatch_outbox(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table(Alias::new("queue_job_dispatch_outbox"))
                .col(
                    helpers::uuid_col(manager, Alias::new("id"))
                        .not_null()
                        .primary_key(),
                )
                .col(helpers::uuid_col(manager, Alias::new("lifecycle_id")))
                .col(helpers::json_col(manager, Alias::new("payload")).not_null())
                .col(
                    ColumnDef::new(Alias::new("worker_name"))
                        .string()
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("queue_name")).string())
                .col(helpers::json_col(manager, Alias::new("tags")))
                .col(helpers::ts_tz_col(manager, Alias::new("last_attempt_at")))
                .col(helpers::ts_tz_col(manager, Alias::new("deadline_at")))
                .col(helpers::ts_tz_col(manager, Alias::new("published_at")))
                .col(ColumnDef::new(Alias::new("claim_token")).string())
                .col(helpers::ts_tz_col(manager, Alias::new("claim_until")))
                .col(ColumnDef::new(Alias::new("priority")).integer())
                .col(helpers::uuid_col(manager, Alias::new("workspace_id")))
                .to_owned(),
        )
        .await?;
    helpers::grant(
        manager,
        "SELECT, INSERT, UPDATE, DELETE",
        "queue_job_dispatch_outbox",
    )
    .await?;
    helpers::enable_rls_with_policy(
        manager,
        "queue_job_dispatch_outbox",
        "workspace_isolation",
        "workspace_id",
        "app.current_workspace",
        true,
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("queue_job_dispatch_outbox_lifecycle_idx")
                .table(Alias::new("queue_job_dispatch_outbox"))
                .col(Alias::new("lifecycle_id"))
                .to_owned(),
        )
        .await?;

    Ok(())
}

async fn down_queue_job_dispatch_outbox(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("queue_job_dispatch_outbox"))
                .to_owned(),
        )
        .await?;

    Ok(())
}

async fn up_query_embedding_requests(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);
    let mut table = Table::create()
        .table(Alias::new(REQUESTS))
        .col(helpers::uuidv7_pk(manager))
        .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
        .col(ColumnDef::new(Alias::new("query_text")).text().not_null())
        .col(ColumnDef::new(Alias::new("status")).text().not_null())
        .col(helpers::json_col(manager, Alias::new("result_vector")))
        .col(ColumnDef::new(Alias::new("dimensions")).integer())
        .col(ColumnDef::new(Alias::new("model")).text())
        .col(ColumnDef::new(Alias::new("error")).text())
        .col(helpers::ts_tz_col(manager, Alias::new("expires_at")).not_null())
        .col(helpers::ts_tz_col(manager, Alias::new("deadline_at")).not_null())
        .col(helpers::ts_tz_col(manager, Alias::new("completed_at")))
        .col(created_at)
        .col(updated_at)
        .foreign_key(
            ForeignKey::create()
                .name("fk_query_embedding_requests_workspace_id")
                .from(Alias::new(REQUESTS), Alias::new("workspace_id"))
                .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        )
        .to_owned();

    manager
        .create_table(
            table
                .check((
                    Alias::new("query_embedding_requests_status_check"),
                    Expr::cust("status IN ('pending', 'succeeded', 'failed', 'expired')"),
                ))
                .to_owned(),
        )
        .await?;

    for (name, column) in [
        ("query_embedding_requests_workspace_id_idx", "workspace_id"),
        ("query_embedding_requests_expires_at_idx", "expires_at"),
    ] {
        manager
            .create_index(
                Index::create()
                    .name(name)
                    .table(Alias::new(REQUESTS))
                    .col(Alias::new(column))
                    .to_owned(),
            )
            .await?;
    }

    helpers::enable_rls_with_policy(
        manager,
        REQUESTS,
        "workspace_isolation",
        "workspace_id",
        "app.current_workspace",
        false,
    )
    .await?;
    helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", REQUESTS).await?;
    Ok(())
}

async fn down_query_embedding_requests(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("query_embedding_requests"))
                .to_owned(),
        )
        .await?;

    Ok(())
}

const ACTIVE_REINDEX_INDEX: &str = "queue_startup_reindex_active_workspace_idx";

const REQUESTS: &str = "query_embedding_requests";

/// The body of an import waits here until its worker has applied it, so the queue payload names it and never carries it.
async fn up_import_staging(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table(Alias::new("import_staging"))
                .col(helpers::uuid_col(manager, Alias::new("lifecycle_id")).not_null())
                .col(helpers::uuidv7_pk(manager))
                .col(helpers::uuid_col(manager, Alias::new("tenant_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
                .col(ColumnDef::new(Alias::new("body")).text().not_null())
                .col(helpers::created_at(manager))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_import_staging_workspace_id")
                        .from(Alias::new("import_staging"), Alias::new("workspace_id"))
                        .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_import_staging_tenant_id")
                        .from(Alias::new("import_staging"), Alias::new("tenant_id"))
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "import_staging",
        "workspace_isolation",
        "workspace_id",
        "app.current_workspace",
        false,
    )
    .await?;
    helpers::grant(manager, "SELECT, INSERT, DELETE", "import_staging").await
}

async fn down_import_staging(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(Table::drop().table(Alias::new("import_staging")).to_owned())
        .await
}
