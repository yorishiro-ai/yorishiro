//! Entity CRUD and listing, with the entity quota enforced under a workspace advisory lock.

use futures::TryStreamExt;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{Condition, Expr};
use sea_orm::{ActiveValue, ConnectionTrait, QueryOrder, QuerySelect, StreamTrait};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::validation::{resolve_entity_type, validate_data, validate_stored_data};
use super::{
    ActiveModel, CreateEntityInput, Entity, EntityCursor, EntityDataUpdate, EntityOrderBy,
    EntityPage, EntityProvenance, EntityRecord, ListEntitiesQuery, SortDirection,
    UpdateEntityInput, WriteAtSchemaVersionInput,
};
use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
use crate::models::schema_schemas;
use crate::models::workspace_workspaces::WorkspaceVersioning;

/// Checks the workspace's entity cap before adding a live entity.
/// `NULL` means unlimited.
pub(crate) async fn check_entity_quota(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    quota: Option<i32>,
) -> Result<(), YorishiroError> {
    let max_entities = crate::models::workspace_workspaces::Entity::find_by_id(workspace_id)
        .select_only()
        .column(crate::models::_entities::workspace_workspaces::Column::MaxEntities)
        .into_tuple::<Option<i32>>()
        .one(conn)
        .await
        .internal()?
        .flatten();

    let Some(max) = crate::data::quotas::effective_limit(max_entities, quota) else {
        return Ok(());
    };

    // Only a capped workspace needs inserts serialized: two inserts must not both pass the same count.
    crate::db::lock_for_update(conn, &workspace_id.to_string())
        .await
        .internal()?;
    let count = count(conn, workspace_id).await?;

    if count >= i64::from(max) {
        Err(YorishiroError::Conflict {
            message: format!(
                "workspace '{workspace_id}' has reached its entity limit ({max}); \
                 raise max_entities or delete existing entities"
            ),
        })
    } else {
        Ok(())
    }
}

/// Counts how many entities a workspace holds, for quota enforcement and workspace-detail summaries.
pub async fn count(conn: &impl ConnectionTrait, workspace_id: Uuid) -> Result<i64, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

/// Counts every entity row a workspace holds, including the deleted ones a versioned workspace keeps so they can be restored.
/// Deleting the workspace removes them too, which is what a deletion preview reports.
pub(crate) async fn count_including_deleted(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<i64, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

/// Creates a new entity: uses the workspace schema at its currently active version, checks that the `entity_type` exists in that version, validates `data`, and persists the result.
///
/// `created_by` is the acting user's ID, or `None` for an unattributed service/automation access key.
///
/// The quota check and insert are serialized with a workspace-scoped advisory lock: without it, concurrent creates could each read a count under `max_entities` and both insert, overshooting the cap.
pub async fn create(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: CreateEntityInput,
    created_by: Option<Uuid>,
) -> Result<EntityRecord, YorishiroError> {
    insert_entity(
        conn,
        workspace_id,
        SchemaVersion::Active,
        input,
        created_by,
        None,
    )
    .await
}

pub(crate) enum SchemaVersion {
    Active,
    Exact((Uuid, i32)),
}

pub(crate) async fn insert_entity(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    version: SchemaVersion,
    input: CreateEntityInput,
    created_by: Option<Uuid>,
    quota: Option<i32>,
) -> Result<EntityRecord, YorishiroError> {
    check_entity_quota(conn, workspace_id, quota).await?;

    // Before resolving the schema, so an empty workspace is told it is empty rather than reporting the schema as not found.
    if crate::models::workspace_workspaces::is_schema_pending(conn, workspace_id).await? {
        return Err(YorishiroError::invalid_input(
            format!(
                "workspace '{workspace_id}' has no schema yet, so there is nothing to \
                 validate this entity against"
            ),
            "create a schema first: POST /api/schemas, or the create_schema tool. \
                   GET /api/template-library lists the templates, including the official ones.",
        ));
    }

    let schema = match version {
        SchemaVersion::Active => {
            schema_schemas::get_workspace_schema_locked(conn, workspace_id).await?
        }
        SchemaVersion::Exact((id, version)) => {
            schema_schemas::get_exact_version(conn, workspace_id, id, version).await?
        }
    };
    let entity_type_def = resolve_entity_type(&schema.definition, &input.entity_type)?;
    // An exact schema version is only used to write back data a workspace already holds (an import), so keys another version of the schema declares are not new.
    if let SchemaVersion::Exact((schema_id, _)) = version {
        let mut known = input.data.clone();
        // The history is read only when this version does not declare every key.
        if let Value::Object(known) = &mut known
            && known
                .keys()
                .any(|key| !entity_type_def.fields.contains_key(key))
        {
            let declared =
                schema_schemas::declared_fields(conn, workspace_id, schema_id, &input.entity_type)
                    .await?;
            known.retain(|key, _| declared.contains(key));
        }
        validate_stored_data(entity_type_def, &input.data, &known)?;
    } else {
        validate_data(entity_type_def, &input.data)?;
    }
    if let Some(provenance) = &input.provenance {
        // No later write can add an upstream, so every exported record passes this.
        provenance.require_named_upstream()?;
        // An exact version is an import. Later updates can drop checks or quoted text, so it accepts both.
        if matches!(version, SchemaVersion::Active) {
            provenance.require_quotes_in(&input.data, None)?;
            provenance.require_use_grounds()?;
        }
    }

    let provenance = input
        .provenance
        .map(serde_json::to_value)
        .transpose()
        .internal()?;
    let active = ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        schema_id: ActiveValue::Set(
            schema
                .schema_body_id
                .or_internal("schema body is missing")?,
        ),
        schema_version: ActiveValue::Set(schema.version),
        entity_type: ActiveValue::Set(input.entity_type),
        data: ActiveValue::Set(input.data),
        provenance: ActiveValue::Set(provenance),
        created_by: ActiveValue::Set(created_by),
        ..Default::default()
    };

    let saved = EntityRecord::from(active.insert(conn).await.internal()?);
    if crate::models::workspace_workspaces::versioning(conn, workspace_id).await?
        == WorkspaceVersioning::Enabled
    {
        crate::models::entity_versions::record(conn, &saved, saved.created_by).await?;
    }
    Ok(saved)
}

pub async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<EntityRecord, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        .filter(Column::DeletedAt.is_null())
        .into_model::<EntityRecord>()
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found(format!("entity '{id}' was not found")))
}

/// Fully replaces an existing entity's `data`.
///
/// Validation uses the entity's stored schema version even if the active version has moved on.
/// `updated_by` is the acting user's ID, or `None` for an unattributed service/automation access key.
pub async fn update(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: UpdateEntityInput,
) -> Result<EntityRecord, YorishiroError> {
    let UpdateEntityInput {
        id,
        data,
        updated_by,
        provenance,
        expected_updated_at,
    } = input;
    write_update(
        conn,
        workspace_id,
        id,
        EntityDataUpdate::Replace(data),
        updated_by,
        provenance,
        expected_updated_at,
    )
    .await
}

/// Applies RFC 7396 to an object; validate the resulting entity before saving it.
fn merge_patch(target: &mut Value, patch: Map<String, Value>) {
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let target = target.as_object_mut().expect("target is an object");
    for (key, value) in patch {
        match value {
            Value::Null => {
                target.remove(&key);
            }
            Value::Object(patch) => merge_patch(target.entry(key).or_insert(Value::Null), patch),
            value => {
                target.insert(key, value);
            }
        }
    }
}

/// The reference basis an update leaves: the time of the last change that counts for staleness.
/// An entity type with no `x-stale: false` field has none, so every change counts and `updated_at` is the basis.
/// `before` is the previous basis, or the previous `updated_at` when there was none.
fn stale_basis_after(
    entity_type_def: &schema_schemas::metaschema::EntityTypeDef,
    old: &Value,
    new: &Value,
    before: DateTimeWithTimeZone,
    now: DateTimeWithTimeZone,
) -> ActiveValue<Option<DateTimeWithTimeZone>> {
    if !entity_type_def.has_stale_exempt_fields() {
        ActiveValue::Set(None)
    } else if entity_type_def.changes_staleness(old, new) {
        ActiveValue::Set(Some(now))
    } else {
        ActiveValue::Set(Some(before))
    }
}

/// Refuse a write whose caller read an older state of the entity.
fn require_unchanged(
    existing: &EntityRecord,
    expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), YorishiroError> {
    if let Some(expected) = expected_updated_at
        && existing.updated_at != expected
    {
        return Err(YorishiroError::Conflict {
            message: format!(
                "entity '{}' changed while it was being edited (it is now {}); re-read it and retry",
                existing.id, existing.updated_at
            ),
        });
    }
    Ok(())
}

/// The active schema when the write moves the entity to it, else the version the entity is stored at.
async fn schema_to_write(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    existing: &EntityRecord,
    into_active: bool,
) -> Result<schema_schemas::SchemaRecord, YorishiroError> {
    if into_active {
        return schema_schemas::get_workspace_schema_locked(conn, workspace_id).await;
    }
    schema_schemas::get_exact_version(
        conn,
        workspace_id,
        existing.schema_id,
        existing.schema_version,
    )
    .await
}

pub(super) async fn write_update(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
    change: EntityDataUpdate,
    updated_by: Option<Uuid>,
    provenance: Option<EntityProvenance>,
    expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<EntityRecord, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    crate::models::entity_versions::lock_entity(conn, workspace_id, id).await?;
    let row = Entity::find_by_id(id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found(format!("entity '{id}' was not found")))?;
    let current_token = row.embedding_sync_token.clone();
    let previous_basis = row.stale_basis;
    let existing = EntityRecord::from(row);
    require_unchanged(&existing, expected_updated_at)?;
    let into_active = matches!(&change, EntityDataUpdate::MergeIntoActive(_));
    let schema = schema_to_write(conn, workspace_id, &existing, into_active).await?;
    let entity_type_def = resolve_entity_type(&schema.definition, &existing.entity_type)?;
    let conditional =
        expected_updated_at.is_some() || !matches!(&change, EntityDataUpdate::Replace(_));
    let data = match change {
        EntityDataUpdate::Replace(data) => data,
        EntityDataUpdate::Merge(patch) | EntityDataUpdate::MergeIntoActive(patch) => {
            let mut data = existing.data.clone();
            merge_patch(&mut data, patch);
            data
        }
    };
    // Claiming the active version means conforming to it, stored keys included.
    let tolerated = if into_active {
        &Value::Null
    } else {
        &existing.data
    };
    validate_stored_data(entity_type_def, &data, tolerated)?;
    if let Some(provenance) = &provenance {
        provenance.require_grounds_to_replace(existing.provenance.as_ref())?;
        provenance.require_kept_upstream(existing.provenance.as_ref())?;
        provenance.require_quotes_in(&data, existing.provenance.as_ref())?;
    }

    let workspace_versioning =
        crate::models::workspace_workspaces::versioning(conn, workspace_id).await?;
    if workspace_versioning == WorkspaceVersioning::Enabled {
        crate::models::entity_versions::record(
            conn,
            &existing,
            existing.updated_by.or(existing.created_by),
        )
        .await?;
    }
    let now: DateTimeWithTimeZone = crate::data::time::now().into();
    let stale_basis = stale_basis_after(
        entity_type_def,
        &existing.data,
        &data,
        previous_basis.unwrap_or_else(|| existing.updated_at.into()),
        now,
    );
    let mut active = ActiveModel {
        id: ActiveValue::Unchanged(id),
        data: ActiveValue::Set(data),
        updated_by: ActiveValue::Set(updated_by),
        updated_at: ActiveValue::Set(now),
        stale_basis,
        ..Default::default()
    };
    if into_active {
        active.schema_id = ActiveValue::Set(
            schema
                .schema_body_id
                .or_internal("schema body is missing")?,
        );
        active.schema_version = ActiveValue::Set(schema.version);
    }
    if let Some(provenance) = provenance {
        active.provenance = ActiveValue::Set(Some(serde_json::to_value(provenance).internal()?));
    }
    if workspace_versioning == WorkspaceVersioning::Enabled {
        active.version = ActiveValue::Set(existing.version + 1);
    }
    let saved = if conditional {
        update_if_token_matches(conn, workspace_id, id, current_token, active)
            .await?
            .map(EntityRecord::from)
            .ok_or_else(|| YorishiroError::Conflict {
                message: format!(
                    "entity '{id}' changed while it was being edited; re-read it and retry"
                ),
            })?
    } else {
        active
            .update(conn)
            .await
            .map_err(|error| YorishiroError::not_found_on_missing(error, "entity was not found"))
            .map(EntityRecord::from)?
    };
    record_saved(conn, workspace_versioning, &saved).await?;
    Ok(saved)
}

/// Writes `data` under an exact schema version as one step: validation, the row, and its history.
///
/// Fill-defaults and undo both change what an entity holds and which version it claims. Doing that as a plain row write would leave data no longer matching its declared version, which the next update and a re-import both reject, and would skip the history a normal write records.
///
/// `expected_token` is the embedding sync token the caller read; a row that moved on since is left alone and `None` is returned. `updated_by` is `NotSet` for a restore that is not a user edit.
pub(crate) async fn write_at_schema_version(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: WriteAtSchemaVersionInput,
) -> Result<Option<super::Model>, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    crate::models::entity_versions::lock_entity(conn, workspace_id, input.entity_id).await?;
    let existing = Entity::find_by_id(input.entity_id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .one(conn)
        .await
        .internal()?;
    let Some(existing) = existing else {
        return Ok(None);
    };
    if existing.embedding_sync_token != input.expected_token {
        return Ok(None);
    }
    let schema = schema_schemas::get_exact_version(
        conn,
        workspace_id,
        input.schema_id,
        input.schema_version,
    )
    .await?;
    let entity_type_def = resolve_entity_type(&schema.definition, &existing.entity_type)?;
    validate_data(entity_type_def, &input.data)?;

    let workspace_versioning =
        crate::models::workspace_workspaces::versioning(conn, workspace_id).await?;
    if workspace_versioning == WorkspaceVersioning::Enabled {
        crate::models::entity_versions::record(
            conn,
            &EntityRecord::from(existing.clone()),
            existing.updated_by.or(existing.created_by),
        )
        .await?;
    }
    let mut active = ActiveModel {
        id: ActiveValue::Unchanged(input.entity_id),
        data: ActiveValue::Set(input.data),
        schema_id: ActiveValue::Set(input.schema_id),
        schema_version: ActiveValue::Set(input.schema_version),
        updated_by: input.updated_by,
        // A fill or an undo changes the content, so the reference basis starts over.
        stale_basis: ActiveValue::Set(None),
        ..Default::default()
    };
    if workspace_versioning == WorkspaceVersioning::Enabled {
        active.version = ActiveValue::Set(existing.version + 1);
    }
    let Some(saved) = update_if_token_matches(
        conn,
        workspace_id,
        input.entity_id,
        input.expected_token,
        active,
    )
    .await?
    else {
        return Ok(None);
    };
    record_saved(
        conn,
        workspace_versioning,
        &EntityRecord::from(saved.clone()),
    )
    .await?;
    Ok(Some(saved))
}

/// Records the state a write just saved: a new version while enabled, an in-place overwrite while suspended.
async fn record_saved(
    conn: &impl ConnectionTrait,
    versioning: WorkspaceVersioning,
    saved: &EntityRecord,
) -> Result<(), YorishiroError> {
    match versioning {
        WorkspaceVersioning::Enabled => {
            crate::models::entity_versions::record_new(
                conn,
                saved,
                saved.updated_by.or(saved.created_by),
            )
            .await
        }
        WorkspaceVersioning::Suspended => {
            crate::models::entity_versions::overwrite_current(conn, saved).await
        }
        WorkspaceVersioning::Disabled => Ok(()),
    }
}

/// A conditional write also uses the model hooks for timestamps and embedding invalidation.
pub(crate) async fn update_if_token_matches(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
    token: String,
    active: ActiveModel,
) -> Result<Option<super::Model>, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    let active = active.before_save(conn, false).await.internal()?;
    let mut rows = Entity::update_many()
        .set(active)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        // Unlike timestamp text, this value compares identically on both backends.
        .filter(Column::EmbeddingSyncToken.eq(token))
        .exec_with_returning(conn)
        .await
        .internal()?;
    Ok(rows.pop())
}

/// Deletes an entity.
///
/// With versioning enabled the row stays as a delete marker and its history remains, so it can be restored.
/// Relations and embeddings of a marked entity are removed either way: a restore does not bring them back.
pub async fn delete(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<(), YorishiroError> {
    delete_counting(conn, workspace_id, id).await?;
    Ok(())
}

/// [`delete`], returning how many relations went with the record.
pub(crate) async fn delete_counting(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<u64, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;
    use crate::models::_entities::{entity_embeddings, entity_relations};

    crate::models::entity_versions::lock_entity(conn, workspace_id, id).await?;
    let entity = Entity::find_by_id(id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found(format!("entity '{id}' was not found")))?;
    let workspace_versioning =
        crate::models::workspace_workspaces::versioning(conn, workspace_id).await?;

    // Removed before the record: a physical delete would otherwise cascade to them unseen.
    let relations = entity_relations::Entity::delete_many()
        .filter(entity_relations::Column::WorkspaceId.eq(workspace_id))
        .filter(
            Condition::any()
                .add(entity_relations::Column::SourceId.eq(id))
                .add(entity_relations::Column::TargetId.eq(id)),
        )
        .exec(conn)
        .await
        .internal()?;
    match workspace_versioning {
        WorkspaceVersioning::Enabled => {
            crate::models::entity_versions::record(
                conn,
                &EntityRecord::from(entity.clone()),
                entity.updated_by.or(entity.created_by),
            )
            .await?;
            let mut active: ActiveModel = entity.into();
            active.deleted_at = ActiveValue::Set(Some(crate::data::time::now().into()));
            active.update(conn).await.internal()?;
        }
        WorkspaceVersioning::Suspended | WorkspaceVersioning::Disabled => {
            Entity::delete_many()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .filter(Column::Id.eq(id))
                .exec(conn)
                .await
                .internal()?;
            super::forget_entity(conn, workspace_id, id).await?;
        }
    }

    entity_embeddings::Entity::delete_many()
        .filter(entity_embeddings::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_embeddings::Column::EntityId.eq(id))
        .exec(conn)
        .await
        .internal()?;
    super::touch_content_revision(conn, workspace_id)
        .await
        .internal()?;
    Ok(relations.rows_affected)
}

/// Lists workspace entities with optional JSON containment filtering.
pub async fn list(
    conn: &(impl ConnectionTrait + StreamTrait),
    workspace_id: Uuid,
    query: ListEntitiesQuery,
) -> Result<Vec<EntityRecord>, YorishiroError> {
    list_workspaces(conn, &[workspace_id], None, query).await
}

pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: ListEntitiesQuery,
) -> Result<Vec<EntityRecord>, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListEntities).await?;
    let txn = crate::db::begin_workspace_list(ctx, actor.tenant_id, &workspaces).await?;
    let records = list_workspaces(&txn, &workspaces, Some(actor.tenant_id), query).await?;
    txn.commit().await.internal()?;
    Ok(records)
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<EntityRecord, YorishiroError> {
    let record = WorkspaceSession::read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(id),
        Action::GetEntity,
        async |session| get(session.txn(), session.workspace_id()?, id).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::GetEntity,
        &serde_json::json!({"entity_id": id}),
    );
    Ok(record)
}

/// The most records one batch read returns.
const MAX_BATCH_GET: usize = 100;

/// Why one entity of a batch read is missing from it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct EntityReadFailure {
    code: &'static str,
    message: String,
}

/// What a batch read got for one requested ID: the record or the reason there is none.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct EntityReadOutcome {
    entity_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    entity: Option<EntityRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<EntityReadFailure>,
}

/// Reads each ID with the authorization of a single read, so a batch shows nothing a single read would not.
/// A missing or refused entity is reported in its place; any other failure fails the whole call.
pub(crate) async fn get_many_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    ids: Vec<Uuid>,
    omit_data: bool,
) -> Result<Vec<EntityReadOutcome>, YorishiroError> {
    if ids.is_empty() || ids.len() > MAX_BATCH_GET {
        return Err(YorishiroError::invalid_input(
            format!("entity_ids must hold 1 to {MAX_BATCH_GET} IDs"),
            "split the IDs over several calls",
        ));
    }
    let mut outcomes = Vec::with_capacity(ids.len());
    for entity_id in ids {
        let (entity, error) = match get_for_actor(ctx, actor, entity_id).await {
            Ok(mut record) => {
                if omit_data {
                    record.keep_lapsed_quotes();
                    record.data = Json::Null;
                }
                (Some(record), None)
            }
            Err(
                error @ (YorishiroError::NotFound { .. }
                | YorishiroError::AccessDenied { .. }
                | YorishiroError::WorkspaceAccessDenied),
            ) => (
                None,
                Some(EntityReadFailure {
                    code: error.trail_code(),
                    message: error.trail_message(),
                }),
            ),
            Err(error) => return Err(error),
        };
        // The batch succeeds, so the refused read is only visible if it is noted.
        if let Some(failure) = &error {
            crate::controllers::middleware::access_log::noted(
                Action::GetEntity,
                &serde_json::json!({"entity_id": entity_id, "error": failure.code}),
            );
        }
        outcomes.push(EntityReadOutcome {
            entity_id,
            entity,
            error,
        });
    }
    Ok(outcomes)
}

pub(crate) async fn create_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    input: CreateEntityInput,
) -> Result<EntityRecord, YorishiroError> {
    let mut actor = actor.clone();
    let workspace_id =
        crate::models::iam::access::select_workspace(&ctx.db, &actor, Action::CreateEntity).await?;
    actor.workspace_id = Some(workspace_id);
    let quotas = crate::data::quotas::for_tenant(ctx, actor.tenant_id).await?;
    let record = WorkspaceSession::run(
        ctx,
        actor,
        WorkspaceTarget::Workspace(workspace_id),
        Some(Action::CreateEntity),
        async |session| {
            let txn = session.txn();
            let user_id = session.ctx.user_id;
            let record = insert_entity(
                txn,
                workspace_id,
                SchemaVersion::Active,
                input,
                user_id,
                quotas.entities,
            )
            .await?;
            crate::workers::embedding_sync::enqueue_many_after_write(
                ctx,
                workspace_id,
                vec![record.id],
                txn,
            )
            .await?;
            Ok(record)
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::CreateEntity,
        &serde_json::json!({"entity_id": record.id, "entity_type": record.entity_type}),
    );
    Ok(record)
}

pub(crate) async fn update_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
    change: EntityDataUpdate,
    provenance: Option<EntityProvenance>,
    expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<EntityRecord, YorishiroError> {
    let record = WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(id),
        Some(Action::UpdateEntity),
        async |session| {
            let workspace_id = session.workspace_id()?;
            let txn = session.txn();
            let record = write_update(
                txn,
                workspace_id,
                id,
                change,
                session.ctx.user_id,
                provenance,
                expected_updated_at,
            )
            .await?;
            crate::workers::embedding_sync::enqueue_many_after_write(
                ctx,
                workspace_id,
                vec![record.id],
                txn,
            )
            .await?;
            Ok(record)
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::UpdateEntity,
        &serde_json::json!({"entity_id": id}),
    );
    Ok(record)
}

/// The most records one bulk patch writes.
pub(crate) const MAX_BULK_PATCH: usize = 100;

/// One bulk patch request: the selection and the merge patch applied to each record.
pub(crate) struct BulkPatchInput {
    pub entity_ids: Vec<Uuid>,
    pub entity_type: Option<String>,
    pub filter: Option<Value>,
    pub patch: Map<String, Value>,
}

/// Applies one merge patch to every selected record, all in one transaction.
pub(crate) async fn bulk_patch_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    input: BulkPatchInput,
) -> Result<usize, YorishiroError> {
    let target = match actor.workspace_id {
        Some(workspace_id) => WorkspaceTarget::Workspace(workspace_id),
        None => WorkspaceTarget::Entity(input.entity_ids.first().copied().ok_or_else(|| {
            YorishiroError::invalid_input(
                "no workspace is selected",
                "send the workspace id in the workspace header when the selection is a filter",
            )
        })?),
    };
    let updated = WorkspaceSession::run(
        ctx,
        actor.clone(),
        target,
        Some(Action::UpdateEntity),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            let mut ids = bulk_targets(txn, workspace_id, &input).await?;
            // Lock every target in a stable order first: a single PATCH locks one entity before the
            // workspace row, so writing as we select could close a lock cycle. The second lock is the same one.
            ids.sort();
            for id in &ids {
                crate::models::entity_versions::lock_entity(txn, workspace_id, *id).await?;
            }
            let mut updated = Vec::new();
            for id in &ids {
                // The selection was read before the locks; a record that no longer matches is left alone.
                if !selection_matches(txn, workspace_id, &input, *id).await? {
                    continue;
                }
                let record = write_update(
                    txn,
                    workspace_id,
                    *id,
                    EntityDataUpdate::Merge(input.patch.clone()),
                    session.ctx.user_id,
                    None,
                    None,
                )
                .await?;
                crate::workers::embedding_sync::enqueue_many_after_write(
                    ctx,
                    workspace_id,
                    vec![record.id],
                    txn,
                )
                .await?;
                updated.push(record.id);
            }
            Ok(updated)
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::UpdateEntity,
        &serde_json::json!({"updated": updated.len()}),
    );
    // One note per record, so the trail can be searched by the record that changed.
    for entity_id in &updated {
        crate::controllers::middleware::access_log::noted(
            Action::UpdateEntity,
            &serde_json::json!({"entity_id": entity_id}),
        );
    }
    Ok(updated.len())
}

/// Whether a locked record still satisfies the selection's type and filter.
async fn selection_matches(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: &BulkPatchInput,
    id: Uuid,
) -> Result<bool, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity};

    let Some(row) = Entity::find_by_id(id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .one(conn)
        .await
        .internal()?
    else {
        return Ok(false);
    };
    Ok(input
        .entity_type
        .as_ref()
        .is_none_or(|entity_type| row.entity_type == *entity_type)
        && input
            .filter
            .as_ref()
            .is_none_or(|filter| crate::models::json_containment::contains(&row.data, filter)))
}

/// The IDs the selection names, refused when it names more than [`MAX_BULK_PATCH`].
async fn bulk_targets(
    conn: &(impl ConnectionTrait + StreamTrait),
    workspace_id: Uuid,
    input: &BulkPatchInput,
) -> Result<Vec<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity};

    let scoped = || {
        let mut select = Entity::find()
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::DeletedAt.is_null());
        if !input.entity_ids.is_empty() {
            select = select.filter(Column::Id.is_in(input.entity_ids.iter().copied()));
        }
        if let Some(entity_type) = &input.entity_type {
            select = select.filter(Column::EntityType.eq(entity_type.clone()));
        }
        select
    };
    let cap = u64::try_from(MAX_BULK_PATCH).unwrap_or(u64::MAX) + 1;
    let ids: Vec<Uuid> = match (&input.filter, crate::db::is_sqlite(conn)) {
        // SQLite has no JSON containment operator, so the candidates are filtered in Rust.
        (Some(filter), true) => {
            let mut rows = scoped()
                .select_only()
                .column(Column::Id)
                .column(Column::Data)
                .into_tuple::<(Uuid, Value)>()
                .stream(conn)
                .await
                .internal()?;
            let mut ids = Vec::new();
            while let Some((id, data)) = rows.try_next().await.internal()? {
                if crate::models::json_containment::contains(&data, filter) {
                    ids.push(id);
                    if ids.len() >= usize::try_from(cap).unwrap_or(usize::MAX) {
                        break;
                    }
                }
            }
            ids
        }
        (Some(filter), false) => {
            use sea_orm::sea_query::extension::postgres::PgExpr;
            scoped()
                .select_only()
                .column(Column::Id)
                .filter(Expr::col(Column::Data).contains(Expr::val(filter.clone())))
                .limit(cap)
                .into_tuple::<Uuid>()
                .all(conn)
                .await
                .internal()?
        }
        (None, _) => scoped()
            .select_only()
            .column(Column::Id)
            .limit(cap)
            .into_tuple::<Uuid>()
            .all(conn)
            .await
            .internal()?,
    };
    if ids.len() > MAX_BULK_PATCH {
        return Err(YorishiroError::invalid_input(
            format!("a bulk patch writes at most {MAX_BULK_PATCH} records"),
            "narrow the filter or split the patch into several calls",
        ));
    }
    Ok(ids)
}

pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<(), YorishiroError> {
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(id),
        Some(Action::DeleteEntity),
        async |session| delete(session.txn(), session.workspace_id()?, id).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::DeleteEntity,
        &serde_json::json!({"entity_id": id}),
    );
    Ok(())
}

/// The rows a listing selects: scope, type, schema version, ordering and cursor, with the content filter applied in SQL where the backend can.
/// A filter SQLite cannot push into SQL is left in the returned `Option` for the caller to apply row by row.
fn scoped_select(
    conn: &impl ConnectionTrait,
    workspaces: &[Uuid],
    tenant_id: Option<Uuid>,
    query: &mut ListEntitiesQuery,
) -> (Select<Entity>, Option<Json>) {
    use sea_orm::sea_query::extension::postgres::PgExpr;

    use crate::models::_entities::entity_entities::Column;

    let mut select = Entity::find()
        .filter(Column::WorkspaceId.is_in(workspaces.iter().copied()))
        .filter(Column::DeletedAt.is_null());
    if let Some(tenant_id) = tenant_id {
        select = select.filter(Column::WorkspaceId.in_subquery(
            crate::models::workspace_workspaces::ids_for_tenant(tenant_id),
        ));
    }
    if let Some(entity_type) = query.entity_type.take() {
        select = select.filter(Column::EntityType.eq(entity_type));
    }
    if let Some(schema_version) = query.schema_version {
        select = select.filter(Column::SchemaVersion.eq(schema_version));
    }

    let order_column = match query.order_by {
        EntityOrderBy::CreatedAt => Column::CreatedAt,
        EntityOrderBy::UpdatedAt => Column::UpdatedAt,
    };
    let descending = query.direction == SortDirection::Desc;
    if let Some(after) = query.after {
        let at: DateTimeWithTimeZone = after.at.into();
        let past = if descending {
            Condition::any().add(order_column.lt(at)).add(
                Condition::all()
                    .add(order_column.eq(at))
                    .add(Column::Id.lt(after.id)),
            )
        } else {
            Condition::any().add(order_column.gt(at)).add(
                Condition::all()
                    .add(order_column.eq(at))
                    .add(Column::Id.gt(after.id)),
            )
        };
        select = select.filter(past);
    }
    select = if descending {
        select.order_by_desc(order_column).order_by_desc(Column::Id)
    } else {
        select.order_by_asc(order_column).order_by_asc(Column::Id)
    };
    let mut filter = query.filter.take();
    if !crate::db::is_sqlite(conn)
        && let Some(filter) = filter.take()
    {
        select = select.filter(Expr::col(Column::Data).contains(Expr::val(filter)));
    }
    (select, filter)
}

async fn list_workspaces(
    conn: &(impl ConnectionTrait + StreamTrait),
    workspaces: &[Uuid],
    tenant_id: Option<Uuid>,
    mut query: ListEntitiesQuery,
) -> Result<Vec<EntityRecord>, YorishiroError> {
    let (select, filter) = scoped_select(conn, workspaces, tenant_id, &mut query);
    if filter.is_some() || query.due.is_some() {
        return stream_matching_entities(conn, select, filter.as_ref(), &query).await;
    }
    let mut records = select
        .limit(query.page.limit())
        .offset(query.page.offset())
        .into_model::<EntityRecord>()
        .all(conn)
        .await
        .internal()?;
    if query.omit_data {
        for record in &mut records {
            record.data = Json::Null;
        }
    }
    Ok(records)
}

/// Whether a row satisfies the due-date check and any content filter that SQL did not apply.
fn row_matches(row: &EntityRecord, filter: Option<&Json>, query: &ListEntitiesQuery) -> bool {
    let matches_due = query.due.as_ref().is_none_or(|(field, cutoff)| {
        row.data
            .get(field)
            .and_then(Json::as_str)
            .is_some_and(|text| {
                text.parse::<chrono::NaiveDate>()
                    .is_ok_and(|date| date <= *cutoff && date.to_string() == text)
            })
    });
    matches_due
        && filter.is_none_or(|filter| crate::models::json_containment::contains(&row.data, filter))
}

async fn stream_matching_entities(
    conn: &(impl ConnectionTrait + StreamTrait),
    select: Select<Entity>,
    filter: Option<&Json>,
    query: &ListEntitiesQuery,
) -> Result<Vec<EntityRecord>, YorishiroError> {
    // Apply pagination after containment and date checks, in listing order.
    let mut rows = select
        .into_model::<EntityRecord>()
        .stream(conn)
        .await
        .internal()?;
    let mut page = Vec::new();
    let mut offset = query.page.offset();
    while (page.len() as u64) < query.page.limit()
        && let Some(mut row) = rows.try_next().await.internal()?
    {
        if !row_matches(&row, filter, query) {
            continue;
        }
        if offset > 0 {
            offset -= 1;
            continue;
        }
        if query.omit_data {
            row.data = Json::Null;
        }
        page.push(row);
    }
    Ok(page)
}

/// Counts the entities a listing's filters match, ignoring its cursor and page size.
async fn count_workspaces(
    conn: &(impl ConnectionTrait + StreamTrait),
    workspaces: &[Uuid],
    tenant_id: Option<Uuid>,
    mut query: ListEntitiesQuery,
) -> Result<i64, YorishiroError> {
    query.after = None;
    let (select, filter) = scoped_select(conn, workspaces, tenant_id, &mut query);
    if filter.is_none() && query.due.is_none() {
        return select
            .count(conn)
            .await
            .internal()
            .and_then(|count| i64::try_from(count).internal());
    }
    let mut rows = select
        .into_model::<EntityRecord>()
        .stream(conn)
        .await
        .internal()?;
    let mut total = 0_i64;
    while let Some(row) = rows.try_next().await.internal()? {
        if row_matches(&row, filter.as_ref(), &query) {
            total += 1;
        }
    }
    Ok(total)
}

/// One page of a listing in cursor order, with the total when asked for.
pub(crate) async fn page_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: ListEntitiesQuery,
    page_size: i64,
    include_total: bool,
) -> Result<EntityPage, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListEntities).await?;
    // A total is read after the page, so both share one snapshot when a total is asked for.
    let isolation = include_total.then_some(sea_orm::IsolationLevel::RepeatableRead);
    let txn = crate::db::begin_workspace_list_with_isolation(
        ctx,
        actor.tenant_id,
        &workspaces,
        isolation,
    )
    .await?;
    let tenant_id = Some(actor.tenant_id);
    let size = page_size.max(1);
    // One row past the page says whether another page follows.
    let mut lookahead = query.clone();
    lookahead.page = crate::models::pagination::ListParams::new(Some(size.saturating_add(1)), None);
    let (order_by, direction) = (query.order_by, query.direction);
    let mut items = list_workspaces(&txn, &workspaces, tenant_id, lookahead).await?;
    let has_more = items.len() > usize::try_from(size).unwrap_or(usize::MAX);
    items.truncate(usize::try_from(size).unwrap_or(usize::MAX));
    let next_cursor = items.last().filter(|_| has_more).map(|last| {
        let at = match order_by {
            EntityOrderBy::CreatedAt => last.created_at,
            EntityOrderBy::UpdatedAt => last.updated_at,
        };
        EntityCursor { at, id: last.id }.encode(order_by, direction)
    });
    let total_count = if include_total {
        Some(count_workspaces(&txn, &workspaces, tenant_id, query).await?)
    } else {
        None
    };
    txn.commit().await.internal()?;
    Ok(EntityPage {
        items,
        total_count,
        next_cursor,
    })
}
