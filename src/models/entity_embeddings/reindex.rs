//! Full reindex of a workspace: recomputes every vector with the current provider and publishes them atomically.

use sea_orm::{ConnectionTrait, DatabaseConnection, ExprTrait};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_entities::EmbeddingSnapshot;
use crate::services::embedding::{EmbedKind, EmbeddingProvider};

use super::persistence::{VectorWriteInput, embed_and_write};

const CHANGED_DURING_REINDEX: &str =
    "workspace entities changed during reindex; retry the operation";
/// How often a reindex embeds again after entities changed before it could publish.
const PUBLISH_ATTEMPTS: u32 = 5;

pub struct ReindexFailure {
    pub entity_id: Uuid,
    pub error: YorishiroError,
}

#[derive(Default)]
pub struct ReindexOutcome {
    pub total: usize,
    pub reindexed: usize,
    pub failures: Vec<ReindexFailure>,
}

async fn reindex_embedding_for_record(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    provider: &dyn EmbeddingProvider,
    schemas: &mut std::collections::HashMap<
        (Uuid, i32),
        crate::models::schema_schemas::SchemaRecord,
    >,
) -> Result<Option<Vec<f32>>, YorishiroError> {
    let Some(text) = reindex_document(conn, workspace_id, record, schemas).await? else {
        return Ok(None);
    };
    let vector = provider.embed_as(EmbedKind::Document, &text).await?;
    super::validate_vector(&vector, provider.dimensions())?;
    Ok(Some(vector))
}

pub(crate) async fn reindex_document(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    record: &EmbeddingSnapshot,
    schemas: &mut std::collections::HashMap<
        (Uuid, i32),
        crate::models::schema_schemas::SchemaRecord,
    >,
) -> Result<Option<String>, YorishiroError> {
    let key = (record.schema_id, record.schema_version);
    let schema = match schemas.entry(key) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
            crate::models::schema_schemas::get_exact_version(
                conn,
                workspace_id,
                record.schema_id,
                record.schema_version,
            )
            .await?,
        ),
    };
    let entity_type_def = crate::models::entity_entities::resolve_entity_type(
        &schema.definition,
        &record.entity_type,
    )?;

    Ok(super::write::compose_embedding_text(
        entity_type_def,
        &record.data,
    ))
}

/// Prepares every workspace vector without holding a transaction, then publishes all vectors and the stamp atomically.
/// Provider failures publish nothing and leave search gated until a successful retry.
pub async fn reindex_workspace(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    provider: &dyn EmbeddingProvider,
) -> Result<ReindexOutcome, YorishiroError> {
    reindex_workspace_as(conn, workspace_id, provider, None, false).await
}

async fn authorize_reindex(
    txn: &sea_orm::DatabaseTransaction,
    workspace_id: Uuid,
    actor: Option<&crate::models::access_keys::AuthContext>,
) -> Result<(), YorishiroError> {
    if let Some(actor) = actor {
        crate::models::iam::access::require_iam_action(
            txn,
            actor,
            crate::models::iam::policy::Action::ReindexWorkspace,
            crate::models::iam::policy::Resource::Workspace {
                tenant_id: actor.tenant_id,
                workspace_id,
            },
        )
        .await?;
    }
    Ok(())
}

async fn begin_reindex(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    provider: &dyn EmbeddingProvider,
    actor: Option<&crate::models::access_keys::AuthContext>,
    startup: bool,
) -> Result<Option<(i64, i64)>, YorishiroError> {
    use crate::models::workspace_workspaces;

    let txn = crate::db::begin_write(conn).await.internal()?;
    authorize_reindex(&txn, workspace_id, actor).await?;
    let revision = workspace_workspaces::embedding_revision(&txn, workspace_id).await?;
    workspace_workspaces::fence_embedding(&txn, workspace_id, revision).await?;
    // A manual reindex may have published after the startup scan read its candidates.
    if startup
        && !workspace_workspaces::startup_reindex_needed(&txn, workspace_id, provider).await?
    {
        txn.rollback().await.internal()?;
        return Ok(None);
    }
    workspace_workspaces::check_embedding_assignment(&txn, workspace_id, provider).await?;
    let content_revision =
        workspace_workspaces::embedding_content_revision(&txn, workspace_id).await?;
    let next = workspace_workspaces::mark_reindex_started(&txn, workspace_id, revision).await?;
    txn.commit().await.internal()?;
    Ok(Some((next, content_revision)))
}

async fn clear_workspace_vectors(
    txn: &sea_orm::DatabaseTransaction,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::{entity_embeddings as vectors, entity_entities as entities};
    use sea_orm::sea_query::{Expr, Query};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let entities = Query::select()
        .column(entities::Column::Id)
        .from(entities::Entity)
        .and_where(Expr::col(entities::Column::WorkspaceId).eq(workspace_id))
        .to_owned();
    super::Entity::delete_many()
        .filter(vectors::Column::WorkspaceId.eq(workspace_id))
        .filter(Expr::col(vectors::Column::EntityId).in_subquery(entities))
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}

pub(crate) async fn reindex_workspace_as(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    provider: &dyn EmbeddingProvider,
    actor: Option<&crate::models::access_keys::AuthContext>,
    startup: bool,
) -> Result<ReindexOutcome, YorishiroError> {
    use crate::models::workspace_workspaces;

    if provider.dimensions() == 0 || i32::try_from(provider.dimensions()).is_err() {
        return Err(YorishiroError::invalid_input(
            "provider dimensions must be a positive i32",
            "configure the provider output width",
        ));
    }

    let Some((revision, content_revision)) =
        begin_reindex(conn, workspace_id, provider, actor, startup).await?
    else {
        return Ok(ReindexOutcome::default());
    };
    let mut content_revision = content_revision;
    for attempt in 1..=PUBLISH_ATTEMPTS {
        match publish_attempt(
            conn,
            workspace_id,
            provider,
            actor,
            revision,
            content_revision,
        )
        .await
        {
            // Writes are normal while a reindex runs; embed again from the newer entities instead of failing the job.
            Err(YorishiroError::Conflict { message })
                if message == CHANGED_DURING_REINDEX && attempt < PUBLISH_ATTEMPTS =>
            {
                content_revision =
                    workspace_workspaces::embedding_content_revision(conn, workspace_id).await?;
            }
            outcome => return outcome,
        }
    }
    unreachable!("the last attempt returns its outcome")
}

async fn publish_attempt(
    conn: &DatabaseConnection,
    workspace_id: Uuid,
    provider: &dyn EmbeddingProvider,
    actor: Option<&crate::models::access_keys::AuthContext>,
    revision: i64,
    content_revision: i64,
) -> Result<ReindexOutcome, YorishiroError> {
    use crate::models::workspace_workspaces;

    let records = crate::models::entity_entities::workspace_embedding_snapshots(conn, workspace_id)
        .await
        .internal()?;
    let total = records.len();

    let mut reindexed = 0;
    let mut failures = Vec::new();
    // shortcut: prepared vectors use workspace-sized memory; stage them durably when large workspaces exceed the worker memory budget.
    let mut prepared = Vec::new();
    let mut schemas = std::collections::HashMap::new();
    for record in records {
        match reindex_embedding_for_record(conn, workspace_id, &record, provider, &mut schemas)
            .await
        {
            Ok(vector) => prepared.push((record.id, record.embedding_sync_token, vector)),
            Err(error) => failures.push(ReindexFailure {
                entity_id: record.id,
                error,
            }),
        }
    }

    if failures.is_empty() {
        // Entity and provider writes take this same row lock before changing entities or provider settings.
        let txn = crate::db::begin_write(conn).await.internal()?;
        authorize_reindex(&txn, workspace_id, actor).await?;
        workspace_workspaces::fence_embedding(&txn, workspace_id, revision).await?;
        // Not `check_embedding_assignment`: this reindex has itself moved the revision the provider was resolved at.
        provider.check_assignment(&txn, workspace_id).await?;
        if workspace_workspaces::embedding_content_revision(&txn, workspace_id).await?
            != content_revision
        {
            return Err(YorishiroError::Conflict {
                message: CHANGED_DURING_REINDEX.into(),
            });
        }
        clear_workspace_vectors(&txn, workspace_id).await?;
        for (entity_id, embedding_sync_token, vector) in prepared {
            if let Some(vector) = vector {
                let written = embed_and_write(
                    &txn,
                    VectorWriteInput {
                        workspace_id,
                        entity_id,
                        embedding_sync_token,
                        vector,
                    },
                )
                .await?;
                if !written {
                    return Err(YorishiroError::Conflict {
                        message: "entity disappeared during reindex publication".into(),
                    });
                }
            }
            reindexed += 1;
        }
        let dimensions = i32::try_from(provider.dimensions()).map_err(|_| {
            YorishiroError::Internal(
                format!(
                    "provider dimensions {} do not fit in an i32 column",
                    provider.dimensions()
                )
                .into(),
            )
        })?;
        super::restamp_workspace_embedding(
            &txn,
            workspace_id,
            provider.model_name(),
            dimensions,
            provider.document_prefix(),
            &provider.vector_source(),
        )
        .await?;
        txn.commit().await.internal()?;
    } else {
        // A stale assignment explains the failures, so report that and let the caller resolve again.
        let txn = crate::db::begin_write(conn).await.internal()?;
        provider.check_assignment(&txn, workspace_id).await?;
        txn.rollback().await.internal()?;
    }

    Ok(ReindexOutcome {
        total,
        reindexed,
        failures,
    })
}
