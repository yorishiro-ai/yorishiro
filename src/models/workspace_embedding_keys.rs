pub use crate::models::_entities::workspace_embedding_keys::{ActiveModel, Entity, Model};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;
use uuid::Uuid;

use crate::YorishiroError;
use crate::services::embedding::{EmbeddingMetadata, EmbeddingProvider};

impl fmt::Debug for Model {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceEmbeddingKey")
            .field("workspace_id", &self.workspace_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("dimensions", &self.dimensions)
            .field("send_dimensions_param", &self.send_dimensions_param)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

crate::models::stamped::stamped_behavior!(created, updated);

/// Supplies a workspace's own embedding identity.
///
/// An edition installs one in `shared_store`; without one every workspace uses the deployment's provider.
#[async_trait]
pub(crate) trait WorkspaceEmbeddingResolver: Send + Sync {
    async fn provider(
        &self,
        ctx: &AppContext,
        workspace_id: Uuid,
    ) -> Result<Option<Arc<dyn EmbeddingProvider>>, YorishiroError>;

    async fn metadata(
        &self,
        ctx: &AppContext,
        workspace_id: Uuid,
    ) -> Result<Option<EmbeddingMetadata>, YorishiroError>;

    /// The overrides of several workspaces at once; a resolver that stores them batches the lookup.
    async fn metadata_many(
        &self,
        ctx: &AppContext,
        workspace_ids: &[Uuid],
    ) -> Result<BTreeMap<Uuid, EmbeddingMetadata>, YorishiroError> {
        let mut resolved = BTreeMap::new();
        for workspace_id in workspace_ids {
            if let Some(metadata) = self.metadata(ctx, *workspace_id).await? {
                resolved.insert(*workspace_id, metadata);
            }
        }
        Ok(resolved)
    }
}

/// The workspace override on the deployment provider, when an edition supplies one.
pub(crate) async fn configured_provider(
    ctx: &AppContext,
    workspace_id: Uuid,
) -> Result<Option<Arc<dyn EmbeddingProvider>>, YorishiroError> {
    match ctx
        .shared_store
        .get::<Arc<dyn WorkspaceEmbeddingResolver>>()
    {
        Some(resolver) => resolver.provider(ctx, workspace_id).await,
        None => Ok(None),
    }
}

/// The workspace override on the deployment embedding identity, when an edition supplies one.
pub(crate) async fn configured_metadata(
    ctx: &AppContext,
    workspace_id: Uuid,
) -> Result<Option<EmbeddingMetadata>, YorishiroError> {
    match ctx
        .shared_store
        .get::<Arc<dyn WorkspaceEmbeddingResolver>>()
    {
        Some(resolver) => resolver.metadata(ctx, workspace_id).await,
        None => Ok(None),
    }
}

/// The workspace overrides of several workspaces, in one lookup when the edition's resolver can batch it.
pub(crate) async fn configured_metadata_many(
    ctx: &AppContext,
    workspace_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, EmbeddingMetadata>, YorishiroError> {
    match ctx
        .shared_store
        .get::<Arc<dyn WorkspaceEmbeddingResolver>>()
    {
        Some(resolver) => resolver.metadata_many(ctx, workspace_ids).await,
        None => Ok(BTreeMap::new()),
    }
}
