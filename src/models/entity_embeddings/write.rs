//! Builds the text to embed from an entity and syncs its vector, checking the workspace's provider assignment and concurrency token.

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::_entities::workspace_workspaces::{Column, Entity};
use crate::models::entity_entities::EmbeddingSnapshot;
use crate::models::schema_schemas::metaschema::{EntityTypeDef, embedding_fields};
use crate::services::embedding::{EmbedKind, EmbeddingProvider};

use super::persistence::{VectorWriteInput, embed_and_write};
use crate::error::{OptionExt, ResultExt};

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
    let parts: Vec<String> = embedding_fields(&entity_type_def.fields, data)
        .into_iter()
        .filter_map(|(name, value)| match value {
            Value::String(s) => Some(format!("{name}: {s}")),
            Value::Null => None,
            other => Some(format!("{name}: {other}")),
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

/// Refuses a vector that could not be compared with the ones the workspace already holds.
async fn check_stamp(
    txn: &impl sea_orm::ConnectionTrait,
    workspace_id: Uuid,
    provider: &dyn EmbeddingProvider,
) -> Result<(), YorishiroError> {
    let stamp = Entity::find()
        .select_only()
        .columns([
            Column::EmbeddingModel,
            Column::EmbeddingDocumentPrefix,
            Column::EmbeddingSource,
        ])
        .filter(Column::Id.eq(workspace_id))
        .into_tuple::<(Option<String>, String, Option<String>)>()
        .one(txn)
        .await
        .internal()?;
    if let Some((Some(_), prefix, source)) = stamp {
        let changed = if prefix != provider.document_prefix() {
            Some("document prefix")
        } else if provider.vector_source().accepts(source.as_deref()) {
            None
        } else {
            Some("embedding endpoint")
        };
        if let Some(changed) = changed {
            return Err(YorishiroError::Conflict {
                message: format!(
                    "{changed} changed; reindex the workspace before writing embeddings"
                ),
            });
        }
    }
    Ok(())
}

/// Generates and stores one entity's embedding, checking it against what the workspace already holds.
async fn sync_embedding(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    entity_type_def: &EntityTypeDef,
    provider: Option<&dyn EmbeddingProvider>,
    attempt_revision: &mut Option<i64>,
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

    let revision = match provider.workspace_revision() {
        Some(revision) => revision,
        None => crate::models::workspace_workspaces::embedding_revision(conn, workspace_id).await?,
    };
    *attempt_revision = Some(revision);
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
    check_stamp(&txn, workspace_id, provider).await?;
    let conn = &txn;
    let chain = crate::models::workspace_workspaces::embedding_chain(conn, workspace_id)
        .await?
        .or_not_found(format!("workspace {workspace_id} not found"))?;
    let dimensions = match chain.embedding_dimensions {
        Some(dimensions) => usize::try_from(dimensions).internal()?,
        None => provider.dimensions(),
    };
    super::validate_vector(&vector, dimensions)?;

    if let Some(expected) = chain.embedding_model.as_ref()
        && expected.as_str() != provider.model_name()
    {
        return Err(YorishiroError::invalid_input(
            format!(
                "this workspace expects model {expected:?}, but the configured embedding \
                 provider is {:?}",
                provider.model_name()
            ),
            "point the deployment at the workspace's effective model, or use \
                   POST /api/migration-jobs/reindex to switch it over",
        ));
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

    if written {
        super::results::record_success(conn, workspace_id, Some(record.id), revision).await?;
    }
    if chain.embedding_model.is_none() && written {
        let dimensions = i32::try_from(provider.dimensions()).map_err(|_| {
            YorishiroError::Internal(
                format!(
                    "provider dimensions {} do not fit in an i32 column",
                    provider.dimensions()
                )
                .into(),
            )
        })?;
        crate::models::workspace_workspaces::stamp_embedding_if_missing(
            conn,
            workspace_id,
            provider.model_name(),
            dimensions,
            provider.document_prefix(),
            &provider.vector_source(),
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

/// Resolves the schema definition for an entity snapshot and synchronizes its embedding.
///
/// Captures the index revision only if the worker attempts to generate a vector.
pub(crate) async fn sync_embedding_for_snapshot(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    provider: Option<&dyn EmbeddingProvider>,
    attempt_revision: &mut Option<i64>,
) -> Result<EmbeddingWriteOutcome, YorishiroError> {
    let schema = crate::models::schema_schemas::get_exact_version(
        conn,
        workspace_id,
        record.schema_id,
        record.schema_version,
    )
    .await?;
    let entity_type_def = crate::models::entity_entities::resolve_entity_type(
        &schema.definition,
        &record.entity_type,
    )?;

    sync_embedding(
        conn,
        workspace_id,
        record,
        entity_type_def,
        provider,
        attempt_revision,
    )
    .await
}
