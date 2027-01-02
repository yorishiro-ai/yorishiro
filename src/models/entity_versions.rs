//! Per-entity version history for workspaces with versioning enabled.
//!
//! A version row holds one past state of an entity; the live row holds the newest state.
//! Version numbers never move backwards: a restore writes the chosen state as a new version.

use chrono::{DateTime, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, ConnectionTrait, QueryOrder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{entity_entities as entities, entity_versions};
use crate::models::entity_entities::{
    EntityRecord, check_entity_quota, resolve_entity_type, update_if_token_matches,
    validate_stored_data,
};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
use crate::models::schema_schemas;
use crate::models::stamped::stamped_behavior;
use crate::models::workspace_workspaces::{self, WorkspaceVersioning};

use entity_versions::{ActiveModel, Column, Entity, Model};

stamped_behavior!(id, created);

/// One stored version of an entity.
#[derive(Debug, Clone, Serialize, Deserialize, sea_orm::FromQueryResult, schemars::JsonSchema)]
pub struct EntityVersionRecord {
    pub entity_id: Uuid,
    pub version: i32,
    pub schema_id: Uuid,
    pub schema_version: i32,
    pub data: Value,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

impl From<Model> for EntityVersionRecord {
    fn from(row: Model) -> Self {
        Self {
            entity_id: row.entity_id,
            version: row.version,
            schema_id: row.schema_id,
            schema_version: row.schema_version,
            data: row.data,
            created_by: row.created_by,
            created_at: row.created_at.into(),
        }
    }
}

/// Serializes writes to one entity's state and its history.
///
/// A writer takes it before it reads the entity, so the version it writes is chosen against the state it replaces.
/// Without it, two writers read the same state, both record the same number, and one state disappears from the history while the live row still moves on.
pub(crate) async fn lock_entity(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<(), YorishiroError> {
    crate::db::lock_for_update(conn, &format!("entity:{workspace_id}:{entity_id}"))
        .await
        .internal()
}

/// `Entity::insert` skips `before_save`, so the id and timestamp are set here.
fn version_row(entity: &EntityRecord, created_by: Option<Uuid>) -> ActiveModel {
    ActiveModel {
        id: ActiveValue::Set(crate::db::new_id()),
        workspace_id: ActiveValue::Set(entity.workspace_id),
        entity_id: ActiveValue::Set(entity.id),
        version: ActiveValue::Set(entity.version),
        schema_id: ActiveValue::Set(entity.schema_id),
        schema_version: ActiveValue::Set(entity.schema_version),
        data: ActiveValue::Set(entity.data.clone()),
        created_by: ActiveValue::Set(created_by),
        created_at: ActiveValue::Set(crate::data::time::now().into()),
        unversioned: ActiveValue::Set(false),
    }
}

/// Stores a state under its version number, leaving an existing row alone.
/// Earlier writes are not overwritten: the number identifies one state for good.
/// A writer that knows the number is new uses [`record_new`] instead.
pub(crate) async fn record(
    conn: &impl ConnectionTrait,
    entity: &EntityRecord,
    created_by: Option<Uuid>,
) -> Result<(), YorishiroError> {
    Entity::insert(version_row(entity, created_by))
        .on_conflict_do_nothing_on([Column::WorkspaceId, Column::EntityId, Column::Version])
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Stores the state a write just saved under a number that must not be in use yet.
/// A number already taken means two writers chose the same state, so neither history describes the entity and the write fails instead of dropping one.
pub(crate) async fn record_new(
    conn: &impl ConnectionTrait,
    entity: &EntityRecord,
    created_by: Option<Uuid>,
) -> Result<(), YorishiroError> {
    Entity::insert(version_row(entity, created_by))
        .exec(conn)
        .await
        .map_err(|error| {
            YorishiroError::conflict_on_unique(
                error,
                format!(
                    "version {} of entity '{}' is already recorded; re-read the entity and retry",
                    entity.version, entity.id
                ),
            )
        })?;
    Ok(())
}

/// Whether the current state is stored as a version that a write must keep: one written while versioning was enabled.
async fn keeps_current(
    conn: &impl ConnectionTrait,
    entity: &EntityRecord,
) -> Result<bool, YorishiroError> {
    let kept = Entity::find()
        .filter(Column::WorkspaceId.eq(entity.workspace_id))
        .filter(Column::EntityId.eq(entity.id))
        .filter(Column::Version.eq(entity.version))
        .filter(Column::Unversioned.eq(false))
        .count(conn)
        .await
        .internal()?;
    Ok(kept > 0)
}

/// The number a write over `current` is saved under.
pub(crate) async fn next_number(
    conn: &impl ConnectionTrait,
    versioning: WorkspaceVersioning,
    current: &EntityRecord,
) -> Result<i32, YorishiroError> {
    let new = match versioning {
        WorkspaceVersioning::Enabled => true,
        WorkspaceVersioning::Suspended => keeps_current(conn, current).await?,
        WorkspaceVersioning::Disabled => false,
    };
    Ok(current.version + i32::from(new))
}

/// Writes the live state into its own version row, used while versioning is suspended.
///
/// Like the `null` version of S3, an entity has at most one such state: a suspended write or delete replaces it, even after versioning was resumed in between.
/// `created_at` moves to this write, so a reader can tell that the row no longer holds what it held before.
pub(crate) async fn write_unversioned(
    conn: &impl ConnectionTrait,
    entity: &EntityRecord,
) -> Result<(), YorishiroError> {
    Entity::delete_many()
        .filter(Column::WorkspaceId.eq(entity.workspace_id))
        .filter(Column::EntityId.eq(entity.id))
        .filter(Column::Version.ne(entity.version))
        .filter(Column::Unversioned.eq(true))
        .exec(conn)
        .await
        .internal()?;
    let author = entity.updated_by.or(entity.created_by);
    let updated = Entity::update_many()
        .set(ActiveModel {
            schema_id: ActiveValue::Set(entity.schema_id),
            schema_version: ActiveValue::Set(entity.schema_version),
            data: ActiveValue::Set(entity.data.clone()),
            created_at: ActiveValue::Set(crate::data::time::now().into()),
            unversioned: ActiveValue::Set(true),
            created_by: ActiveValue::Set(author),
            ..Default::default()
        })
        .filter(Column::WorkspaceId.eq(entity.workspace_id))
        .filter(Column::EntityId.eq(entity.id))
        .filter(Column::Version.eq(entity.version))
        .exec(conn)
        .await
        .internal()?;
    if updated.rows_affected == 0 {
        let mut row = version_row(entity, author);
        row.unversioned = ActiveValue::Set(true);
        Entity::insert(row).exec(conn).await.internal()?;
    }
    Ok(())
}

/// Drops the version a suspended write left, and reports whether any version remains.
pub(crate) async fn discard_unversioned(
    conn: &impl ConnectionTrait,
    current: &EntityRecord,
) -> Result<bool, YorishiroError> {
    Entity::delete_many()
        .filter(Column::WorkspaceId.eq(current.workspace_id))
        .filter(Column::EntityId.eq(current.id))
        .filter(Column::Unversioned.eq(true))
        .exec(conn)
        .await
        .internal()?;
    let remaining = Entity::find()
        .filter(Column::WorkspaceId.eq(current.workspace_id))
        .filter(Column::EntityId.eq(current.id))
        .count(conn)
        .await
        .internal()?;
    Ok(remaining > 0)
}

async fn list(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<Vec<EntityVersionRecord>, YorishiroError> {
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.eq(entity_id))
        .order_by_desc(Column::Version)
        .into_model::<EntityVersionRecord>()
        .all(conn)
        .await
        .internal()
}

pub(crate) async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    version: i32,
) -> Result<EntityVersionRecord, YorishiroError> {
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.eq(entity_id))
        .filter(Column::Version.eq(version))
        .into_model::<EntityVersionRecord>()
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| {
            YorishiroError::not_found(format!(
                "version {version} of entity '{entity_id}' was not found"
            ))
        })
}

pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
) -> Result<Vec<EntityVersionRecord>, YorishiroError> {
    let records = WorkspaceSession::read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Action::ListEntityVersions,
        async |session| list(session.txn(), session.workspace_id()?, entity_id).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::ListEntityVersions,
        &serde_json::json!({"entity_id": entity_id}),
    );
    Ok(records)
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    version: i32,
) -> Result<EntityVersionRecord, YorishiroError> {
    let record = WorkspaceSession::read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Action::GetEntityVersion,
        async |session| get(session.txn(), session.workspace_id()?, entity_id, version).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::GetEntityVersion,
        &serde_json::json!({"entity_id": entity_id, "version": version}),
    );
    Ok(record)
}

/// Lists versions of an entity, including a soft-deleted entity, so its history stays readable.
async fn find_entity(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<entities::Model, YorishiroError> {
    entities::Entity::find_by_id(entity_id)
        .filter(entities::Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found(format!("entity '{entity_id}' was not found")))
}

/// Removes one archived version.
///
/// The current state of a live entity is refused, because deleting it would strand the entity on a state no version row describes. A delete marker's last remaining version removes the entity entirely.
pub(crate) async fn delete_version(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    version: i32,
) -> Result<(), YorishiroError> {
    lock_entity(conn, workspace_id, entity_id).await?;
    let entity = find_entity(conn, workspace_id, entity_id).await?;
    if entity.deleted_at.is_none() && entity.version == version {
        return Err(YorishiroError::Conflict {
            message: format!(
                "version {version} is the entity's current state; restore another version first"
            ),
        });
    }
    let result = Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.eq(entity_id))
        .filter(Column::Version.eq(version))
        .exec(conn)
        .await
        .internal()?;
    if result.rows_affected == 0 {
        return Err(YorishiroError::not_found(format!(
            "version {version} of entity '{entity_id}' was not found"
        )));
    }
    let remaining = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.eq(entity_id))
        .count(conn)
        .await
        .internal()?;
    if remaining == 0 && entity.deleted_at.is_some() {
        // Before the entity row, the order embedding publication takes the two in.
        crate::models::entity_entities::touch_content_revision(conn, workspace_id)
            .await
            .internal()?;
        entities::Entity::delete_many()
            .filter(entities::Column::WorkspaceId.eq(workspace_id))
            .filter(entities::Column::Id.eq(entity_id))
            .exec(conn)
            .await
            .internal()?;
        crate::models::entity_entities::forget_entity(conn, workspace_id, entity_id).await?;
    }
    Ok(())
}

/// Writes a chosen version back as the newest state, validated against its recorded schema version.
///
/// When enabled, the displaced live state stays in history so the restore is reversible.
/// A delete marker never supplies a historical state, and restoring it never reuses a purged version number.
pub(crate) async fn restore(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    version: i32,
    updated_by: Option<Uuid>,
    quota: Option<i32>,
) -> Result<EntityRecord, YorishiroError> {
    lock_entity(conn, workspace_id, entity_id).await?;
    let entity = find_entity(conn, workspace_id, entity_id).await?;
    let selected = get(conn, workspace_id, entity_id, version).await?;
    let workspace_versioning = workspace_workspaces::versioning(conn, workspace_id).await?;
    if workspace_versioning == WorkspaceVersioning::Disabled {
        return Err(YorishiroError::Conflict {
            message: "workspace versioning is disabled, so this entity has no restorable versions"
                .into(),
        });
    }

    if entity.deleted_at.is_some() {
        check_entity_quota(conn, workspace_id, quota).await?;
    }
    // The version row carries the schema version it was written against, so a restore puts that exact version back. Reinterpreting the old data under the active definition could reject it or change what it means.
    let schema = schema_schemas::get_exact_version(
        conn,
        workspace_id,
        selected.schema_id,
        selected.schema_version,
    )
    .await?;
    let entity_type_def = resolve_entity_type(&schema.definition, &entity.entity_type)?;
    validate_stored_data(entity_type_def, &selected.data, &selected.data)?;

    let mut active: entities::ActiveModel = entity.clone().into();
    let enabled = workspace_versioning == WorkspaceVersioning::Enabled;
    if enabled && entity.deleted_at.is_none() {
        record(
            conn,
            &EntityRecord::from(entity.clone()),
            entity.updated_by.or(entity.created_by),
        )
        .await?;
    }
    let needs_new_version = enabled
        || entity.deleted_at.is_some()
        || keeps_current(conn, &EntityRecord::from(entity.clone())).await?;
    if needs_new_version {
        active.version = ActiveValue::Set(entity.version + 1);
    }
    // The upstream was stamped on the current material, not on the state being put back.
    if selected.data != entity.data
        && let Some(mut provenance) = entity.provenance.clone()
        && let Some(fields) = provenance.as_object_mut()
        && fields.remove("upstream").is_some()
    {
        active.provenance = ActiveValue::Set(Some(provenance));
    }
    active.data = ActiveValue::Set(selected.data);
    active.schema_id = ActiveValue::Set(selected.schema_id);
    active.schema_version = ActiveValue::Set(selected.schema_version);
    active.deleted_at = ActiveValue::Set(None);
    // A restore changes the content, so the reference basis starts over.
    active.stale_basis = ActiveValue::Set(None);
    active.updated_by = ActiveValue::Set(updated_by);
    // The quota decision depends on whether the row was a marker when we read it.
    let saved = update_if_token_matches(
        conn,
        workspace_id,
        entity_id,
        entity.embedding_sync_token,
        active,
    )
    .await?
    .ok_or_else(|| YorishiroError::Conflict {
        message: format!("entity '{entity_id}' changed during restore; re-read it and retry"),
    })?;
    let saved = EntityRecord::from(saved);
    if enabled {
        record_new(conn, &saved, updated_by).await?;
    } else {
        write_unversioned(conn, &saved).await?;
    }
    Ok(saved)
}

pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    version: i32,
) -> Result<(), YorishiroError> {
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Some(Action::DeleteEntityVersion),
        async |session| {
            delete_version(session.txn(), session.workspace_id()?, entity_id, version).await
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::DeleteEntityVersion,
        &serde_json::json!({"entity_id": entity_id, "version": version}),
    );
    Ok(())
}

pub(crate) async fn restore_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    version: i32,
) -> Result<EntityRecord, YorishiroError> {
    let quotas = crate::data::quotas::for_tenant(ctx, actor.tenant_id).await?;
    let record = WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Some(Action::RestoreEntityVersion),
        async |session| {
            let workspace_id = session.workspace_id()?;
            let txn = session.txn();
            let record = restore(
                txn,
                workspace_id,
                entity_id,
                version,
                session.ctx.user_id,
                quotas.entities,
            )
            .await?;
            crate::workers::embedding_sync::enqueue_many_after_write(
                ctx,
                workspace_id,
                vec![entity_id],
                txn,
            )
            .await?;
            Ok(record)
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::RestoreEntityVersion,
        &serde_json::json!({"entity_id": entity_id, "version": version}),
    );
    Ok(record)
}
