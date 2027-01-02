//! Tenant retirement inventory and fenced lifecycle operations.

use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{
    access_keys, compute_chunks, compute_nodes, entity_entities, entity_relations,
    queue_job_dispatch_outbox, queue_job_lifecycles, schema_schemas, template_templates,
    tenant_memberships, workspace_schema_forks, workspace_workspaces,
};

const DISABLED_REASON: &str = "tenant disabled";

/// A secret-free snapshot, not approval for a later destructive operation.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct RetirementInventory {
    pub tenant_id: Uuid,
    pub tenant_name: Option<String>,
    pub disabled_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub delete_scheduled_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub workspace_ids: Vec<Uuid>,
    pub memberships: u64,
    /// External forks must be resolved explicitly before irreversible cleanup.
    pub external_workspace_forks: u64,
    pub access_keys: u64,
    pub jobs: u64,
    pub active_jobs: u64,
    pub dispatches: u64,
    pub entities: u64,
    pub relations: u64,
    pub schemas: u64,
    pub templates: u64,
    /// The root account and the users bound to this tenant are deleted with it.
    pub identity_policy: &'static str,
}

/// # Errors
/// Rejects unauthorized credentials and propagates inventory failures.
pub async fn inventory_as(
    db: &sea_orm::DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
) -> Result<RetirementInventory, YorishiroError> {
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::GetTenantRetirementInventory,
    )
    .await?;
    let snapshot = inventory(&txn, actor.tenant_id).await?;
    txn.rollback().await.internal()?;
    Ok(snapshot)
}

/// Confirmation names the tenant UUID, not a workspace or a mutable display name.
///
/// # Errors
/// Rejects callers other than the tenant root, mismatched confirmation and infrastructure tenants.
/// Database failures roll back disablement, key revocation, work cancellation and audit together.
pub async fn disable_as(
    db: &sea_orm::DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    confirmed_tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    if confirmed_tenant_id != actor.tenant_id
        || confirmed_tenant_id == super::INFRASTRUCTURE_TENANT_ID
    {
        return Err(YorishiroError::invalid_input(
            "tenant retirement confirmation does not match the target",
            "confirm the non-infrastructure tenant UUID explicitly",
        ));
    }
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::DisableTenant,
    )
    .await?;
    // Disabling locks the root out too, so no one else may do it.
    if !crate::models::access_keys::Model::is_root_credential(&txn, actor.access_key_id).await? {
        return Err(YorishiroError::AccessDenied {
            message: "only the tenant root can disable the tenant".into(),
            hint: "sign in as the tenant root".into(),
        });
    }
    disable_in_transaction(&txn, actor.tenant_id, actor.user_id).await?;
    txn.commit().await.internal()
}

/// Disables a confirmed tenant using a trusted operator identity connection.
/// Never expose this operator boundary through a tenant-authenticated transport.
///
/// # Errors
/// Rejects mismatched or infrastructure targets and propagates database failures.
pub async fn disable_by_operator(
    db: &sea_orm::DatabaseConnection,
    tenant_id: Uuid,
    confirmed_tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    if tenant_id != confirmed_tenant_id || tenant_id == super::INFRASTRUCTURE_TENANT_ID {
        return Err(YorishiroError::invalid_input(
            "tenant retirement confirmation does not match the target",
            "confirm the non-infrastructure tenant UUID explicitly",
        ));
    }
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    disable_in_transaction(&txn, tenant_id, None).await?;
    txn.commit().await.internal()
}

/// Re-enables a disabled tenant and cancels a scheduled deletion, using a trusted operator identity connection.
/// Revoked keys, cancelled jobs and removed embedding provider keys stay gone.
///
/// # Errors
/// Rejects mismatched, infrastructure and missing targets and propagates database failures.
pub async fn enable_by_operator(
    db: &sea_orm::DatabaseConnection,
    tenant_id: Uuid,
    confirmed_tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    if tenant_id != confirmed_tenant_id || tenant_id == super::INFRASTRUCTURE_TENANT_ID {
        return Err(YorishiroError::invalid_input(
            "tenant enablement confirmation does not match the target",
            "confirm the non-infrastructure tenant UUID explicitly",
        ));
    }
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    super::Model::find_by_id(&txn, tenant_id).await?;
    super::ActiveModel {
        id: Set(tenant_id),
        disabled_at: Set(None),
        delete_scheduled_at: Set(None),
        ..Default::default()
    }
    .update(&txn)
    .await
    .internal()?;
    txn.commit().await.internal()
}

async fn disable_in_transaction(
    txn: &sea_orm::DatabaseTransaction,
    tenant_id: Uuid,
    actor_user_id: Option<Uuid>,
) -> Result<(), YorishiroError> {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    let tenant = super::Model::find_by_id(txn, tenant_id).await?;
    let newly_disabled = tenant.disabled_at.is_none();
    if newly_disabled {
        super::ActiveModel {
            id: Set(tenant_id),
            disabled_at: Set(Some(crate::data::time::now().fixed_offset())),
            ..Default::default()
        }
        .update(txn)
        .await
        .internal()?;
    }
    access_keys::Entity::revoke_matching(
        txn,
        sea_orm::Condition::all().add(access_keys::Column::TenantId.eq(tenant_id)),
    )
    .await?;
    cancel_work(txn, tenant_id).await?;
    // No request can be served for this tenant again, so its providers' API keys have no further use.
    crate::models::workspace_embedding_keys::Entity::delete_many()
        .filter(
            crate::models::_entities::workspace_embedding_keys::Column::WorkspaceId.in_subquery(
                sea_orm::sea_query::Query::select()
                    .column(workspace_workspaces::Column::Id)
                    .from(workspace_workspaces::Entity)
                    .and_where(workspace_workspaces::Column::TenantId.eq(tenant_id))
                    .to_owned(),
            ),
        )
        .exec(txn)
        .await
        .internal()?;
    if newly_disabled {
        crate::models::tenant_retirement_events::ActiveModel {
            tenant_id: Set(tenant_id),
            actor_user_id: Set(actor_user_id),
            action: Set("disabled".into()),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()?;
    }
    Ok(())
}

/// Irreversibly removes a disabled tenant using a trusted operator identity connection.
/// The root account and the users bound to the tenant are deleted with it; durable retirement evidence is retained.
///
/// # Errors
/// Rejects unconfirmed, active or infrastructure tenants and unresolved external forks.
/// Persistence errors roll back cleanup and its durable evidence together.
pub async fn delete_by_operator(
    db: &sea_orm::DatabaseConnection,
    tenant_id: Uuid,
    confirmed_tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::tenant_retirement_events;

    if tenant_id != confirmed_tenant_id || tenant_id == super::INFRASTRUCTURE_TENANT_ID {
        return Err(YorishiroError::invalid_input(
            "tenant deletion confirmation does not match the target",
            "confirm the non-infrastructure tenant UUID explicitly",
        ));
    }
    let txn = crate::db::begin_write(db).await.internal()?;
    // Serializes quota release with tenant creation, and cleanup with membership and publication writes.
    crate::db::lock_for_update(&txn, "create_tenant")
        .await
        .internal()?;
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    let tenant = super::Entity::find_by_id(tenant_id)
        .one(&txn)
        .await
        .internal()?;
    let Some(tenant) = tenant else {
        let deleted = tenant_retirement_events::Entity::find()
            .filter(tenant_retirement_events::Column::TenantId.eq(tenant_id))
            .filter(tenant_retirement_events::Column::Action.eq("deleted"))
            .one(&txn)
            .await
            .internal()?
            .is_some();
        txn.rollback().await.internal()?;
        return if deleted {
            Ok(())
        } else {
            Err(YorishiroError::not_found("tenant not found"))
        };
    };
    if tenant.disabled_at.is_none() {
        return Err(YorishiroError::Conflict {
            message: "disable the tenant before irreversible deletion".into(),
        });
    }
    delete_disabled_in(&txn, tenant_id).await?;
    txn.commit().await.internal()
}

pub async fn reap_due(
    db: &sea_orm::DatabaseConnection,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64, YorishiroError> {
    use crate::models::_entities::tenant_tenants::Column;
    use sea_orm::sea_query::{Expr, ExprTrait};

    // SQLite stores timestamps as text that may carry different offsets, so both sides compare through `julianday` there.
    let instant = |value| crate::db::dialect::instant(db, value);
    let scheduled = super::Entity::find()
        .filter(Column::DeleteScheduledAt.is_not_null())
        .filter(Column::Id.ne(super::INFRASTRUCTURE_TENANT_ID))
        .filter(instant(Expr::col(Column::DeleteScheduledAt)).lte(instant(Expr::value(now))))
        .all(db)
        .await
        .internal()?;
    let mut deleted = 0u64;
    for candidate in scheduled {
        if candidate
            .delete_scheduled_at
            .is_none_or(|due| due.to_utc() > now)
        {
            continue;
        }
        let tenant_id = candidate.id;
        let txn = crate::db::begin_write(db).await.internal()?;
        crate::db::lock_for_update(&txn, "create_tenant")
            .await
            .internal()?;
        crate::db::lock_tenant_membership(&txn, tenant_id)
            .await
            .internal()?;
        let outcome = async {
            // Read again under the lock: enabling the tenant cancels a schedule this run already picked up.
            if super::Entity::find_by_id(tenant_id)
                .one(&txn)
                .await
                .internal()?
                .and_then(|tenant| tenant.delete_scheduled_at)
                .is_none_or(|due| due.to_utc() > now)
            {
                return Ok(false);
            }
            disable_in_transaction(&txn, tenant_id, None).await?;
            delete_disabled_in(&txn, tenant_id).await?;
            Ok::<bool, YorishiroError>(true)
        }
        .await;
        match outcome {
            Ok(true) => {
                txn.commit().await.internal()?;
                deleted += 1;
            }
            Ok(false) => txn.rollback().await.internal()?,
            Err(err) => {
                txn.rollback().await.internal()?;
                tracing::warn!(
                    tenant_id = %tenant_id,
                    error = %err,
                    "scheduled tenant deletion blocked; retrying on the next run"
                );
            }
        }
    }
    Ok(deleted)
}

/// Deletes a disabled tenant and records the durable evidence inside the caller's transaction.
async fn delete_disabled_in(
    txn: &sea_orm::DatabaseTransaction,
    tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::workspace_schema_fork_heads;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    crate::db::lock_for_update(txn, "schema-fork-cycle")
        .await
        .internal()?;
    let (workspace_ids, external_workspace_forks) = workspace_scope(txn, tenant_id).await?;
    if external_workspace_forks != 0 {
        return Err(YorishiroError::Conflict {
            message: "external workspace forks must be resolved before tenant deletion".into(),
        });
    }
    cancel_work(txn, tenant_id).await?;
    compute_chunks::Entity::delete_many()
        .filter(compute_chunks::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    compute_nodes::Entity::delete_many()
        .filter(compute_nodes::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    access_keys::Entity::delete_many()
        .filter(access_keys::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    workspace_schema_fork_heads::Entity::delete_many()
        .filter(workspace_schema_fork_heads::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    workspace_schema_forks::Entity::delete_many()
        .filter(workspace_schema_forks::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    // Break entity/schema dependencies before workspace cascades run.
    entity_entities::Entity::delete_many()
        .filter(entity_entities::Column::WorkspaceId.is_in(workspace_ids.clone()))
        .exec(txn)
        .await
        .internal()?;
    queue_job_lifecycles::Entity::delete_many()
        .filter(queue_job_lifecycles::Column::WorkspaceId.is_in(workspace_ids))
        .exec(txn)
        .await
        .internal()?;
    crate::models::schema_schemas::detach_origins(
        txn,
        schema_schemas::Column::OriginTemplateId.in_subquery(
            sea_orm::sea_query::Query::select()
                .column(template_templates::Column::Id)
                .from(template_templates::Entity)
                .and_where(template_templates::Column::TenantId.eq(tenant_id))
                .to_owned(),
        ),
    )
    .await?;
    template_templates::Entity::delete_many()
        .filter(template_templates::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    workspace_workspaces::Entity::delete_many()
        .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    let root = root_account(txn, tenant_id).await?;
    // The root row references the membership row, so it comes off before the tenant cascade.
    crate::models::iam_tenant_roots::Entity::delete_by_id(tenant_id)
        .exec(txn)
        .await
        .internal()?;
    super::Entity::delete_by_id(tenant_id)
        .exec(txn)
        .await
        .internal()?;
    if let Some(root) = root {
        crate::models::user_users::Entity::delete_by_id(root.id)
            .exec(txn)
            .await
            .internal()?;
    }
    crate::models::tenant_retirement_events::ActiveModel {
        tenant_id: Set(tenant_id),
        actor_user_id: Set(None),
        action: Set("deleted".into()),
        ..Default::default()
    }
    .insert(txn)
    .await
    .internal()?;
    Ok(())
}

/// Cancels retained background work for a tenant that is already disabled and not the infrastructure tenant.
/// Both callers hold the `tenant-membership` lock and commit this transaction together with disablement and credential revocation.
async fn cancel_work(
    txn: &sea_orm::DatabaseTransaction,
    tenant_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::query_embedding_requests;
    use sea_orm::sea_query::Expr;
    let workspaces = workspace_workspaces::Entity::find()
        .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
        .all(txn)
        .await
        .internal()?
        .into_iter()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    let now = crate::data::time::now();
    queue_job_lifecycles::Entity::update_many()
        .col_expr(
            queue_job_lifecycles::Column::Status,
            Expr::value(
                crate::models::queue_job_lifecycles::LifecycleStatus::Cancelled.as_db_str(),
            ),
        )
        .col_expr(queue_job_lifecycles::Column::CancelledAt, Expr::value(now))
        .col_expr(queue_job_lifecycles::Column::UpdatedAt, Expr::value(now))
        .col_expr(
            queue_job_lifecycles::Column::LeaseUntil,
            Expr::value(Option::<chrono::DateTime<chrono::FixedOffset>>::None),
        )
        .col_expr(
            queue_job_lifecycles::Column::Error,
            Expr::value(DISABLED_REASON),
        )
        .filter(queue_job_lifecycles::Column::WorkspaceId.is_in(workspaces.clone()))
        .filter(queue_job_lifecycles::Column::Status.is_not_in([
            crate::models::queue_job_lifecycles::LifecycleStatus::Completed.as_db_str(),
            crate::models::queue_job_lifecycles::LifecycleStatus::Cancelled.as_db_str(),
        ]))
        .exec(txn)
        .await
        .internal()?;
    queue_job_dispatch_outbox::Entity::delete_many()
        .filter(queue_job_dispatch_outbox::Column::WorkspaceId.is_in(workspaces.clone()))
        .exec(txn)
        .await
        .internal()?;
    query_embedding_requests::Entity::update_many()
        .col_expr(
            query_embedding_requests::Column::Status,
            Expr::value(
                crate::models::query_embedding_requests::QueryEmbeddingStatus::Failed.as_db_str(),
            ),
        )
        .col_expr(
            query_embedding_requests::Column::Error,
            Expr::value(DISABLED_REASON),
        )
        .col_expr(
            query_embedding_requests::Column::CompletedAt,
            Expr::value(now),
        )
        .col_expr(
            query_embedding_requests::Column::UpdatedAt,
            Expr::value(now),
        )
        .filter(query_embedding_requests::Column::WorkspaceId.is_in(workspaces))
        .filter(
            query_embedding_requests::Column::Status.eq(
                crate::models::query_embedding_requests::QueryEmbeddingStatus::Pending.as_db_str(),
            ),
        )
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}

/// The tenant's root account.
///
/// # Errors
/// Propagates database failures.
pub async fn root_account(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<Option<crate::models::user_users::Model>, YorishiroError> {
    let Some(root) = crate::models::iam_tenant_roots::Entity::find_by_id(tenant_id)
        .one(conn)
        .await
        .internal()?
    else {
        return Ok(None);
    };
    crate::models::user_users::Entity::find_by_id(root.user_id)
        .one(conn)
        .await
        .internal()
}

/// The tenant's workspace ids, and how many schema forks of those workspaces belong to other tenants.
async fn workspace_scope(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<(Vec<Uuid>, u64), YorishiroError> {
    let workspace_ids = workspace_workspaces::Entity::find()
        .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
        .order_by_asc(workspace_workspaces::Column::Id)
        .all(conn)
        .await
        .internal()?
        .into_iter()
        .map(|workspace| workspace.id)
        .collect::<Vec<_>>();
    let external_workspace_forks = workspace_schema_forks::Entity::find()
        .filter(workspace_schema_forks::Column::SourceWorkspaceId.is_in(workspace_ids.clone()))
        .filter(workspace_schema_forks::Column::TenantId.ne(tenant_id))
        .count(conn)
        .await
        .internal()?;
    Ok((workspace_ids, external_workspace_forks))
}

/// Inventories one tenant without changing credentials, memberships, jobs or data.
/// This operator entry point requires a trusted identity connection, not a tenant-scoped pool.
///
/// # Errors
/// Rejects the infrastructure tenant and missing tenants, or propagates database failures.
pub async fn inventory(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<RetirementInventory, YorishiroError> {
    if tenant_id == super::INFRASTRUCTURE_TENANT_ID {
        return Err(YorishiroError::invalid_input(
            "the infrastructure tenant cannot be retired",
            "select a non-infrastructure tenant UUID",
        ));
    }
    let tenant = super::Model::find_by_id(conn, tenant_id).await?;
    let (workspace_ids, external_workspace_forks) = workspace_scope(conn, tenant_id).await?;
    let memberships = tenant_memberships::Entity::find()
        .filter(tenant_memberships::Column::TenantId.eq(tenant_id))
        .count(conn)
        .await
        .internal()?;
    let access_keys = access_keys::Entity::find()
        .filter(access_keys::Column::TenantId.eq(tenant_id))
        .filter(access_keys::Column::RevokedAt.is_null())
        .count(conn)
        .await
        .internal()?;
    let jobs_query = queue_job_lifecycles::Entity::find()
        .filter(queue_job_lifecycles::Column::WorkspaceId.is_in(workspace_ids.clone()));
    let jobs = jobs_query.clone().count(conn).await.internal()?;
    let active_jobs = jobs_query
        .filter(
            queue_job_lifecycles::Column::Status
                .is_in(crate::models::queue_job_lifecycles::LifecycleStatus::IN_FLIGHT),
        )
        .count(conn)
        .await
        .internal()?;
    let dispatches = queue_job_dispatch_outbox::Entity::find()
        .filter(queue_job_dispatch_outbox::Column::WorkspaceId.is_in(workspace_ids.clone()))
        .count(conn)
        .await
        .internal()?;
    let entities = entity_entities::Entity::find()
        .filter(entity_entities::Column::WorkspaceId.is_in(workspace_ids.clone()))
        .count(conn)
        .await
        .internal()?;
    let relations = entity_relations::Entity::find()
        .filter(entity_relations::Column::WorkspaceId.is_in(workspace_ids.clone()))
        .count(conn)
        .await
        .internal()?;
    let schemas = schema_schemas::Entity::find()
        .filter(schema_schemas::Column::TenantId.eq(tenant_id))
        .count(conn)
        .await
        .internal()?;
    let templates = template_templates::Entity::find()
        .filter(template_templates::Column::TenantId.eq(tenant_id))
        .count(conn)
        .await
        .internal()?;
    Ok(RetirementInventory {
        tenant_id,
        tenant_name: crate::models::resource_tags::display_name(&tenant.resource_tags)
            .map(str::to_owned),
        disabled_at: tenant.disabled_at,
        delete_scheduled_at: tenant.delete_scheduled_at,
        workspace_ids,
        memberships,
        external_workspace_forks,
        access_keys,
        jobs,
        active_jobs,
        dispatches,
        entities,
        relations,
        schemas,
        templates,
        identity_policy: "delete_root_and_tenant_users",
    })
}
