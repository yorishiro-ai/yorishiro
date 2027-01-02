//! Relation model: records and operations, with each relation type validated against the schema of its source entity.

use crate::error::OptionExt;
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{ActiveValue, FromQueryResult, QueryOrder, QuerySelect, Statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
pub use crate::models::_entities::entity_relations::{ActiveModel, Entity, Model};
use crate::models::db_enum::db_enum;
use crate::models::entity_entities::{self, EntityRecord};

mod staleness;
pub use staleness::{StaleReason, StaleRelationReason, StaleTargetChange};

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RelationStatus {
        Active = "active",
        Deprecated = "deprecated",
        Archived = "archived",
        Reference = "reference",
    }
}

db_enum! {
    /// Why a relation was demoted to reference-only. Only the kind is stored, not free text.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DemotionReason {
        EvidenceUnavailable = "evidence_unavailable",
        SourceChanged = "source_changed",
        VerificationFailed = "verification_failed",
        Other = "other",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RelationRecord {
    #[serde(rename = "relation_id")]
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub source_id: Uuid,
    pub target_id: Uuid,
    pub relation_type: String,
    pub properties: Value,
    pub status: RelationStatus,
    pub created_at: DateTime<FixedOffset>,
    /// The referenced target entity's version when the reference was recorded or refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_version: Option<i32>,
    /// The referenced target entity's `updated_at` when the reference was recorded or refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_updated_at: Option<DateTime<FixedOffset>>,
    /// When the reference snapshot was recorded or last refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referenced_at: Option<DateTime<FixedOffset>>,
    /// True when the referenced target entity changed after the recorded snapshot.
    #[serde(default)]
    pub stale: bool,
    /// The user who last verified this relation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_by: Option<Uuid>,
    /// How the relation was verified against its source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_method: Option<String>,
    /// When the relation was last verified; stamped by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<DateTime<FixedOffset>>,
    /// When the relation should be doubted or reverified again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doubt_after: Option<NaiveDate>,
    /// Why the relation was demoted to `reference`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demotion_reason: Option<DemotionReason>,
    /// When the relation was demoted to `reference`; stamped by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demoted_at: Option<DateTime<FixedOffset>>,
}

/// Stored reference and verification metadata, preserved on import.
/// Who verified a relation and when are not carried over, because a document could claim any of them.
#[derive(Clone, Default)]
pub(crate) struct RelationStamps {
    pub reference_version: Option<i32>,
    pub reference_updated_at: Option<DateTime<FixedOffset>>,
    pub referenced_at: Option<DateTime<FixedOffset>>,
    /// Whether the exported reference was already stale when it was recorded.
    pub stale: bool,
    pub verification_method: Option<String>,
    pub doubt_after: Option<NaiveDate>,
    pub demotion_reason: Option<DemotionReason>,
    pub demoted_at: Option<DateTime<FixedOffset>>,
}

impl From<&RelationRecord> for RelationStamps {
    fn from(record: &RelationRecord) -> Self {
        Self {
            reference_version: record.reference_version,
            reference_updated_at: record.reference_updated_at,
            referenced_at: record.referenced_at,
            stale: record.stale,
            verification_method: record.verification_method.clone(),
            doubt_after: record.doubt_after,
            demotion_reason: record.demotion_reason,
            demoted_at: record.demoted_at,
        }
    }
}

fn parse_status(model: &Model) -> Result<RelationStatus, YorishiroError> {
    RelationStatus::from_db_str(&model.status).ok_or_else(|| {
        YorishiroError::Internal(format!("unknown relation status: {}", model.status).into())
    })
}

fn parse_demotion_reason(model: &Model) -> Result<Option<DemotionReason>, YorishiroError> {
    model
        .demotion_reason
        .as_deref()
        .map(|raw| {
            DemotionReason::from_db_str(raw).ok_or_else(|| {
                YorishiroError::Internal(format!("unknown demotion reason: {raw}").into())
            })
        })
        .transpose()
}

/// What a relation compares its snapshot with: the target's current version and `updated_at`, and the time of its last change that counts for staleness.
#[derive(Clone, Copy)]
struct TargetState {
    version: i32,
    updated_at: DateTime<FixedOffset>,
    /// `stale_basis`, or `updated_at` when every change counts.
    basis: DateTime<FixedOffset>,
}

fn target_is_stale(model: &Model, target: Option<TargetState>) -> bool {
    let (Some(reference_version), Some(reference_updated_at)) =
        (model.reference_version, model.reference_updated_at)
    else {
        return false;
    };
    let Some(target) = target else {
        return true;
    };
    // A target that changed only in fields marked `x-stale: false` keeps its basis, so a snapshot of that basis is still fresh.
    let same_basis = model
        .reference_basis
        .is_some_and(|basis| basis.with_timezone(&Utc) == target.basis.with_timezone(&Utc));
    !same_basis
        && (target.version != reference_version
            || target.updated_at.with_timezone(&Utc) != reference_updated_at.with_timezone(&Utc))
}

fn into_record(
    model: Model,
    target: Option<TargetState>,
) -> Result<RelationRecord, YorishiroError> {
    let status = parse_status(&model)?;
    let demotion_reason = parse_demotion_reason(&model)?;
    let stale = target_is_stale(&model, target);
    Ok(RelationRecord {
        id: model.id,
        workspace_id: model.workspace_id,
        source_id: model.source_id,
        target_id: model.target_id,
        relation_type: model.relation_type,
        properties: model.properties,
        status,
        created_at: model.created_at,
        reference_version: model.reference_version,
        reference_updated_at: model.reference_updated_at,
        referenced_at: model.referenced_at,
        stale,
        verified_by: model.verified_by,
        verification_method: model.verification_method,
        verified_at: model.verified_at,
        doubt_after: model.doubt_after,
        demotion_reason,
        demoted_at: model.demoted_at,
    })
}

#[derive(FromQueryResult)]
struct TargetStateRow {
    id: Uuid,
    version: i32,
    updated_at: DateTime<FixedOffset>,
    stale_basis: Option<DateTime<FixedOffset>>,
}

impl From<TargetStateRow> for TargetState {
    fn from(row: TargetStateRow) -> Self {
        Self {
            version: row.version,
            updated_at: row.updated_at,
            basis: row.stale_basis.unwrap_or(row.updated_at),
        }
    }
}

async fn target_state(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    target_id: Uuid,
) -> Result<Option<TargetState>, YorishiroError> {
    let mut states = target_states_for_workspaces(conn, &[workspace_id], &[target_id]).await?;
    Ok(states.remove(&target_id))
}

async fn target_states_for_workspaces(
    conn: &impl ConnectionTrait,
    workspaces: &[Uuid],
    target_ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, TargetState>, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity as Entities};

    if target_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = Entities::find()
        .select_only()
        .columns([
            Column::Id,
            Column::Version,
            Column::UpdatedAt,
            Column::StaleBasis,
        ])
        .filter(Column::WorkspaceId.is_in(workspaces.iter().copied()))
        .filter(Column::Id.is_in(target_ids.iter().copied()))
        .into_model::<TargetStateRow>()
        .all(conn)
        .await
        .internal()?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, TargetState::from(row)))
        .collect())
}

/// Converts stored relation rows for export, computing staleness from the target's current state.
pub(crate) async fn records_for_export(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    models: Vec<Model>,
) -> Result<Vec<RelationRecord>, YorishiroError> {
    let target_ids: Vec<Uuid> = models.iter().map(|model| model.target_id).collect();
    let states = target_states_for_workspaces(conn, &[workspace_id], &target_ids).await?;
    models
        .into_iter()
        .map(|model| {
            let target = states.get(&model.target_id).copied();
            into_record(model, target)
        })
        .collect()
}

crate::models::stamped::stamped_behavior!(id, created);

pub(crate) async fn workspace_for_actor(
    db: &impl ConnectionTrait,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let record = Entity::find_by_id(id)
        .one(db)
        .await
        .internal()?
        .or_not_found("relation was not found")?;
    crate::models::iam::access::check_workspace_target(db, actor, record.workspace_id).await
}

pub struct CreateRelationInput {
    pub source_id: Uuid,
    pub target_id: Uuid,
    pub relation_type: String,
    pub properties: Value,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "UpdateRelationRequest")]
pub(crate) struct UpdateRelationInput {
    /// The path names the relation, so the body never does.
    #[serde(skip)]
    pub id: Uuid,
    /// `active`, `deprecated`, `archived`, or `reference`.
    /// Demoting to `reference` requires `demotion_reason`.
    pub status: Option<RelationStatus>,
    /// Records a verification stamp: the server stores this method, the authenticated actor, and the current time.
    pub verification_method: Option<String>,
    /// Date after which the relation should be doubted or checked again (YYYY-MM-DD).
    pub doubt_after: Option<NaiveDate>,
    /// Kind of reason for demoting to `reference`: `evidence_unavailable`, `source_changed`, `verification_failed`, or `other`.
    pub demotion_reason: Option<DemotionReason>,
    /// When true, records the referenced target's current version and updated time as a fresh reference snapshot.
    pub refresh_reference: Option<bool>,
}

#[derive(Default)]
pub struct ListRelationsQuery {
    pub source_id: Option<Uuid>,
    pub target_id: Option<Uuid>,
    pub relation_type: Option<String>,
    /// Restricts the listing to one state.
    /// `None` lists every state, so a caller that does not pass `status` sees deprecated and archived relations along with every other state.
    pub status: Option<RelationStatus>,
    /// Restricts the listing to relations whose referenced target changed since the recorded snapshot (`true`) or not (`false`).
    pub stale: Option<bool>,
    pub page: crate::models::pagination::ListParams,
}

/// Validates that `relation_type` doesn't conflict with the source/target `entity_types`.
/// The metaschema definition comes from the source entity's stored version, so existing relationships survive changes to the active schema.
async fn validate_relation_type(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    source: &EntityRecord,
    target: &EntityRecord,
    relation_type: &str,
) -> Result<(), YorishiroError> {
    let schema = crate::models::schema_schemas::get_exact_version(
        conn,
        workspace_id,
        source.schema_id,
        source.schema_version,
    )
    .await?;

    let Some(relation_def) = schema.definition.relation_types.get(relation_type) else {
        // Existing relations keep the version they were made under, so a new relation is the place where a stale entity shows up. Say which versions are involved and how to move.
        let active =
            crate::models::schema_schemas::get_workspace_schema(conn, workspace_id).await?;
        let message = if source.schema_version == active.version {
            format!(
                "relation_type '{relation_type}' is not defined in schema '{}' at schema version {}",
                schema.definition.name, source.schema_version
            )
        } else {
            format!(
                "relation_type '{relation_type}' is not defined in schema '{}' at the source \
                 entity's schema version {} (active version is {}); run the fill-defaults \
                 migration (fill_entity_defaults) to bring the entity to the active version",
                schema.definition.name, source.schema_version, active.version
            )
        };
        return Err(YorishiroError::RelationTypeMismatch { message });
    };

    require_endpoint_types(relation_def, source, target, relation_type)
}

fn require_endpoint_types(
    relation_def: &crate::models::schema_schemas::metaschema::RelationTypeDef,
    source: &EntityRecord,
    target: &EntityRecord,
    relation_type: &str,
) -> Result<(), YorishiroError> {
    if relation_def.source != source.entity_type || relation_def.target != target.entity_type {
        return Err(YorishiroError::RelationTypeMismatch {
            message: format!(
                "relation_type '{relation_type}' expects source='{}' target='{}', \
                 but got source='{}' target='{}'",
                relation_def.source, relation_def.target, source.entity_type, target.entity_type
            ),
        });
    }

    Ok(())
}

/// Refuses a relation type that the active version dropped or redefined, even when the source entity is still on an older version.
/// A workspace without an active schema has nothing newer to conform to.
async fn require_in_active_schema(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    source: &EntityRecord,
    target: &EntityRecord,
    relation_type: &str,
) -> Result<(), YorishiroError> {
    // Locked, so an activation cannot drop the type between this check and the insert.
    let active = match crate::models::schema_schemas::get_workspace_schema_locked(
        conn,
        workspace_id,
    )
    .await
    {
        Ok(active) => active,
        Err(YorishiroError::NotFound { .. }) => return Ok(()),
        Err(error) => return Err(error),
    };
    let relation_def = active
        .definition
        .relation_types
        .get(relation_type)
        .ok_or_else(|| YorishiroError::RelationTypeMismatch {
            message: format!(
                "relation_type '{relation_type}' is not defined in the active schema version {}",
                active.version
            ),
        })?;
    require_endpoint_types(relation_def, source, target, relation_type)
}

/// Creates a new relation: verifies both the source and target entities exist and that `relation_type` matches the metaschema's source/target constraint, records a reference snapshot of the target, then persists it.
pub async fn create(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: CreateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    create_with_stamps(conn, workspace_id, input, RelationStatus::Active, None).await
}

/// Creates a relation while preserving exported reference/verification stamps.
/// Without `stamps` the relation is new, so the active schema version must allow it too.
/// An import passes them, because it restores relations made under older versions.
pub(crate) async fn create_with_stamps(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: CreateRelationInput,
    status: RelationStatus,
    stamps: Option<RelationStamps>,
) -> Result<RelationRecord, YorishiroError> {
    // Both endpoints are locked before they are read, in id order so two relations between the same pair cannot deadlock. A delete marks an endpoint under the same lock, so it cannot slip in between the existence check and the insert.
    let (first, second) = if input.source_id <= input.target_id {
        (input.source_id, input.target_id)
    } else {
        (input.target_id, input.source_id)
    };
    crate::models::entity_versions::lock_entity(conn, workspace_id, first).await?;
    if second != first {
        crate::models::entity_versions::lock_entity(conn, workspace_id, second).await?;
    }
    let source = entity_entities::get(conn, workspace_id, input.source_id).await?;
    let target = entity_entities::get(conn, workspace_id, input.target_id).await?;
    validate_relation_type(conn, workspace_id, &source, &target, &input.relation_type).await?;
    if stamps.is_none() {
        require_in_active_schema(conn, workspace_id, &source, &target, &input.relation_type)
            .await?;
    }
    let stamps = stamps.unwrap_or_default();

    let properties = if Value::is_null(&input.properties) {
        json!({})
    } else {
        input.properties
    };

    // A new relation records what its target looked like at creation unless an import carries its own snapshot.
    // A fresh exported snapshot is rebound to the imported target's identity; an already stale one keeps its old snapshot so that stale relations stay stale after import.
    let has_snapshot = stamps.reference_version.is_some() || stamps.reference_updated_at.is_some();
    let snapshot_created = !has_snapshot;
    let recapture = snapshot_created || !stamps.stale;
    let target_now = target_state(conn, workspace_id, input.target_id).await?;
    let reference_basis = if recapture {
        target_now.map(|state| state.basis)
    } else {
        None
    };
    let reference_version = if recapture {
        Some(target.version)
    } else {
        stamps.reference_version
    };
    let reference_updated_at = if recapture {
        Some(target.updated_at.into())
    } else {
        stamps.reference_updated_at
    };
    let referenced_at = if snapshot_created {
        Some(crate::data::time::now().into())
    } else {
        stamps.referenced_at
    };

    let active = ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        source_id: ActiveValue::Set(input.source_id),
        target_id: ActiveValue::Set(input.target_id),
        relation_type: ActiveValue::Set(input.relation_type.clone()),
        properties: ActiveValue::Set(properties),
        status: ActiveValue::Set(status.as_db_str().to_string()),
        reference_version: ActiveValue::Set(reference_version),
        reference_updated_at: ActiveValue::Set(reference_updated_at),
        reference_basis: ActiveValue::Set(reference_basis),
        referenced_at: ActiveValue::Set(referenced_at),
        verification_method: ActiveValue::Set(stamps.verification_method),
        doubt_after: ActiveValue::Set(stamps.doubt_after),
        demotion_reason: ActiveValue::Set(
            stamps
                .demotion_reason
                .map(|reason| reason.as_db_str().to_string()),
        ),
        demoted_at: ActiveValue::Set(stamps.demoted_at),
        ..Default::default()
    };
    let saved = active.insert(conn).await.map_err(|err| {
        if YorishiroError::is_foreign_key_violation(&err) {
            // Another transaction deleted an endpoint between the existence check and the insert.
            YorishiroError::not_found(format!(
                "source '{}' or target '{}' no longer exists",
                input.source_id, input.target_id
            ))
        } else {
            YorishiroError::conflict_on_unique(
                err,
                format!(
                    "relation '{}' between '{}' and '{}' already exists",
                    input.relation_type, input.source_id, input.target_id
                ),
            )
        }
    })?;
    into_record(saved, target_now)
}

pub(crate) async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<RelationRecord, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("relation '{id}' was not found"))?;
    let target = target_state(conn, workspace_id, row.target_id).await?;
    into_record(row, target)
}

/// Updates a relation's status, verification stamp, doubt date, reference snapshot, or demotion to reference.
/// Retiring a relation keeps the record that it existed, which deleting it does not; traversal stops following non-active relations either way.
pub(crate) async fn set_status(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    actor_user_id: Option<Uuid>,
    input: UpdateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    if input.status.is_none()
        && input.verification_method.is_none()
        && input.doubt_after.is_none()
        && input.demotion_reason.is_none()
        && input.refresh_reference != Some(true)
    {
        return Err(YorishiroError::invalid_input(
            "provide at least one relation update",
            "send status, verification_method, doubt_after, demotion_reason, or refresh_reference",
        ));
    }

    let existing_model = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(input.id))
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("relation '{}' was not found", input.id))?;
    let existing_status = parse_status(&existing_model)?;
    let effective_status = input.status.unwrap_or(existing_status);

    if input.demotion_reason.is_some() && effective_status != RelationStatus::Reference {
        return Err(YorishiroError::invalid_input(
            "demotion_reason is only recorded when status is 'reference'",
            "set status to 'reference' with a demotion_reason kind",
        ));
    }
    let existing_reason = parse_demotion_reason(&existing_model)?;
    if effective_status == RelationStatus::Reference
        && input.demotion_reason.is_none()
        && existing_reason.is_none()
    {
        return Err(YorishiroError::invalid_input(
            "demoting a relation to reference requires a demotion_reason kind",
            "provide evidence_unavailable, source_changed, verification_failed, or other",
        ));
    }

    let now: DateTime<FixedOffset> = crate::data::time::now().into();
    let mut active = ActiveModel {
        id: ActiveValue::Unchanged(input.id),
        ..Default::default()
    };
    if let Some(status) = input.status {
        active.status = ActiveValue::Set(status.as_db_str().to_string());
    }
    if let Some(method) = input.verification_method {
        let method = method.trim();
        if method.is_empty() {
            return Err(YorishiroError::invalid_input(
                "verification_method must not be empty",
                "pass how the relation was checked, or omit it to leave the verification stamp unchanged",
            ));
        }
        active.verification_method = ActiveValue::Set(Some(method.to_string()));
        active.verified_by = ActiveValue::Set(actor_user_id);
        active.verified_at = ActiveValue::Set(Some(now));
    }
    if let Some(doubt_after) = input.doubt_after {
        active.doubt_after = ActiveValue::Set(Some(doubt_after));
    }
    if effective_status == RelationStatus::Reference {
        if let Some(reason) = input.demotion_reason {
            active.demotion_reason = ActiveValue::Set(Some(reason.as_db_str().to_string()));
        }
        if existing_status != RelationStatus::Reference || existing_model.demoted_at.is_none() {
            active.demoted_at = ActiveValue::Set(Some(now));
        }
    }
    let refreshed_target = if input.refresh_reference == Some(true) {
        // Entity writes hold this lock, so the snapshot and the basis below describe the same state of the target.
        crate::models::entity_versions::lock_entity(conn, workspace_id, existing_model.target_id)
            .await?;
        let target = entity_entities::get(conn, workspace_id, existing_model.target_id).await?;
        active.reference_version = ActiveValue::Set(Some(target.version));
        active.reference_updated_at = ActiveValue::Set(Some(target.updated_at.into()));
        // Read after the lock: a time from before the wait could predate the state read here.
        active.referenced_at = ActiveValue::Set(Some(crate::data::time::now().into()));
        let state = target_state(conn, workspace_id, existing_model.target_id).await?;
        active.reference_basis = ActiveValue::Set(state.map(|state| state.basis));
        state
    } else {
        None
    };

    let saved = active.update(conn).await.map_err(|err| {
        YorishiroError::not_found_on_missing(err, format!("relation '{}' was not found", input.id))
    })?;
    let target = if input.refresh_reference == Some(true) {
        refreshed_target
    } else {
        target_state(conn, workspace_id, saved.target_id).await?
    };
    into_record(saved, target)
}

pub async fn delete(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    let result = Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        .exec(conn)
        .await
        .internal()?;

    if result.rows_affected == 0 {
        Err(YorishiroError::not_found(format!(
            "relation '{id}' was not found"
        )))
    } else {
        Ok(())
    }
}

pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: ListRelationsQuery,
) -> Result<Vec<RelationRecord>, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListRelations).await?;
    let txn = crate::db::begin_workspace_list(ctx, actor.tenant_id, &workspaces).await?;
    let records = list_workspaces(&txn, &workspaces, actor.tenant_id, query).await?;
    txn.commit().await.internal()?;
    Ok(records)
}

/// The stale relations of the caller's workspaces, with the totals a dashboard needs.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct StaleRelations {
    pub total: i64,
    /// The oldest reference snapshot among them, when there is one.
    pub oldest: Option<DateTime<Utc>>,
    pub by_type: Vec<StaleRelationType>,
    /// Counts relations in the workspaces whose entity versions the caller can read.
    pub by_reason: Vec<StaleRelationReason>,
    /// The same relations grouped by target and snapshot version, the 100 with the most relations first.
    pub changes: Vec<StaleTargetChange>,
    pub items: Vec<StaleRelationItem>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct StaleRelationType {
    pub relation_type: String,
    pub count: i64,
}

/// One stale relation: the snapshot it still holds and the target's current state.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct StaleRelationItem {
    pub relation_id: Uuid,
    pub source_id: Uuid,
    pub target_id: Uuid,
    pub relation_type: String,
    pub reference_version: Option<i32>,
    pub target_version: Option<i32>,
    /// When the snapshot was taken; the target moved after it.
    pub referenced_at: Option<DateTime<Utc>>,
    pub target_updated_at: Option<DateTime<Utc>>,
    /// Absent when the caller cannot read the target's versions.
    pub reason: Option<StaleReason>,
    /// Empty unless `reason` is `data_changed`.
    pub changed_fields: Vec<String>,
    /// The target is under another schema version, whether or not its data also changed.
    pub schema_changed: bool,
}

/// Reads the stale relations of every workspace the caller can list.
pub(crate) async fn stale_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    relation_type: Option<String>,
    page: crate::models::pagination::ListParams,
) -> Result<StaleRelations, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListRelations).await?;
    // Reasons are read from version history, which has its own permission.
    // A caller without it still gets the report, without the reasons.
    let history = match read_workspaces(&ctx.db, actor, Action::GetEntityVersion).await {
        Err(YorishiroError::AccessDenied { .. } | YorishiroError::NotFound { .. }) => Vec::new(),
        workspaces => workspaces?,
    };
    // The report runs several aggregate statements, so they share one snapshot.
    let txn = crate::db::begin_workspace_list_with_isolation(
        ctx,
        actor.tenant_id,
        &workspaces,
        Some(sea_orm::IsolationLevel::RepeatableRead),
    )
    .await?;
    let stale = stale_workspaces(
        &txn,
        &workspaces,
        &history,
        actor.tenant_id,
        relation_type.as_deref(),
        page,
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(stale)
}

#[derive(FromQueryResult)]
struct StaleRelationTypeRow {
    relation_type: String,
    count: i64,
}

async fn stale_workspaces(
    conn: &impl ConnectionTrait,
    workspaces: &[Uuid],
    history: &[Uuid],
    tenant_id: Uuid,
    relation_type: Option<&str>,
    page: crate::models::pagination::ListParams,
) -> Result<StaleRelations, YorishiroError> {
    use crate::models::_entities::entity_entities as target;
    use crate::models::_entities::entity_relations::Column;

    let scoped = || {
        Entity::find()
            .filter(Column::WorkspaceId.is_in(workspaces.iter().copied()))
            .filter(Column::WorkspaceId.in_subquery(
                crate::models::workspace_workspaces::ids_for_tenant(tenant_id),
            ))
            .filter(stale_condition())
            .filter(
                sea_orm::Condition::all()
                    .add_option(relation_type.map(|kind| Column::RelationType.eq(kind))),
            )
    };

    let total = i64::try_from(scoped().count(conn).await.internal()?).internal()?;
    let oldest = scoped()
        .select_only()
        .column(Column::ReferencedAt)
        .filter(Column::ReferencedAt.is_not_null())
        .order_by_asc(Column::ReferencedAt)
        .into_tuple::<Option<DateTime<FixedOffset>>>()
        .one(conn)
        .await
        .internal()?
        .flatten()
        .map(|at| at.with_timezone(&Utc));
    let by_type = scoped()
        .select_only()
        .column(Column::RelationType)
        .column_as(Expr::col(Column::Id).count(), "count")
        .group_by(Column::RelationType)
        .order_by_asc(Column::RelationType)
        .into_model::<StaleRelationTypeRow>()
        .all(conn)
        .await
        .internal()?;
    let breakdown = staleness::breakdown(
        conn,
        scoped().filter(Column::WorkspaceId.is_in(history.iter().copied())),
    )
    .await?;
    let rows = scoped()
        .column_as(
            target_state_column(target::Column::Version),
            "target_version",
        )
        .column_as(
            target_state_column(target::Column::UpdatedAt),
            "target_updated_at",
        )
        .column_as(target_basis_column(), "target_basis")
        .order_by_asc(Column::ReferenceUpdatedAt)
        .order_by_asc(Column::Id)
        .limit(page.limit())
        .offset(page.offset())
        .into_model::<RelationListRow>()
        .all(conn)
        .await
        .internal()?;

    Ok(StaleRelations {
        total,
        oldest,
        by_type: by_type
            .into_iter()
            .map(|row| StaleRelationType {
                relation_type: row.relation_type,
                count: row.count,
            })
            .collect(),
        items: rows
            .into_iter()
            .map(|row| {
                let explanation = row
                    .relation
                    .reference_version
                    .and_then(|version| breakdown.explain(row.relation.target_id, version));
                StaleRelationItem {
                    reason: explanation.map(|explanation| explanation.reason),
                    schema_changed: explanation
                        .is_some_and(|explanation| explanation.schema_changed),
                    changed_fields: explanation
                        .map_or_else(Vec::new, |explanation| explanation.changed_fields.clone()),
                    relation_id: row.relation.id,
                    source_id: row.relation.source_id,
                    target_id: row.relation.target_id,
                    relation_type: row.relation.relation_type,
                    reference_version: row.relation.reference_version,
                    target_version: row.target_version,
                    referenced_at: row.relation.referenced_at.map(|at| at.with_timezone(&Utc)),
                    target_updated_at: row.target_updated_at.map(|at| at.with_timezone(&Utc)),
                }
            })
            .collect(),
        // Last: the items above borrow the breakdown.
        by_reason: breakdown.by_reason,
        changes: breakdown.changes,
    })
}

/// A listed relation with its target's current state, read by the same statement as the stale filter.
#[derive(FromQueryResult)]
struct RelationListRow {
    #[sea_orm(nested)]
    relation: Model,
    target_version: Option<i32>,
    target_updated_at: Option<DateTime<FixedOffset>>,
    target_basis: Option<DateTime<FixedOffset>>,
}

impl RelationListRow {
    fn target(&self) -> Option<TargetState> {
        Some(TargetState {
            version: self.target_version?,
            updated_at: self.target_updated_at?,
            basis: self.target_basis.or(self.target_updated_at)?,
        })
    }
}

/// The target's state for one column, correlated to the relation row being read.
///
/// It is selected rather than fetched afterwards, so the stale filter and the `stale` flag of each returned record read the same snapshot.
fn target_state_column(
    column: crate::models::_entities::entity_entities::Column,
) -> sea_orm::sea_query::SimpleExpr {
    use crate::models::_entities::entity_entities as target;

    target_state_expr(Expr::col((target::Entity, column)))
}

/// The time of the target's last change that counts for staleness: `stale_basis`, or `updated_at` when every change counts.
fn target_basis_column() -> sea_orm::sea_query::SimpleExpr {
    use crate::models::_entities::entity_entities as target;
    use sea_orm::sea_query::Func;

    target_state_expr(
        Func::coalesce([
            Expr::col((target::Entity, target::Column::StaleBasis)),
            Expr::col((target::Entity, target::Column::UpdatedAt)),
        ])
        .into(),
    )
}

fn target_state_expr(value: sea_orm::sea_query::SimpleExpr) -> sea_orm::sea_query::SimpleExpr {
    use crate::models::_entities::entity_entities as target;
    use crate::models::_entities::entity_relations::Column;

    let mut subquery = Query::select();
    subquery
        .expr(value)
        .from(target::Entity)
        .and_where(
            Expr::col((target::Entity, target::Column::Id))
                .eq(Expr::col((Entity, Column::TargetId))),
        )
        .and_where(
            Expr::col((target::Entity, target::Column::WorkspaceId))
                .eq(Expr::col((Entity, Column::WorkspaceId))),
        );
    Expr::from(subquery)
}

/// The relations whose referenced target moved on since the snapshot was taken.
fn stale_condition() -> sea_orm::Condition {
    use crate::models::_entities::entity_entities as target;
    use crate::models::_entities::entity_relations::Column;

    let fresh = Query::select()
        .expr(Expr::val(1))
        .from(target::Entity)
        .and_where(
            Expr::col((target::Entity, target::Column::Id))
                .eq(Expr::col((Entity, Column::TargetId))),
        )
        .and_where(
            Expr::col((target::Entity, target::Column::WorkspaceId))
                .eq(Expr::col((Entity, Column::WorkspaceId))),
        )
        .cond_where(
            sea_orm::Condition::any()
                .add(
                    sea_orm::Condition::all()
                        .add(
                            Expr::col((target::Entity, target::Column::Version))
                                .eq(Expr::col((Entity, Column::ReferenceVersion))),
                        )
                        .add(
                            Expr::col((target::Entity, target::Column::UpdatedAt))
                                .eq(Expr::col((Entity, Column::ReferenceUpdatedAt))),
                        ),
                )
                // A target that changed only in fields marked `x-stale: false` keeps its basis.
                .add(
                    sea_orm::Condition::all()
                        .add(Expr::col((Entity, Column::ReferenceBasis)).is_not_null())
                        .add(Expr::col((Entity, Column::ReferenceBasis)).eq(
                            sea_orm::sea_query::Func::coalesce([
                                Expr::col((target::Entity, target::Column::StaleBasis)),
                                Expr::col((target::Entity, target::Column::UpdatedAt)),
                            ]),
                        )),
                ),
        )
        .to_owned();
    sea_orm::Condition::all()
        .add(Column::ReferenceVersion.is_not_null())
        .add(Column::ReferenceUpdatedAt.is_not_null())
        .add(Expr::exists(fresh).not())
}

/// Which of `ids` are relations whose target moved on since the snapshot.
pub(crate) async fn stale_ids(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    ids: Vec<Uuid>,
) -> Result<std::collections::HashSet<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    let mut stale = std::collections::HashSet::new();
    // A deep recall can name more relations than one statement may bind.
    for chunk in ids.chunks(10_000) {
        stale.extend(
            Entity::find()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .filter(Column::Id.is_in(chunk.iter().copied()))
                .filter(stale_condition())
                .select_only()
                .column(Column::Id)
                .into_tuple::<Uuid>()
                .all(conn)
                .await
                .internal()?,
        );
    }
    Ok(stale)
}

/// Counts stale relations in a session already authorized to list relations.
pub(crate) async fn stale_count(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<u64, YorishiroError> {
    Entity::find()
        .filter(crate::models::_entities::entity_relations::Column::WorkspaceId.eq(workspace_id))
        .filter(stale_condition())
        .count(conn)
        .await
        .internal()
}

async fn list_workspaces(
    conn: &impl ConnectionTrait,
    workspaces: &[Uuid],
    tenant_id: Uuid,
    query: ListRelationsQuery,
) -> Result<Vec<RelationRecord>, YorishiroError> {
    use crate::models::_entities::entity_entities as target;
    use crate::models::_entities::entity_relations::Column;

    let mut select = Entity::find()
        .filter(Column::WorkspaceId.is_in(workspaces.iter().copied()))
        .filter(Column::WorkspaceId.in_subquery(
            crate::models::workspace_workspaces::ids_for_tenant(tenant_id),
        ))
        .column_as(
            target_state_column(target::Column::Version),
            "target_version",
        )
        .column_as(
            target_state_column(target::Column::UpdatedAt),
            "target_updated_at",
        )
        .column_as(target_basis_column(), "target_basis");
    if let Some(source_id) = query.source_id {
        select = select.filter(Column::SourceId.eq(source_id));
    }
    if let Some(target_id) = query.target_id {
        select = select.filter(Column::TargetId.eq(target_id));
    }
    if let Some(relation_type) = query.relation_type {
        select = select.filter(Column::RelationType.eq(relation_type));
    }
    if let Some(status) = query.status {
        select = select.filter(Column::Status.eq(status.as_db_str()));
    }
    if let Some(stale) = query.stale {
        if stale {
            select = select.filter(stale_condition());
        } else {
            select = select.filter(stale_condition().not());
        }
    }

    let rows = select
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .limit(query.page.limit())
        .offset(query.page.offset())
        .into_model::<RelationListRow>()
        .all(conn)
        .await
        .internal()?;
    rows.into_iter()
        .map(|row| {
            let target = row.target();
            into_record(row.relation, target)
        })
        .collect()
}

/// Counts how many relations a workspace holds, for workspace-detail summaries.
pub async fn count(conn: &impl ConnectionTrait, workspace_id: Uuid) -> Result<i64, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

/// A relation together with the entity on the other end of it, relative to the entity `neighbors_batch` was called for.
/// `direction` is `"out"` when the queried entity is the relation's source (the neighbor is the target) and `"in"` when it's the target (the neighbor is the source).
#[derive(Clone, Serialize)]
pub(crate) struct Neighbor {
    pub relation_id: Uuid,
    pub relation_type: String,
    pub direction: String,
    pub properties: Value,
    pub entity: EntityRecord,
}

#[derive(FromQueryResult)]
struct BatchNeighborRow {
    pivot_id: Uuid,
    relation_id: Uuid,
    relation_type: String,
    direction: String,
    properties: Value,
    #[sea_orm(nested(prefix = "entity_"))]
    entity: EntityRecord,
}

impl BatchNeighborRow {
    fn into_neighbor(self) -> Neighbor {
        Neighbor {
            relation_id: self.relation_id,
            relation_type: self.relation_type,
            direction: self.direction,
            properties: self.properties,
            entity: self.entity,
        }
    }
}

/// Batched neighbor lookup: finds up to `limit` neighbors of every id in `pivot_ids` in one round trip instead of one call per id, via `CROSS JOIN LATERAL` so each pivot still gets its own `limit`-bounded result (a plain `WHERE source_id = ANY(...) LIMIT n` would apply `limit` across the whole batch instead of per pivot, which is not the same query).
///
/// Returns a map from pivot id to its neighbors; a pivot with no relations at all is absent from the map rather than present with an empty vec.
/// A duplicate id in `pivot_ids` contributes only once (deduped before querying).
/// `SeaQuery` preserves the per-pivot bound with PostgreSQL LATERAL/unnest and SQLite `row_number()` partitions.
pub(crate) async fn neighbors_batch(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    limit: i64,
) -> Result<std::collections::HashMap<Uuid, Vec<Neighbor>>, YorishiroError> {
    let pivot_ids: Vec<Uuid> = pivot_ids
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if pivot_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    let rows = neighbor_rows(conn, workspace_id, &pivot_ids, limit).await?;

    let mut by_pivot: std::collections::HashMap<Uuid, Vec<Neighbor>> =
        std::collections::HashMap::new();
    for row in rows {
        by_pivot
            .entry(row.pivot_id)
            .or_default()
            .push(row.into_neighbor());
    }

    Ok(by_pivot)
}

fn neighbor_branch(
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    sqlite: bool,
    pivot: crate::models::_entities::entity_relations::Column,
    neighbor: crate::models::_entities::entity_relations::Column,
    direction: &str,
) -> sea_orm::sea_query::SelectStatement {
    use crate::models::_entities::{entity_entities as entity, entity_relations as relation};
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, JoinType, Query};

    let mut select = Query::select();
    select
        .expr_as(Expr::col((Entity, pivot)), "pivot_id")
        .expr_as(Expr::col((Entity, relation::Column::Id)), "relation_id")
        .column((Entity, relation::Column::RelationType))
        .expr_as(Expr::val(direction), "direction")
        .column((Entity, relation::Column::Properties))
        .expr_as(
            Expr::col((Entity, relation::Column::CreatedAt)),
            "relation_created_at",
        );
    for (column, alias) in [
        (entity::Column::Id, "entity_id"),
        (entity::Column::WorkspaceId, "entity_workspace_id"),
        (entity::Column::SchemaId, "entity_schema_id"),
        (entity::Column::SchemaVersion, "entity_schema_version"),
        (entity::Column::EntityType, "entity_entity_type"),
        (entity::Column::Version, "entity_version"),
        (entity::Column::Data, "entity_data"),
        (entity::Column::Provenance, "entity_provenance"),
        (entity::Column::CreatedAt, "entity_created_at"),
        (entity::Column::UpdatedAt, "entity_updated_at"),
        (entity::Column::CreatedBy, "entity_created_by"),
        (entity::Column::UpdatedBy, "entity_updated_by"),
    ] {
        select.expr_as(Expr::col((entity::Entity, column)), alias);
    }
    select
        .from(Entity)
        .join(
            JoinType::InnerJoin,
            entity::Entity,
            Expr::col((entity::Entity, entity::Column::Id))
                .equals((Entity, neighbor))
                .and(
                    Expr::col((entity::Entity, entity::Column::WorkspaceId))
                        .equals((Entity, relation::Column::WorkspaceId)),
                ),
        )
        .and_where(
            Expr::col((Entity, relation::Column::WorkspaceId)).eq(if sqlite {
                sea_orm::Value::from(workspace_id.as_bytes().to_vec())
            } else {
                workspace_id.into()
            }),
        );
    if sqlite {
        select.and_where(
            Expr::col((Entity, pivot)).is_in(pivot_ids.iter().map(|id| id.as_bytes().to_vec())),
        );
    } else {
        select.and_where(Expr::col((Entity, pivot)).equals(Alias::new("pivot")));
    }
    select.and_where(
        Expr::col((Entity, relation::Column::Status)).eq(RelationStatus::Active.as_db_str()),
    );
    select.and_where(Expr::col((entity::Entity, entity::Column::DeletedAt)).is_null());
    select
}

/// Fetches one hop in one query, retaining the per-pivot bound on both backends.
async fn neighbor_rows(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    limit: i64,
) -> Result<Vec<BatchNeighborRow>, YorishiroError> {
    use crate::models::_entities::entity_relations as relation;
    use sea_orm::sea_query::{
        Alias, Expr, ExprTrait, Func, JoinType, Order, Query, UnionType, WindowStatement,
    };
    let sqlite = crate::db::is_sqlite(conn);
    let mut neighbors = neighbor_branch(
        workspace_id,
        pivot_ids,
        sqlite,
        relation::Column::SourceId,
        relation::Column::TargetId,
        "out",
    );
    let mut inbound = neighbor_branch(
        workspace_id,
        pivot_ids,
        sqlite,
        relation::Column::TargetId,
        relation::Column::SourceId,
        "in",
    );
    // The outbound branch already counts self-relations against the pivot limit.
    inbound.and_where(
        Expr::col((Entity, relation::Column::SourceId))
            .ne(Expr::col((Entity, relation::Column::TargetId))),
    );
    neighbors.union(UnionType::All, inbound);
    if !sqlite {
        neighbors
            .order_by(Alias::new("relation_created_at"), Order::Desc)
            .order_by(Alias::new("relation_id"), Order::Desc)
            .limit(limit.cast_unsigned());
        let query = Query::select()
            .column((Alias::new("n"), sea_orm::sea_query::Asterisk))
            .from_function(
                Func::cust(Alias::new("unnest")).arg(Expr::val(pivot_ids.to_vec())),
                Alias::new("pivot"),
            )
            .join_lateral(
                JoinType::InnerJoin,
                neighbors,
                Alias::new("n"),
                Expr::val(true),
            )
            .order_by((Alias::new("n"), Alias::new("pivot_id")), Order::Asc)
            .order_by(
                (Alias::new("n"), Alias::new("relation_created_at")),
                Order::Desc,
            )
            .order_by((Alias::new("n"), Alias::new("relation_id")), Order::Desc)
            .to_owned();
        return BatchNeighborRow::find_by_statement(conn.get_database_backend().build(&query))
            .all(conn)
            .await
            .internal();
    }
    let ranked = Query::select()
        .column((Alias::new("n"), sea_orm::sea_query::Asterisk))
        .expr_window_as(
            Func::cust(Alias::new("row_number")),
            WindowStatement::partition_by(Alias::new("pivot_id"))
                .order_by(Alias::new("relation_created_at"), Order::Desc)
                .order_by(Alias::new("relation_id"), Order::Desc)
                .to_owned(),
            "position",
        )
        .from_subquery(neighbors, Alias::new("n"))
        .to_owned();
    let query = Query::select()
        .column(sea_orm::sea_query::Asterisk)
        .from_subquery(ranked, Alias::new("ranked"))
        .and_where(Expr::col(Alias::new("position")).lte(limit))
        .order_by(Alias::new("pivot_id"), Order::Asc)
        .order_by(Alias::new("relation_created_at"), Order::Desc)
        .order_by(Alias::new("relation_id"), Order::Desc)
        .to_owned();
    // A frontier can exceed SQLite's bind limit; SeaQuery safely renders typed UUID literals.
    BatchNeighborRow::find_by_statement(Statement::from_string(
        conn.get_database_backend(),
        query.to_string(sea_orm::sea_query::SqliteQueryBuilder),
    ))
    .all(conn)
    .await
    .internal()
}

/// Creates a relation in the workspace of its source entity.
pub(crate) async fn create_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    input: CreateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    let target = crate::models::iam::access::WorkspaceTarget::Entity(input.source_id);
    let done = crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        target,
        Some(crate::models::iam::policy::Action::CreateRelation),
        async |session| create(session.txn(), session.workspace_id()?, input).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::CreateRelation,
        &serde_json::json!({"relation_id": done.id, "source_id": done.source_id, "target_id": done.target_id}),
    );
    Ok(done)
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<RelationRecord, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        crate::models::iam::policy::Action::GetRelation,
        async |session| get(session.txn(), session.workspace_id()?, id).await,
    )
    .await
}

pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<(), YorishiroError> {
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        Some(crate::models::iam::policy::Action::DeleteRelation),
        async |session| delete(session.txn(), session.workspace_id()?, id).await,
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::DeleteRelation,
        &serde_json::json!({"relation_id": id}),
    );
    Ok(())
}

pub(crate) async fn set_status_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    input: UpdateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    let id = input.id;
    let done = crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        Some(crate::models::iam::policy::Action::UpdateRelation),
        async |session| {
            set_status(
                session.txn(),
                session.workspace_id()?,
                session.ctx.user_id,
                input,
            )
            .await
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::UpdateRelation,
        &serde_json::json!({"relation_id": id}),
    );
    Ok(done)
}
