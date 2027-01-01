//! A workspace's own embedding provider assignment, for pointing a tenant at a different compute backend than the deployment default.
//!
//! Reads and writes go through `ctx.db` (the migration-role connection), not the RLS-scoped tenant pool: `yorishiro_app` has no GRANT on this table.
//!
//! A missing assignment leaves the deployment-provider fallback to the caller.

use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::controllers::middleware::edition;
use super::super::data::provider::{check_client, check_error, validate_credentials};
use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::workspace_embedding_keys::{ActiveModel, Column, Entity};
use crate::models::access_keys::AuthContext;
use crate::models::entity_embeddings::MAX_EMBEDDING_DIMENSIONS;
use crate::models::iam::policy::Action;
use crate::services::embedding::{
    EmbeddingMetadata, EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    VectorSource,
};
use loco_rs::prelude::async_trait;
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect};
use serde::Serialize;
use uuid::Uuid;

pub(crate) async fn configure(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    request: crate::edition::ee::dtos::embedding::SetEmbeddingKeyRequest,
) -> Result<(), YorishiroError> {
    let workspace_id = actor.require_workspace()?;
    let action = Action::UpdateWorkspaceEmbeddingProvider;
    super::iam::access::workspace_transaction(&ctx.db, actor, action)
        .await?
        .commit()
        .await
        .internal()?;
    let config = OpenAiCompatibleConfig {
        base_url: validate_credentials(ctx, &request.base_url, &request.api_key)?.into(),
        model: request.model,
        api_key: request.api_key,
        dimensions: dimension_count(request.dimensions)?,
        send_dimensions_param: request.send_dimensions_param,
        query_instruction: request.query_instruction,
        document_prefix: request.document_prefix,
    };
    let sample = OpenAiCompatibleProvider::with_client(config.clone(), check_client(ctx)?)
        .embed_as(
            crate::services::embedding::EmbedKind::Document,
            "Provider check",
        )
        .await
        .map_err(|error| check_error(&config.base_url, error))?;
    crate::models::entity_embeddings::validate_vector(&sample, config.dimensions)?;

    let txn = super::iam::access::workspace_transaction(&ctx.db, actor, action).await?;
    let previous = get(&txn, workspace_id).await?;
    let query_only = previous.as_ref().is_some_and(|old| {
        old.base_url == config.base_url
            && old.model == config.model
            && old.api_key == config.api_key
            && old.dimensions == config.dimensions
            && old.send_dimensions_param == config.send_dimensions_param
            && old.document_prefix == config.document_prefix
    });
    if query_only {
        // A query-only change keeps stored document vectors valid, so it skips the revision bump and the reindex.
        Entity::update_many()
            .col_expr(
                Column::QueryInstruction,
                sea_orm::sea_query::Expr::value(config.query_instruction),
            )
            .col_expr(
                Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(crate::data::time::now()),
            )
            .filter(Column::WorkspaceId.eq(workspace_id))
            .exec(&txn)
            .await
            .internal()?;
        txn.commit().await.internal()?;
        return Ok(());
    }
    save(&txn, workspace_id, config).await?;
    crate::workers::reindex::enqueue_reindex(ctx, workspace_id, Some(&txn))
        .await
        .internal()?;
    txn.commit().await.internal()?;
    Ok(())
}

/// Builds the workspace's assigned provider without loading the deployment default.
pub(crate) async fn resolve(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
) -> Result<Option<Arc<dyn EmbeddingProvider>>, YorishiroError> {
    let Some(config) = get(&ctx.db, workspace_id).await? else {
        return Ok(None);
    };
    let settings = crate::data::settings::configured(ctx).internal()?;
    let source = VectorSource::endpoint(&config.base_url, deployment_endpoint(&settings));
    let provider = OpenAiCompatibleProvider::with_client(
        config,
        crate::edition::ee::services::outbound::tenant_client(
            std::time::Duration::from_secs(settings.http_timeouts.embedding_request_seconds),
            &settings.provider_allowed_networks,
        ),
    );
    Ok(Some(Arc::new(StoredKeyProvider {
        provider,
        source,
        store: Arc::downgrade(&ctx.shared_store),
    })))
}

/// The provider built from a workspace's stored key, held to that row when its vectors are published.
struct StoredKeyProvider {
    provider: OpenAiCompatibleProvider,
    source: VectorSource,
    store: std::sync::Weak<loco_rs::app::SharedStore>,
}

impl StoredKeyProvider {
    /// Refuses both publication and further requests to the stored endpoint once the licence lapses.
    fn require_licence(&self) -> Result<(), YorishiroError> {
        if edition::active_in_weak(&self.store) {
            return Ok(());
        }
        Err(YorishiroError::conflict(
            "the licence lapsed; resolve the embedding provider again",
        ))
    }
}

#[async_trait]
impl EmbeddingProvider for StoredKeyProvider {
    async fn check_assignment(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        workspace_id: Uuid,
    ) -> Result<(), YorishiroError> {
        self.require_licence()?;
        if let Some(stored) = Entity::find_by_id(workspace_id).one(txn).await.internal()?
            && (stored.model != self.model_name()
                || usize::try_from(stored.dimensions).ok() != Some(self.dimensions())
                || stored.document_prefix != self.document_prefix())
        {
            return Err(YorishiroError::conflict(
                "embedding provider assignment changed; resolve the provider again",
            ));
        }
        Ok(())
    }

    fn vector_source(&self) -> VectorSource {
        self.source.clone()
    }

    fn document_prefix(&self) -> &str {
        self.provider.document_prefix()
    }

    fn availability(&self) -> crate::services::embedding::EmbeddingProviderAvailability {
        self.provider.availability()
    }

    fn dimensions(&self) -> usize {
        self.provider.dimensions()
    }

    fn model_name(&self) -> String {
        self.provider.model_name()
    }

    fn count_tokens(&self, text: &str) -> u32 {
        self.provider.count_tokens(text)
    }

    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, YorishiroError> {
        self.require_licence()?;
        self.provider.embed_batch(texts).await
    }

    async fn embed_as(
        &self,
        kind: crate::services::embedding::EmbedKind,
        text: &str,
    ) -> Result<Vec<f32>, YorishiroError> {
        self.require_licence()?;
        self.provider.embed_as(kind, text).await
    }
}

/// What a workspace has configured, without the key itself.
///
/// `api_key` is absent rather than masked.
#[derive(Clone, Serialize, sea_orm::FromQueryResult, schemars::JsonSchema)]
#[schemars(rename = "EmbeddingKeyResponse")]
pub(crate) struct EmbeddingKeyDescription {
    pub(crate) query_instruction: String,
    pub(crate) document_prefix: String,
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) dimensions: i32,
    pub(crate) send_dimensions_param: bool,
    /// Always true when present: the row cannot exist without a key.
    /// Callers use the absence of the whole description to mean "not configured".
    pub(crate) configured: bool,
}

fn dimension_count(dimensions: i32) -> Result<usize, YorishiroError> {
    usize::try_from(dimensions)
        .ok()
        .filter(|width| (1..=MAX_EMBEDDING_DIMENSIONS).contains(width))
        .ok_or_else(|| {
            YorishiroError::invalid_input(
                format!("dimensions must be between 1 and {MAX_EMBEDDING_DIMENSIONS}"),
                "set it to the embedding model's own output width",
            )
        })
}

/// The key a stored value holds.
fn open_api_key(stored: String) -> Result<String, YorishiroError> {
    let Some(sealed) = stored.strip_prefix(crate::models::workspace_embedding_keys::SEALED) else {
        return Ok(stored);
    };
    crate::models::access_keys::secret::decrypt(&STANDARD.decode(sealed).internal()?)
}

async fn save(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    config: OpenAiCompatibleConfig,
) -> Result<(), YorishiroError> {
    let api_key =
        crate::models::workspace_embedding_keys::seal(&config.api_key)?.ok_or_else(|| {
            YorishiroError::invalid_input(
                "the deployment cannot store an API key: no credential master key is configured",
                "set YORISHIRO_CREDENTIAL_SECRET_KEY to a base64 32-byte key",
            )
        })?;
    let active = ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        base_url: ActiveValue::Set(config.base_url),
        model: ActiveValue::Set(config.model),
        api_key: ActiveValue::Set(api_key),
        dimensions: ActiveValue::Set(i32::try_from(config.dimensions).internal()?),
        send_dimensions_param: ActiveValue::Set(config.send_dimensions_param),
        query_instruction: ActiveValue::Set(config.query_instruction),
        document_prefix: ActiveValue::Set(config.document_prefix),
        updated_at: ActiveValue::Set(crate::data::time::now().into()),
        ..Default::default()
    };
    super::stamped::upsert(
        conn,
        active,
        [Column::WorkspaceId],
        [
            Column::BaseUrl,
            Column::Model,
            Column::ApiKey,
            Column::Dimensions,
            Column::SendDimensionsParam,
            Column::QueryInstruction,
            Column::DocumentPrefix,
            Column::UpdatedAt,
        ],
    )
    .await?;
    touch_provider_revision(conn, workspace_id).await?;
    Ok(())
}

/// Marks the workspace's embedding provider as changed, which stales in-flight publication and requires a reindex.
async fn touch_provider_revision(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::workspace_workspaces::{
        Column as Workspace, Entity as Workspaces,
    };
    use sea_orm::ExprTrait;
    Workspaces::update_many()
        .col_expr(
            Workspace::EmbeddingRevision,
            sea_orm::sea_query::Expr::col(Workspace::EmbeddingRevision).add(1),
        )
        .col_expr(
            Workspace::EmbeddingReindexing,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(Workspace::Id.eq(workspace_id))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Falls back to the deployment default afterward.
pub(crate) async fn clear(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    let result = Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .exec(conn)
        .await
        .internal()?;
    if result.rows_affected > 0 {
        touch_provider_revision(conn, workspace_id).await?;
    }
    Ok(())
}

pub(crate) async fn remove(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
) -> Result<(), YorishiroError> {
    let workspace_id = actor.require_workspace()?;
    let txn = super::iam::access::workspace_transaction(
        &ctx.db,
        actor,
        Action::DeleteWorkspaceEmbeddingProvider,
    )
    .await?;
    clear(&txn, workspace_id).await?;
    crate::workers::reindex::enqueue_reindex(ctx, workspace_id, Some(&txn))
        .await
        .internal()?;
    txn.commit().await.internal()?;
    Ok(())
}

/// Never includes the key.
pub(crate) async fn describe_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
) -> Result<Option<EmbeddingKeyDescription>, YorishiroError> {
    let txn =
        super::iam::access::workspace_transaction(db, actor, Action::GetWorkspaceEmbeddingProvider)
            .await?;
    describe(&txn, actor.require_workspace()?).await
}

pub(crate) async fn describe(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<EmbeddingKeyDescription>, YorishiroError> {
    Entity::find()
        .select_only()
        .columns([
            Column::BaseUrl,
            Column::Model,
            Column::Dimensions,
            Column::SendDimensionsParam,
            Column::QueryInstruction,
            Column::DocumentPrefix,
        ])
        .expr_as(sea_orm::sea_query::Expr::value(true), "configured")
        .filter(Column::WorkspaceId.eq(workspace_id))
        .into_model::<EmbeddingKeyDescription>()
        .one(conn)
        .await
        .internal()
}

/// Resolves the workspace's provider identity without selecting its secret key.
pub(crate) async fn metadata(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    deployment: Option<&str>,
) -> Result<Option<EmbeddingMetadata>, YorishiroError> {
    describe(conn, workspace_id)
        .await?
        .map(|description| {
            Ok(EmbeddingMetadata {
                source: VectorSource::endpoint(&description.base_url, deployment),
                model: description.model,
                dimensions: usize::try_from(description.dimensions).internal()?,
                document_prefix: description.document_prefix,
            })
        })
        .transpose()
}

/// Kept well under every backend's bind-parameter limit: PostgreSQL allows 65535, and SQLite builds can allow as few as 999.
const METADATA_LOOKUP_CHUNK: usize = 500;

/// Resolves several workspaces' provider identities in batched queries, without selecting the secret keys.
pub(crate) async fn metadata_many(
    conn: &impl ConnectionTrait,
    workspace_ids: &[Uuid],
    deployment: Option<&str>,
) -> Result<BTreeMap<Uuid, EmbeddingMetadata>, YorishiroError> {
    let mut resolved = BTreeMap::new();
    for chunk in workspace_ids.chunks(METADATA_LOOKUP_CHUNK) {
        let rows = Entity::find()
            .select_only()
            .columns([
                Column::WorkspaceId,
                Column::Model,
                Column::Dimensions,
                Column::DocumentPrefix,
                Column::BaseUrl,
            ])
            .filter(Column::WorkspaceId.is_in(chunk.iter().copied()))
            .into_model::<EmbeddingMetadataRow>()
            .all(conn)
            .await
            .internal()?;
        for row in rows {
            let dimensions = usize::try_from(row.dimensions).internal()?;
            resolved.insert(
                row.workspace_id,
                EmbeddingMetadata {
                    source: VectorSource::endpoint(&row.base_url, deployment),
                    model: row.model,
                    dimensions,
                    document_prefix: row.document_prefix,
                },
            );
        }
    }
    Ok(resolved)
}

#[derive(sea_orm::FromQueryResult)]
struct EmbeddingMetadataRow {
    workspace_id: Uuid,
    model: String,
    dimensions: i32,
    document_prefix: String,
    base_url: String,
}

/// The configured deployment endpoint, or `None` when embedding runs in process or not at all.
pub(crate) fn deployment_endpoint(settings: &crate::data::settings::Settings) -> Option<&str> {
    let config = &settings.embedding;
    config.model.as_ref().and(config.base_url.as_deref())
}

/// The credentials themselves, for building a provider.
/// `None` means the workspace has configured none, which the provider lookup reads as "fall back to the deployment default".
pub(crate) async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<OpenAiCompatibleConfig>, YorishiroError> {
    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?;

    row.map(|row| {
        Ok(OpenAiCompatibleConfig {
            base_url: row.base_url,
            api_key: open_api_key(row.api_key)?,
            model: row.model,
            dimensions: usize::try_from(row.dimensions).internal()?,
            send_dimensions_param: row.send_dimensions_param,
            query_instruction: row.query_instruction,
            document_prefix: row.document_prefix,
        })
    })
    .transpose()
}

/// The enterprise resolver: while licensed, a workspace's stored key overrides the deployment provider.
pub(crate) struct StoredEmbeddingKeys;

#[async_trait]
impl crate::models::workspace_embedding_keys::WorkspaceEmbeddingResolver for StoredEmbeddingKeys {
    async fn provider(
        &self,
        ctx: &loco_rs::app::AppContext,
        workspace_id: Uuid,
    ) -> Result<Option<Arc<dyn EmbeddingProvider>>, YorishiroError> {
        if !edition::is_active(ctx) {
            return Ok(None);
        }
        resolve(ctx, workspace_id).await
    }

    async fn metadata(
        &self,
        ctx: &loco_rs::app::AppContext,
        workspace_id: Uuid,
    ) -> Result<Option<EmbeddingMetadata>, YorishiroError> {
        if !edition::is_active(ctx) {
            return Ok(None);
        }
        let settings = crate::data::settings::configured(ctx).internal()?;
        metadata(&ctx.db, workspace_id, deployment_endpoint(&settings)).await
    }

    async fn metadata_many(
        &self,
        ctx: &loco_rs::app::AppContext,
        workspace_ids: &[Uuid],
    ) -> Result<BTreeMap<Uuid, EmbeddingMetadata>, YorishiroError> {
        if !edition::is_active(ctx) {
            return Ok(BTreeMap::new());
        }
        let settings = crate::data::settings::configured(ctx).internal()?;
        metadata_many(&ctx.db, workspace_ids, deployment_endpoint(&settings)).await
    }
}
