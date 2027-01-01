pub use crate::models::_entities::workspace_embedding_keys::{ActiveModel, Entity, Model};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::YorishiroError;
use crate::error::ResultExt;
use crate::models::_entities::workspace_embedding_keys::Column;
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

/// Marks a stored key that is encrypted; rows written by earlier releases hold the key itself.
/// The control character cannot appear in an HTTP header, so no key that passed the provider check starts with it.
pub(crate) const SEALED: &str = "\u{1}sealed:";

/// The stored form of `api_key`, or `None` when no master key is installed to encrypt it.
/// An endpoint without a key has nothing to protect.
pub(crate) fn seal(api_key: &str) -> Result<Option<String>, YorishiroError> {
    if api_key.is_empty() {
        return Ok(Some(String::new()));
    }
    Ok(crate::models::access_keys::secret::encrypt(api_key)?
        .map(|ciphertext| format!("{SEALED}{}", STANDARD.encode(ciphertext))))
}

/// Encrypts the keys earlier releases stored as they were, once a master key is installed.
pub(crate) async fn seal_stored(db: &DatabaseConnection) -> Result<(), YorishiroError> {
    let rows = Entity::find()
        .filter(Column::ApiKey.ne(""))
        .filter(Column::ApiKey.not_like(format!("{SEALED}%")))
        .all(db)
        .await
        .internal()?;
    for row in rows {
        let Some(sealed) = seal(&row.api_key)? else {
            break;
        };
        // A key replaced in the meantime is already sealed and must not be overwritten.
        Entity::update_many()
            .col_expr(Column::ApiKey, Expr::value(sealed))
            .filter(Column::WorkspaceId.eq(row.workspace_id))
            .filter(Column::ApiKey.eq(row.api_key))
            .exec(db)
            .await
            .internal()?;
    }
    Ok(())
}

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
