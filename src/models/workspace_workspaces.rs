//! Workspace model: lifecycle in `operations`, plus the embedding provider assignment and the revision fence that guards vector publication.

use crate::error::OptionExt;
use sea_orm::entity::prelude::*;
use sea_orm::{ExprTrait, QueryOrder, QuerySelect};
use serde::Serialize;

use crate::error::{ResultExt, YorishiroError};
pub use crate::models::_entities::workspace_workspaces::{ActiveModel, Entity, Model};
use crate::models::db_enum::db_enum;

pub(crate) mod inbox;
mod operations;

struct AssignedEmbeddingProvider {
    provider: std::sync::Arc<dyn crate::services::embedding::EmbeddingProvider>,
    revision: i64,
}

#[loco_rs::prelude::async_trait]
impl crate::services::embedding::EmbeddingProvider for AssignedEmbeddingProvider {
    fn document_prefix(&self) -> &str {
        self.provider.document_prefix()
    }
    fn vector_source(&self) -> crate::services::embedding::VectorSource {
        self.provider.vector_source()
    }
    fn workspace_revision(&self) -> Option<i64> {
        Some(self.revision)
    }
    async fn check_assignment(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        workspace_id: Uuid,
    ) -> Result<(), YorishiroError> {
        self.provider.check_assignment(txn, workspace_id).await
    }
    fn dimensions(&self) -> usize {
        self.provider.dimensions()
    }
    fn model_name(&self) -> String {
        self.provider.model_name()
    }
    fn availability(&self) -> crate::services::embedding::EmbeddingProviderAvailability {
        self.provider.availability()
    }
    fn count_tokens(&self, text: &str) -> u32 {
        self.provider.count_tokens(text)
    }
    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, YorishiroError> {
        self.provider.embed_batch(texts).await
    }
    async fn embed_as(
        &self,
        kind: crate::services::embedding::EmbedKind,
        text: &str,
    ) -> Result<Vec<f32>, YorishiroError> {
        self.provider.embed_as(kind, text).await
    }
}

pub(crate) async fn check_embedding_assignment(
    txn: &sea_orm::DatabaseTransaction,
    workspace_id: Uuid,
    provider: &dyn crate::services::embedding::EmbeddingProvider,
) -> Result<(), YorishiroError> {
    if let Some(expected) = provider.workspace_revision()
        && embedding_revision(txn, workspace_id).await? != expected
    {
        return Err(YorishiroError::Conflict {
            message: "workspace changed since provider resolution".into(),
        });
    }
    provider.check_assignment(txn, workspace_id).await
}

/// Reads the generation fencing embedding computation and publication.
pub(crate) async fn embedding_revision(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<i64, YorishiroError> {
    Entity::find()
        .select_only()
        .column(crate::models::_entities::workspace_workspaces::Column::EmbeddingRevision)
        .filter(crate::models::_entities::workspace_workspaces::Column::Id.eq(workspace_id))
        .into_tuple::<i64>()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))
}

pub(crate) async fn embedding_content_revision(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<i64, YorishiroError> {
    Entity::find()
        .select_only()
        .column(crate::models::_entities::workspace_workspaces::Column::EmbeddingContentRevision)
        .filter(crate::models::_entities::workspace_workspaces::Column::Id.eq(workspace_id))
        .into_tuple::<i64>()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))
}

/// Locks the workspace generation for a short publication transaction.
pub(crate) async fn fence_embedding(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    revision: i64,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;
    use sea_orm::sea_query::Expr;
    let tenant_id = get_workspace_tenant(conn, workspace_id).await?;
    crate::db::lock_tenant_membership_shared(conn, tenant_id)
        .await
        .internal()?;
    crate::models::tenant_tenants::Model::require_active(conn, tenant_id).await?;
    let result = Entity::update_many()
        .col_expr(
            Column::EmbeddingRevision,
            Expr::col(Column::EmbeddingRevision),
        )
        .filter(Column::Id.eq(workspace_id))
        .filter(Column::EmbeddingRevision.eq(revision))
        .exec(conn)
        .await
        .internal()?;
    if result.rows_affected != 1 {
        return Err(YorishiroError::Conflict {
            message: "workspace changed while embeddings were being computed; retry the operation"
                .into(),
        });
    }
    Ok(())
}

/// Resolves the workspace override on each delivery, falling back to the process's deployment provider.
pub(crate) async fn embedding_provider(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
) -> Result<Option<std::sync::Arc<dyn crate::services::embedding::EmbeddingProvider>>, YorishiroError>
{
    let revision = embedding_revision(&ctx.db, workspace_id).await?;
    let provider = crate::models::workspace_embedding_keys::configured_provider(ctx, workspace_id)
        .await?
        .or_else(|| {
            ctx.shared_store
                .get::<std::sync::Arc<dyn crate::services::embedding::EmbeddingProvider>>()
        });
    if embedding_revision(&ctx.db, workspace_id).await? != revision {
        return Err(YorishiroError::Conflict {
            message: "workspace changed during provider resolution".into(),
        });
    }
    Ok(provider.map(|provider| {
        std::sync::Arc::new(AssignedEmbeddingProvider { provider, revision })
            as std::sync::Arc<dyn crate::services::embedding::EmbeddingProvider>
    }))
}

/// Resolves the effective workspace or deployment embedding identity without constructing a provider.
pub(crate) async fn effective_embedding_metadata(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
    settings: &crate::data::settings::Settings,
) -> Result<Option<crate::services::embedding::EmbeddingMetadata>, YorishiroError> {
    if let Some(metadata) =
        crate::models::workspace_embedding_keys::configured_metadata(ctx, workspace_id).await?
    {
        return Ok(Some(metadata));
    }
    crate::services::embedding::deployment_embedding_metadata(settings)
        .map_err(YorishiroError::Internal)
}

pub(crate) use operations::{
    begin_scope, begin_write_scope, delete_workspace, get_workspace, get_workspace_in_tenant,
    get_workspace_tenant,
};

pub(crate) fn ids_for_tenant(tenant_id: Uuid) -> sea_orm::sea_query::SelectStatement {
    use sea_orm::QueryTrait;

    use crate::models::_entities::workspace_workspaces::Column;
    Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::TenantId.eq(tenant_id))
        .into_query()
}

crate::models::stamped::stamped_behavior!(id, created);

/// The source the workspace's queries and writes embed with right now.
pub(crate) async fn effective_vector_source(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
) -> Result<crate::services::embedding::VectorSource, YorishiroError> {
    let settings = crate::data::settings::configured(ctx).internal()?;
    Ok(effective_embedding_metadata(ctx, workspace_id, &settings)
        .await?
        .map_or_else(Default::default, |metadata| metadata.source))
}

#[derive(Clone, sea_orm::FromQueryResult)]
pub(crate) struct EmbeddingChainRow {
    pub(crate) embedding_model: Option<String>,
    pub(crate) embedding_dimensions: Option<i32>,
}

#[derive(Clone, sea_orm::FromQueryResult)]
pub struct StartupReindexRow {
    pub id: Uuid,
    pub embedding_model: Option<String>,
    pub embedding_dimensions: Option<i32>,
    pub embedding_reindexing: bool,
    pub embedding_document_prefix: String,
    pub embedding_source: Option<String>,
}

impl StartupReindexRow {
    pub(crate) fn needs_reindex(
        &self,
        model: &str,
        dimensions: usize,
        prefix: &str,
        source: &crate::services::embedding::VectorSource,
    ) -> bool {
        self.is_stamped_with_other_embedding(model, dimensions)
            || self.has_other_document_prefix(prefix)
            || self.has_other_source(source)
    }

    /// Whether the stored vectors come from an endpoint `source` cannot be compared with.
    #[must_use]
    pub fn has_other_source(&self, source: &crate::services::embedding::VectorSource) -> bool {
        self.embedding_model.is_some() && !source.accepts(self.embedding_source.as_deref())
    }

    /// Compares document preprocessing independently of query-only instructions.
    #[must_use]
    pub fn has_other_document_prefix(&self, prefix: &str) -> bool {
        self.embedding_model.is_some() && self.embedding_document_prefix != prefix
    }
    /// Whether the workspace's stored vectors differ from the effective provider identity.
    /// A workspace with no stamp has no vectors to replace: its first write stamps it.
    #[must_use]
    pub fn is_stamped_with_other_embedding(&self, provider_model: &str, dimensions: usize) -> bool {
        self.embedding_reindexing
            || self.embedding_model.as_deref().is_some_and(|model| {
                model != provider_model
                    || self
                        .embedding_dimensions
                        .is_none_or(|width| usize::try_from(width).ok() != Some(dimensions))
            })
    }
}

pub(crate) async fn embedding_chain(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<EmbeddingChainRow>, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;

    Entity::find()
        .select_only()
        .column(Column::EmbeddingModel)
        .column(Column::EmbeddingDimensions)
        .filter(Column::Id.eq(workspace_id))
        .into_model::<EmbeddingChainRow>()
        .one(conn)
        .await
        .internal()
}

/// Starts a reindex generation while the caller holds the workspace revision fence.
pub(crate) async fn mark_reindex_started(
    txn: &sea_orm::DatabaseTransaction,
    workspace: Uuid,
    revision: i64,
) -> Result<i64, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;
    use sea_orm::sea_query::Expr;

    let next = revision
        .checked_add(1)
        .ok_or_else(|| YorishiroError::Internal("workspace embedding revision exhausted".into()))?;
    Entity::update_many()
        .col_expr(Column::EmbeddingRevision, Expr::value(next))
        .col_expr(Column::EmbeddingReindexing, Expr::value(true))
        .filter(Column::Id.eq(workspace))
        .exec(txn)
        .await
        .internal()?;
    Ok(next)
}

pub(crate) async fn embedding_reindexing(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<bool, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;

    let row = Entity::find()
        .select_only()
        .column(Column::EmbeddingReindexing)
        .filter(Column::Id.eq(workspace_id))
        .into_tuple::<bool>()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))?;
    Ok(row)
}

pub(crate) async fn stamped_for_reindex(
    conn: &impl ConnectionTrait,
) -> Result<Vec<StartupReindexRow>, YorishiroError> {
    use crate::models::_entities::tenant_tenants as tenants;
    use crate::models::_entities::workspace_workspaces::Column;
    use sea_orm::QueryTrait;

    startup_reindex_rows()
        .filter(
            Column::TenantId.in_subquery(
                tenants::Entity::find()
                    .select_only()
                    .column(tenants::Column::Id)
                    .filter(tenants::Column::DisabledAt.is_null())
                    .into_query(),
            ),
        )
        .filter(
            Column::EmbeddingModel
                .is_not_null()
                .or(Column::EmbeddingReindexing.eq(true)),
        )
        .into_model::<StartupReindexRow>()
        .all(conn)
        .await
        .internal()
}

pub(crate) async fn startup_reindex_needed(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    provider: &dyn crate::services::embedding::EmbeddingProvider,
) -> Result<bool, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;

    let row = startup_reindex_rows()
        .filter(Column::Id.eq(workspace_id))
        .into_model::<StartupReindexRow>()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))?;
    Ok(row.needs_reindex(
        &provider.model_name(),
        provider.dimensions(),
        provider.document_prefix(),
        &provider.vector_source(),
    ))
}

fn startup_reindex_rows() -> Select<Entity> {
    use crate::models::_entities::workspace_workspaces::Column;

    Entity::find().select_only().columns([
        Column::Id,
        Column::EmbeddingModel,
        Column::EmbeddingDimensions,
        Column::EmbeddingReindexing,
        Column::EmbeddingDocumentPrefix,
        Column::EmbeddingSource,
    ])
}

pub(crate) async fn list_for_actor(
    conn: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
) -> Result<Vec<WorkspaceRecord>, YorishiroError> {
    use crate::models::_entities::schema_bodies as bodies;
    use crate::models::iam::policy::{Action, Resource};
    let txn = crate::db::begin_write(conn).await.internal()?;
    let evaluation = crate::models::iam::access::IamEvaluation::load(&txn, actor).await?;
    evaluation
        .require(
            Action::ListWorkspaces,
            Resource::Tenant {
                tenant_id: actor.tenant_id,
            },
        )
        .await?;
    let candidates = Entity::find()
        .filter(
            crate::models::_entities::workspace_workspaces::Column::TenantId.eq(actor.tenant_id),
        )
        .find_also_related(bodies::Entity)
        .order_by_asc(crate::models::_entities::workspace_workspaces::Column::CreatedAt)
        .order_by_asc(crate::models::_entities::workspace_workspaces::Column::Id)
        .all(&txn)
        .await
        .internal()?;
    let mut records = Vec::new();
    for (workspace, body) in candidates {
        match evaluation
            .require(
                Action::GetWorkspace,
                Resource::Workspace {
                    tenant_id: actor.tenant_id,
                    workspace_id: workspace.id,
                },
            )
            .await
        {
            Ok(()) => {
                let mut record = WorkspaceRecord::try_from(workspace)?;
                record.schema_id = body.map(|row| row.id);
                records.push(record);
            }
            Err(YorishiroError::AccessDenied { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    txn.commit().await.internal()?;
    Ok(records)
}

pub(crate) async fn get_for_actor(
    conn: &sea_orm::DatabaseTransaction,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
) -> Result<Model, YorishiroError> {
    crate::models::iam::access::check_workspace_target(conn, actor, workspace_id).await?;
    crate::models::iam::access::require_iam_action(
        conn,
        actor,
        crate::models::iam::policy::Action::GetWorkspace,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await
    .map_err(|error| crate::models::iam::access::hide_inferred_resource(true, error))?;
    get_workspace(conn, workspace_id)
        .await
        .map_err(|error| crate::models::iam::access::hide_inferred_resource(true, error))
}

pub(crate) async fn update_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
    input: crate::dtos::workspaces::UpdateWorkspaceRequest,
) -> Result<WorkspaceRecord, YorishiroError> {
    use sea_orm::ActiveValue::Set;
    let txn = crate::db::begin_write(db).await.internal()?;
    let workspace = get_workspace_in_tenant(&txn, actor.tenant_id, id).await?;
    if !input.max_entities.is_keep() {
        // A cap update requires the exclusive tenant lock before the workspace authorization takes a shared hold.
        crate::db::lock_tenant_membership(&txn, actor.tenant_id)
            .await
            .internal()?;
    }
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        crate::models::iam::policy::Action::UpdateWorkspace,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id: id,
        },
    )
    .await?;
    if matches!(input.max_entities, crate::dtos::common::NullableUpdate::Replace(Some(limit)) if limit < 0)
    {
        return Err(YorishiroError::Conflict {
            message: "max_entities must not be negative".into(),
        });
    }
    if !input.max_entities.is_keep() {
        // Manual quota policy belongs to the tenant, not a delegated workspace administrator.
        crate::models::iam::access::require_iam_action(
            &txn,
            actor,
            crate::models::iam::policy::Action::UpdateTenant,
            crate::models::iam::policy::Resource::Tenant {
                tenant_id: actor.tenant_id,
            },
        )
        .await?;
    }
    let tags = if input.resource_tags.is_empty() {
        None
    } else {
        // Re-read after taking the lock so concurrent updates to different tag keys compose.
        crate::db::lock_for_update(&txn, &format!("workspace-resource-tags:{id}"))
            .await
            .internal()?;
        let mut tags = get_workspace_in_tenant(&txn, actor.tenant_id, id)
            .await?
            .resource_tags;
        crate::models::resource_tags::apply_changes(
            &mut tags,
            input.resource_tags,
            crate::models::resource_tags::Keys::Exact,
        )?;
        Some(tags)
    };
    let mut active: ActiveModel = workspace.into();
    if let crate::dtos::common::NullableUpdate::Replace(cap) = input.max_entities {
        active.max_entities = Set(cap);
    }
    if let Some(tags) = tags {
        active.resource_tags = Set(tags);
    }
    let saved = active.update(&txn).await.internal()?;
    crate::models::api_events::record(
        actor,
        crate::models::iam::policy::Action::UpdateWorkspace,
        &serde_json::json!({"target": crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id: id,
        }.yrn()}),
    )?;
    let mut record = WorkspaceRecord::try_from(saved)?;
    record.schema_id = super::schema_bodies::workspace_schema_id(&txn, id).await?;
    txn.commit().await.internal()?;
    Ok(record)
}

/// The resource policy of each workspace of the tenant that has one.
pub(crate) async fn resource_policies(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<std::collections::HashMap<Uuid, serde_json::Value>, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;

    Ok(Entity::find()
        .select_only()
        .column(Column::Id)
        .column(Column::ResourcePolicy)
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::ResourcePolicy.is_not_null())
        .into_tuple::<(Uuid, serde_json::Value)>()
        .all(conn)
        .await
        .internal()?
        .into_iter()
        .collect())
}

/// Checks the resource policy and binds its named principals to user IDs before storage.
async fn bind_resource_policy(
    txn: &sea_orm::DatabaseTransaction,
    tenant_id: Uuid,
    workspace_id: Uuid,
    mut document: serde_json::Value,
) -> Result<serde_json::Value, YorishiroError> {
    use crate::models::_entities::user_users;
    use crate::models::iam::{names, policy::Policy};
    use crate::models::iam_policy_versions::one_or_many_mut;

    // Rejects a document of the wrong shape, so the edits below only meet the right one.
    Policy::workspace_ids(&document.to_string())?;
    let not_found = || {
        YorishiroError::invalid_input(
            "Principal is not a user of this tenant",
            "Name an existing user by its YRN, or use *",
        )
    };
    let by_name = format!("yrn:iam:{tenant_id}:user/");
    let by_id = names::user_id_yrn_prefix(tenant_id);
    for statement in one_or_many_mut(&mut document["Statement"]) {
        let Some(principals) = statement.get_mut("Principal") else {
            continue;
        };
        for principal in one_or_many_mut(principals) {
            let Some(text) = principal.as_str() else {
                continue;
            };
            if let Some(name) = text.strip_prefix(&by_name) {
                let user_id = user_users::Entity::find()
                    .select_only()
                    .column(user_users::Column::Id)
                    .filter(user_users::Column::TenantId.eq(tenant_id))
                    .filter(user_users::Column::UserNameKey.eq(names::name_key(name)))
                    .into_tuple::<Uuid>()
                    .one(txn)
                    .await
                    .internal()?
                    .ok_or_else(not_found)?;
                *principal = format!("{by_id}{user_id}").into();
            } else if let Some(id) = text.strip_prefix(&by_id) {
                let user_id = Uuid::parse_str(id).map_err(|_| not_found())?;
                if !crate::models::tenant_memberships::is_member(txn, tenant_id, user_id).await? {
                    return Err(not_found());
                }
            }
        }
    }
    Policy::parse_resource(&document.to_string(), tenant_id, workspace_id, None)?;
    Ok(document)
}

/// Opens a write transaction on a workspace of the caller's tenant and checks a resource policy action on it.
async fn begin_resource_policy(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    action: crate::models::iam::policy::Action,
) -> Result<(sea_orm::DatabaseTransaction, Model), YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    let workspace = get_workspace_in_tenant(&txn, actor.tenant_id, workspace_id).await?;
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        action,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await?;
    Ok((txn, workspace))
}

/// Replaces or removes the stored resource policy, records the change and commits.
async fn save_resource_policy(
    txn: sea_orm::DatabaseTransaction,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    action: crate::models::iam::policy::Action,
    document: Option<serde_json::Value>,
) -> Result<(), YorishiroError> {
    use sea_orm::ActiveValue::{Set, Unchanged};

    ActiveModel {
        id: Unchanged(workspace_id),
        resource_policy: Set(document),
        ..Default::default()
    }
    .update(&txn)
    .await
    .internal()?;
    crate::models::api_events::record(
        actor,
        action,
        &serde_json::json!({"target": crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        }.yrn()}),
    )?;
    txn.commit().await.internal()
}

pub(crate) async fn resource_policy_for_actor(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
) -> Result<serde_json::Value, YorishiroError> {
    let action = crate::models::iam::policy::Action::GetWorkspacePolicy;
    let (txn, workspace) = begin_resource_policy(db, actor, workspace_id, action).await?;
    txn.commit().await.internal()?;
    workspace
        .resource_policy
        .or_not_found("workspace has no resource policy")
}

pub(crate) async fn put_resource_policy_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    document: serde_json::Value,
) -> Result<serde_json::Value, YorishiroError> {
    let action = crate::models::iam::policy::Action::PutWorkspacePolicy;
    let (txn, _) = begin_resource_policy(db, actor, workspace_id, action).await?;
    let document = bind_resource_policy(&txn, actor.tenant_id, workspace_id, document).await?;
    save_resource_policy(txn, actor, workspace_id, action, Some(document.clone())).await?;
    Ok(document)
}

pub(crate) async fn delete_resource_policy_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    let action = crate::models::iam::policy::Action::DeleteWorkspacePolicy;
    let (txn, workspace) = begin_resource_policy(db, actor, workspace_id, action).await?;
    if workspace.resource_policy.is_none() {
        return Ok(());
    }
    save_resource_policy(txn, actor, workspace_id, action, None).await
}

/// Reads the workspace's versioning state.
pub(crate) async fn versioning(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<WorkspaceVersioning, YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;

    let raw = Entity::find_by_id(workspace_id)
        .select_only()
        .column(Column::Versioning)
        .into_tuple::<String>()
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found("workspace was not found"))?;
    WorkspaceVersioning::from_stored(&raw)
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WorkspaceVersioningRecord {
    pub(crate) workspace_id: Uuid,
    pub(crate) versioning: WorkspaceVersioning,
}

pub(crate) async fn versioning_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
) -> Result<WorkspaceVersioningRecord, YorishiroError> {
    let txn = crate::db::begin_write(&ctx.db).await.internal()?;
    let workspace = get_workspace_in_tenant(&txn, actor.tenant_id, workspace_id).await?;
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        crate::models::iam::policy::Action::GetWorkspaceVersioning,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await?;
    let versioning = WorkspaceVersioning::from_stored(&workspace.versioning)?;
    txn.commit().await.internal()?;
    Ok(WorkspaceVersioningRecord {
        workspace_id,
        versioning,
    })
}

/// Changes the workspace's versioning state.
///
/// Enabling is one-way: once enabled, the workspace can only move between `enabled` and `suspended`.
/// Suspending keeps every version and overwrites the live state; enabling again resumes history.
pub(crate) async fn put_versioning_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    requested: WorkspaceVersioning,
) -> Result<WorkspaceVersioningRecord, YorishiroError> {
    use sea_orm::ActiveValue::{Set, Unchanged};

    let txn = crate::db::begin_write(db).await.internal()?;
    let workspace = get_workspace_in_tenant(&txn, actor.tenant_id, workspace_id).await?;
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        crate::models::iam::policy::Action::PutWorkspaceVersioning,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await?;
    let current = WorkspaceVersioning::from_stored(&workspace.versioning)?;
    let allowed = match (current, requested) {
        (
            WorkspaceVersioning::Disabled | WorkspaceVersioning::Suspended,
            WorkspaceVersioning::Enabled,
        )
        | (WorkspaceVersioning::Enabled, WorkspaceVersioning::Suspended) => true,
        (current, requested) if current == requested => true,
        _ => false,
    };
    if !allowed {
        return Err(YorishiroError::Conflict {
            message: format!(
                "workspace versioning cannot move from {} to {}; enabling is one-way and suspension only follows enablement",
                current.as_db_str(),
                requested.as_db_str()
            ),
        });
    }
    if current != requested {
        ActiveModel {
            id: Unchanged(workspace_id),
            versioning: Set(requested.as_db_str().to_owned()),
            ..Default::default()
        }
        .update(&txn)
        .await
        .internal()?;
        crate::models::api_events::record(
            actor,
            crate::models::iam::policy::Action::PutWorkspaceVersioning,
            &serde_json::json!({"target": crate::models::iam::policy::Resource::Workspace {
                tenant_id: actor.tenant_id,
                workspace_id,
            }.yrn(), "versioning": requested.as_db_str()}),
        )?;
    }
    txn.commit().await.internal()?;
    Ok(WorkspaceVersioningRecord {
        workspace_id,
        versioning: requested,
    })
}

pub(crate) async fn detail_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<crate::dtos::workspaces::WorkspaceDetail, YorishiroError> {
    let authorization = crate::db::begin_write(&ctx.db).await.internal()?;
    let workspace = get_for_actor(&authorization, actor, id).await?;
    let txn = crate::db::begin_workspace(ctx, workspace.tenant_id, workspace.id).await?;
    let entity_count = crate::models::entity_entities::count(&txn, id).await?;
    let relation_count = crate::models::entity_relations::count(&txn, id).await?;
    let schema_count = crate::models::schema_schemas::count_active(&txn, id).await?;
    let schema_id = super::schema_bodies::workspace_schema_id(&txn, id).await?;
    let revision = embedding_revision(&txn, id).await?;
    let failed_embeddings =
        crate::models::entity_embeddings::count_failed_embeddings(&txn, id, revision).await?;
    txn.commit().await.internal()?;
    authorization.commit().await.internal()?;
    // The plan caps may open their own connection, so resolve them after this request has released both of its transactions.
    let quotas = crate::data::quotas::for_tenant(ctx, workspace.tenant_id).await?;
    let created_at = crate::data::time::render(ctx, &workspace.created_at);
    let record = WorkspaceRecord::try_from(workspace)?.present(ctx).await?;
    Ok(crate::dtos::workspaces::WorkspaceDetail {
        id,
        tenant_id: record.tenant_id,
        yrn: record.yrn,
        name: record.name,
        resource_tags: record.resource_tags,
        max_entities: record.max_entities,
        effective_max_entities: crate::data::quotas::effective_limit(
            record.max_entities,
            quotas.entities,
        ),
        schema_id,
        versioning: record.versioning,
        embedding_model: record.embedding_model,
        embedding_dimensions: record.embedding_dimensions,
        created_at,
        entity_count,
        relation_count,
        schema_count,
        failed_embeddings,
    })
}

/// Reports what deleting a workspace removes and whether this caller's delete would be refused, without changing anything.
/// Reading the counts needs the same permission as reading the workspace.
pub(crate) async fn deletion_preview_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<crate::dtos::workspaces::WorkspaceDeletionPreview, YorishiroError> {
    use crate::models::iam::policy::{Action, Resource};

    let authorization = crate::db::begin_write(&ctx.db).await.internal()?;
    let workspace = get_for_actor(&authorization, actor, id).await?;
    let may_delete = crate::models::iam::access::permits_iam_action(
        &authorization,
        actor,
        Action::DeleteWorkspace,
        Resource::Workspace {
            tenant_id: workspace.tenant_id,
            workspace_id: id,
        },
    )
    .await?;
    let remaining = Entity::find()
        .filter(
            crate::models::_entities::workspace_workspaces::Column::TenantId
                .eq(workspace.tenant_id),
        )
        .count(&authorization)
        .await
        .internal()?;
    let txn = crate::db::begin_workspace(ctx, workspace.tenant_id, workspace.id).await?;
    let entity_count = crate::models::entity_entities::count_including_deleted(&txn, id).await?;
    let relation_count = crate::models::entity_relations::count(&txn, id).await?;
    let schema_count = crate::models::schema_schemas::count_all(&txn, id).await?;
    txn.commit().await.internal()?;
    authorization.commit().await.internal()?;
    let blocked_reason = if !may_delete {
        Some("these credentials are not allowed to delete this workspace".to_owned())
    } else if remaining <= 1 {
        Some("the tenant's only remaining workspace cannot be deleted".to_owned())
    } else {
        None
    };
    Ok(crate::dtos::workspaces::WorkspaceDeletionPreview {
        id,
        entity_count,
        relation_count,
        schema_count,
        reversible: false,
        can_delete: blocked_reason.is_none(),
        blocked_reason,
    })
}

pub(crate) async fn stamp_embedding_if_missing(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    model: String,
    dimensions: i32,
    document_prefix: &str,
    source: &crate::services::embedding::VectorSource,
) -> Result<(), YorishiroError> {
    use sea_orm::sea_query::Expr;

    Entity::update_many()
        .col_expr(
            crate::models::_entities::workspace_workspaces::Column::EmbeddingSource,
            Expr::value(source.record()),
        )
        .col_expr(
            crate::models::_entities::workspace_workspaces::Column::EmbeddingDocumentPrefix,
            Expr::value(document_prefix),
        )
        .col_expr(
            crate::models::_entities::workspace_workspaces::Column::EmbeddingModel,
            Expr::value(model),
        )
        .col_expr(
            crate::models::_entities::workspace_workspaces::Column::EmbeddingDimensions,
            Expr::value(dimensions),
        )
        .filter(crate::models::_entities::workspace_workspaces::Column::Id.eq(workspace_id))
        .filter(crate::models::_entities::workspace_workspaces::Column::EmbeddingModel.is_null())
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// API-facing workspace record with a typed status.
#[derive(Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct WorkspaceRecord {
    #[serde(rename = "workspace_id")]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub yrn: String,
    pub name: String,
    #[schemars(with = "std::collections::BTreeMap<String, String>")]
    pub resource_tags: serde_json::Value,
    pub max_entities: Option<i32>,
    pub status: WorkspaceStatus,
    pub versioning: WorkspaceVersioning,
    pub embedding_model: Option<String>,
    pub embedding_dimensions: Option<i32>,
    pub schema_id: Option<Uuid>,
    pub created_at: chrono::DateTime<chrono::FixedOffset>,
}

impl WorkspaceRecord {
    /// The record as a caller sees it: the display timezone, and the embedding the workspace uses.
    /// The stored model is stamped by the first embedded write, so a workspace that has none yet would read as having no embedding although the deployment default applies.
    pub(crate) async fn present(
        self,
        ctx: &loco_rs::app::AppContext,
    ) -> Result<Self, YorishiroError> {
        Ok(Self::present_many(vec![self], ctx).await?.remove(0))
    }

    /// Presents the record of a committed write, which a failed embedding lookup must not report as failed.
    pub(crate) async fn present_committed(self, ctx: &loco_rs::app::AppContext) -> Self {
        match self.clone().present(ctx).await {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(workspace_id = %self.id, error = %error, "could not resolve the embedding of a saved workspace");
                self.with_rendered_time(ctx)
            }
        }
    }

    /// Presents a list: every workspace without a stored embedding resolves its identity in one lookup.
    pub(crate) async fn present_many(
        records: Vec<Self>,
        ctx: &loco_rs::app::AppContext,
    ) -> Result<Vec<Self>, YorishiroError> {
        let records: Vec<Self> = records
            .into_iter()
            .map(|record| record.with_rendered_time(ctx))
            .collect();
        let settings = crate::data::settings::configured(ctx).internal()?;
        let missing: Vec<Uuid> = records
            .iter()
            .filter(|record| record.embedding_model.is_none())
            .map(|record| record.id)
            .collect();
        if missing.is_empty() {
            return Ok(records);
        }
        let overrides =
            crate::models::workspace_embedding_keys::configured_metadata_many(ctx, &missing)
                .await?;
        // Resolved only when some workspace falls back to it, so a broken deployment setting does not fail the others.
        let deployment = if missing.iter().all(|id| overrides.contains_key(id)) {
            None
        } else {
            crate::services::embedding::deployment_embedding_metadata(&settings).internal()?
        };
        Ok(records
            .into_iter()
            .map(|record| {
                if record.embedding_model.is_some() {
                    return record;
                }
                let metadata = overrides.get(&record.id).or(deployment.as_ref());
                record.with_metadata(metadata)
            })
            .collect())
    }

    fn with_rendered_time(mut self, ctx: &loco_rs::app::AppContext) -> Self {
        self.created_at = crate::data::time::render(ctx, &self.created_at).fixed_offset();
        self
    }

    fn with_metadata(
        mut self,
        metadata: Option<&crate::services::embedding::EmbeddingMetadata>,
    ) -> Self {
        if let Some(metadata) = metadata {
            self.embedding_model = Some(metadata.model.clone());
            self.embedding_dimensions = i32::try_from(metadata.dimensions).ok();
        }
        self
    }
}

impl TryFrom<Model> for WorkspaceRecord {
    type Error = YorishiroError;

    fn try_from(model: Model) -> Result<Self, Self::Error> {
        let status = WorkspaceStatus::from_db_str(&model.status).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown workspace status: {}", model.status).into())
        })?;
        Ok(Self {
            id: model.id,
            tenant_id: model.tenant_id,
            yrn: crate::models::iam::policy::Resource::Workspace {
                tenant_id: model.tenant_id,
                workspace_id: model.id,
            }
            .yrn(),
            name: model.name,
            resource_tags: model.resource_tags,
            max_entities: model.max_entities,
            status,
            versioning: WorkspaceVersioning::from_stored(&model.versioning)?,
            embedding_model: model.embedding_model,
            embedding_dimensions: model.embedding_dimensions,
            schema_id: None,
            created_at: model.created_at,
        })
    }
}

db_enum! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorkspaceStatus {
        SchemaPending = "schema_pending",
        Active = "active",
    }
}

db_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum WorkspaceVersioning {
        Disabled = "disabled",
        Enabled = "enabled",
        Suspended = "suspended",
    }
}

impl WorkspaceVersioning {
    /// An unknown stored value is an internal error, never a default.
    fn from_stored(raw: &str) -> Result<Self, YorishiroError> {
        Self::from_db_str(raw).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown workspace versioning: {raw}").into())
        })
    }
}

/// Whether the workspace is still waiting for its first schema.
pub(crate) async fn is_schema_pending(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<bool, YorishiroError> {
    let status = Entity::find_by_id(workspace_id)
        .one(conn)
        .await
        .internal()?
        .map(|model| model.status);

    Ok(status.is_some_and(|s| s == WorkspaceStatus::SchemaPending.as_db_str()))
}

pub(super) async fn set_schema_status(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    status: WorkspaceStatus,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::workspace_workspaces::Column;
    Entity::update_many()
        .col_expr(Column::Status, Expr::value(status.as_db_str()))
        .filter(Column::Id.eq(workspace_id))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}
