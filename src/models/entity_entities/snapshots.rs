//! Per-job entity snapshots and the undo that restores them.

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, QueryOrder, QuerySelect, SelectExt};
use uuid::Uuid;

use super::{ActiveModel, EntitySnapshot, UndoReport};
use crate::error::{ResultExt, YorishiroError};

pub(crate) async fn require_job_snapshots(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    job_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_snapshots::{Column, Entity};
    if !Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::JobId.eq(job_id))
        .exists(conn)
        .await
        .internal()?
    {
        return Err(YorishiroError::not_found(format!(
            "no snapshots for job '{job_id}'"
        )));
    }
    Ok(())
}

/// Records what `entity_id` holds now, tagged with `job_id`.
///
/// One statement (`INSERT ... SELECT`), not a read followed by a write: under READ COMMITTED, two statements can see different committed data, so a separate read could snapshot an image the row no longer holds by the time the insert runs.
///
/// `entity_snapshots`'s RLS policy matches nothing rather than raising when no workspace is named, so a wrong `workspace_id` or missing entity silently inserts zero rows: `rows_affected == 0` is the only signal that catches it.
pub async fn snapshot(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    job_id: Uuid,
) -> Result<(), YorishiroError> {
    let rows_affected = super::backend::insert_snapshot(conn, workspace_id, entity_id, job_id)
        .await
        .internal()?;

    if rows_affected == 0 {
        return Err(YorishiroError::not_found(format!(
            "entity '{entity_id}' was not found"
        )));
    }
    Ok(())
}

/// Removes one entity's snapshot from `job_id`'s group.
///
/// For a caller that takes a snapshot before a write it isn't certain will land (a job writing a model's guess straight to the entity): if that write then fails for a reason specific to it, the snapshot no longer describes a real change, and leaving it would let a later, unrelated edit to the same entity be misattributed to this job on undo.
pub async fn delete_snapshot(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    job_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_snapshots;
    entity_snapshots::Entity::delete_many()
        .filter(entity_snapshots::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_snapshots::Column::EntityId.eq(entity_id))
        .filter(entity_snapshots::Column::JobId.eq(job_id))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Puts every entity in `job_id` back to what it held before.
///
/// An entity deleted since the snapshot is counted rather than failed: refusing the whole undo because one row is gone would leave the rest wrong.
///
/// Restores `schema_id` and `schema_version` alongside `data`, not just `data`: otherwise the entity would claim a version its restored data no longer matches.
/// Builds the `ActiveModel` directly rather than calling `update()`, which cannot set those two columns and would also re-validate and re-stamp `updated_by` for a restore that isn't a user edit.
pub async fn undo_job(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    job_id: Uuid,
) -> Result<UndoReport, YorishiroError> {
    use crate::models::_entities::entity_snapshots;
    use crate::models::job_results::{self, JobKind};

    let fill_tokens = job_results::job_result(conn, workspace_id, job_id, JobKind::FillDefaults)
        .await?
        .map(|result| {
            result
                .get(super::FILL_UNDO_TOKENS)
                .map_or_else(
                    || Ok(std::collections::BTreeMap::<Uuid, String>::new()),
                    |tokens| serde_json::from_value(tokens.clone()),
                )
                .internal()
        })
        .transpose()?;

    let snapshots: Vec<EntitySnapshot> = entity_snapshots::Entity::find()
        .filter(entity_snapshots::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_snapshots::Column::JobId.eq(job_id))
        // `id` breaks ties between snapshots created in the same tick.
        .order_by_asc(entity_snapshots::Column::CreatedAt)
        .order_by_asc(entity_snapshots::Column::Id)
        .into_model::<EntitySnapshot>()
        .all(conn)
        .await
        .internal()?;

    if snapshots.is_empty() {
        return Err(YorishiroError::not_found(format!(
            "no snapshots for job '{job_id}'"
        )));
    }

    let mut restored_ids = Vec::new();
    let mut missing = 0i64;
    let mut changed_since_job = 0i64;

    for snap in &snapshots {
        use crate::models::_entities::entity_entities::Column;
        let current = super::Entity::find_by_id(snap.entity_id)
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::DeletedAt.is_null())
            .select_only()
            .column(Column::EmbeddingSyncToken)
            .into_tuple::<String>()
            .one(conn)
            .await
            .internal()?;
        let Some(current) = current else {
            missing += 1;
            continue;
        };
        // Older fill jobs have no proof of what they wrote and may even have no-op snapshots.
        if fill_tokens
            .as_ref()
            .is_some_and(|tokens| tokens.get(&snap.entity_id) != Some(&current))
        {
            changed_since_job += 1;
            continue;
        }
        let Some(schema_id) = snap.schema_id else {
            return Err(YorishiroError::not_found(format!(
                "snapshot '{}' has no resolvable schema",
                snap.id
            )));
        };
        let active = ActiveModel {
            id: ActiveValue::Unchanged(snap.entity_id),
            data: ActiveValue::Set(snap.data.clone()),
            schema_id: ActiveValue::Set(schema_id),
            schema_version: ActiveValue::Set(snap.schema_version),
            ..Default::default()
        };
        if super::operations::update_if_token_matches(
            conn,
            workspace_id,
            snap.entity_id,
            current,
            active,
        )
        .await?
        .is_some()
        {
            restored_ids.push(snap.entity_id);
        } else {
            changed_since_job += 1;
        }
    }

    Ok(UndoReport {
        job_id,
        restored: i64::try_from(restored_ids.len()).internal()?,
        missing,
        changed_since_job,
        restored_ids,
    })
}
