//! Builds the text to embed from an entity and syncs its vector, checking the workspace's provider assignment and concurrency token.

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::_entities::workspace_workspaces::{Column, Entity};
use crate::models::entity_entities;
use crate::models::entity_entities::EmbeddingSnapshot;
use crate::models::entity_entities::EntityRecord;
use crate::models::schema_schemas::metaschema::EntityTypeDef;
use crate::services::embedding::{EmbedKind, EmbeddingProvider};

use super::persistence::{VectorWriteInput, embed_and_write};
use crate::error::ResultExt;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmbeddingWriteOutcome {
    Persisted,
    Noop,
    ProviderUnavailable,
}

/// Concatenates the values of `x-embed` fields as `"field: value"` to build the text to embed.
pub(super) fn compose_embedding_text(
    entity_type_def: &EntityTypeDef,
    data: &Value,
) -> Option<String> {
    let parts: Vec<String> = entity_type_def
        .fields
        .iter()
        .filter(|(_, field_def)| field_def.x_embed)
        .filter_map(|(name, _)| match data.get(name) {
            Some(Value::String(s)) => Some(format!("{name}: {s}")),
            Some(Value::Null) | None => None,
            Some(other) => Some(format!("{name}: {other}")),
        })
        .collect();

    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Removes a vector only while the entity still matches the no-text snapshot.
async fn remove_embedding(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::{entity_embeddings as vectors, entity_entities as entities};
    use sea_orm::sea_query::{Expr, ExprTrait, Query};

    let txn = crate::db::begin_write(conn).await.internal()?;
    let revision =
        crate::models::workspace_workspaces::embedding_revision(&txn, workspace_id).await?;
    crate::models::workspace_workspaces::fence_embedding(&txn, workspace_id, revision).await?;
    let current = Query::select()
        .expr(Expr::val(1))
        .from(entities::Entity)
        .and_where(Expr::col(entities::Column::WorkspaceId).eq(workspace_id))
        .and_where(Expr::col(entities::Column::Id).eq(record.id))
        .and_where(Expr::col(entities::Column::EmbeddingSyncToken).eq(&record.embedding_sync_token))
        .to_owned();
    let deletion = txn.begin().await.internal()?;
    let result = vectors::Entity::delete_many()
        .filter(vectors::Column::WorkspaceId.eq(workspace_id))
        .filter(vectors::Column::EntityId.eq(record.id))
        .filter(Expr::exists(current))
        .exec(&deletion)
        .await;
    if let Err(error) = result {
        deletion.rollback().await.internal()?;
        // Keep the workspace fence while marking the old vectors for repair.
        crate::models::workspace_workspaces::set_embedding_reindexing(&txn, workspace_id, true)
            .await?;
        txn.commit().await.internal()?;
        return Err(YorishiroError::Internal(error.into()));
    }
    deletion.commit().await.internal()?;
    txn.commit().await.internal()?;
    Ok(())
}

/// Generates and stores one entity's embedding, checking it against what the workspace already holds.
async fn sync_embedding(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    entity_type_def: &EntityTypeDef,
    provider: Option<&dyn EmbeddingProvider>,
) -> Result<EmbeddingWriteOutcome, YorishiroError> {
    let Some(text) = compose_embedding_text(entity_type_def, &record.data) else {
        remove_embedding(conn, workspace_id, record).await?;
        return Ok(EmbeddingWriteOutcome::Noop);
    };

    let Some(provider) = provider.filter(|provider| {
        provider.availability()
            != crate::services::embedding::EmbeddingProviderAvailability::Disabled
    }) else {
        return Ok(EmbeddingWriteOutcome::ProviderUnavailable);
    };

    let revision =
        crate::models::workspace_workspaces::embedding_revision(conn, workspace_id).await?;
    let vector = provider.embed_as(EmbedKind::Document, &text).await?;
    let txn = crate::db::begin_write(conn).await.internal()?;
    crate::models::workspace_workspaces::fence_embedding(&txn, workspace_id, revision).await?;
    crate::models::workspace_workspaces::check_embedding_assignment(&txn, workspace_id, provider)
        .await?;
    if crate::models::workspace_workspaces::embedding_reindexing(&txn, workspace_id).await? {
        return Err(YorishiroError::Conflict {
            message: "workspace reindex is in progress".into(),
        });
    }
    let stamp = Entity::find()
        .select_only()
        .columns([Column::EmbeddingModel, Column::EmbeddingDocumentPrefix])
        .filter(Column::Id.eq(workspace_id))
        .into_tuple::<(Option<String>, String)>()
        .one(&txn)
        .await
        .internal()?;
    if stamp.is_some_and(|(model, prefix)| model.is_some() && prefix != provider.document_prefix())
    {
        return Err(YorishiroError::Conflict {
            message: "document prefix changed; reindex the workspace before writing embeddings"
                .into(),
        });
    }
    let conn = &txn;
    let chain =
        super::resolution::resolve_embedding_chain(conn, workspace_id, provider.dimensions())
            .await?;
    super::validate_vector(&vector, chain.dimensions()?)?;

    if let Some(expected) = chain.workspace_model.as_ref()
        && expected.as_str() != provider.model_name()
    {
        return Err(YorishiroError::ValidationFailed {
            message: format!(
                "this workspace expects model {expected:?}, but the configured embedding \
                 provider is {:?}",
                provider.model_name()
            ),
            details: vec![],
            hint: "point the deployment at the workspace's effective model, or use \
                   POST /api/migration-jobs/reindex to switch it over"
                .into(),
        });
    }

    let written = embed_and_write(
        conn,
        VectorWriteInput {
            workspace_id,
            entity_id: record.id,
            embedding_sync_token: record.embedding_sync_token.clone(),
            vector,
        },
    )
    .await?;

    if chain.workspace_model.is_none() && written {
        let dimensions = i32::try_from(provider.dimensions()).map_err(|_| {
            YorishiroError::Internal(
                format!(
                    "provider dimensions {} do not fit in an i32 column",
                    provider.dimensions()
                )
                .into(),
            )
        })?;
        super::stamp::stamp_workspace_embedding(
            conn,
            workspace_id,
            provider.model_name(),
            dimensions,
            provider.document_prefix(),
        )
        .await?;
    }

    txn.commit().await.internal()?;
    Ok(if written {
        EmbeddingWriteOutcome::Persisted
    } else {
        EmbeddingWriteOutcome::Noop
    })
}

/// Resolves the schema definition for an entity record and synchronizes its embedding.
///
/// Re-reads the current snapshot so neither stale record data nor a concurrency token travels through the transport record.
pub async fn sync_embedding_for_record(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EntityRecord,
    provider: &dyn EmbeddingProvider,
) -> Result<(), YorishiroError> {
    let snapshot = entity_entities::get_with_token(conn, workspace_id, record.id)
        .await
        .map_err(|error| {
            YorishiroError::not_found_on_missing(
                error,
                format!("entity '{}' was not found", record.id),
            )
        })?;

    sync_embedding_for_snapshot(conn, workspace_id, &snapshot, Some(provider))
        .await
        .map(|_| ())
}

/// Resolves the schema definition for an entity snapshot and synchronizes its embedding.
///
/// The embedding sync worker and the `resync_embeddings` task call this after their own snapshot read, which already carries the concurrency token.
pub(crate) async fn sync_embedding_for_snapshot(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    provider: Option<&dyn EmbeddingProvider>,
) -> Result<EmbeddingWriteOutcome, YorishiroError> {
    let schema =
        crate::models::schema_schemas::get_by_id(conn, workspace_id, record.schema_id).await?;
    let entity_type_def = schema
        .definition
        .entity_types
        .get(&record.entity_type)
        .ok_or_else(|| {
            YorishiroError::not_found(format!(
                "entity_type '{}' is not defined in schema '{}'",
                record.entity_type, schema.definition.name
            ))
        })?;

    sync_embedding(conn, workspace_id, record, entity_type_def, provider).await
}
