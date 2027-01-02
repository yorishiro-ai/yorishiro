//! Schema drift reports and batch migration: dry run, and fill-defaults for entities behind the active schema version.

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, ExprTrait, PaginatorTrait, QueryOrder, QuerySelect};
use serde_json::Value;
use uuid::Uuid;

use super::{DriftField, DryRunByType, Entity, EntityDrift, FillDefaultsReport, MigrationDryRun};
use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::schema_schemas::metaschema;

pub(crate) const FILL_UNDO_TOKENS: &str = "undo_tokens";

/// Reports how `entity_id` stands against the active version of its schema.
pub async fn drift(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<EntityDrift, YorishiroError> {
    let entity = super::operations::get(conn, workspace_id, entity_id).await?;
    let active = crate::models::schema_schemas::get_workspace_schema(conn, workspace_id).await?;

    // The entity's own type definition may be absent from the active version: the type was dropped.
    // Nothing is "missing" in that case; the whole type is, which the version numbers already say.
    let active_fields = active
        .definition
        .entity_types
        .get(&entity.entity_type)
        .map(|def| &def.fields);

    let missing_fields =
        active_fields.map_or_default(|fields| missing_fields_in_value(&entity.data, fields, ""));

    Ok(EntityDrift {
        entity_id: entity.id,
        entity_type: entity.entity_type,
        schema_version: entity.schema_version,
        active_schema_version: active.version,
        missing_fields,
    })
}

/// Counts what a batch migration to the workspace schema's active version would face.
/// Reads only.
///
/// Reads stored data in bounded pages because entities on the same schema version can have different missing values.
pub async fn migration_dry_run(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<MigrationDryRun, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    let active = crate::models::schema_schemas::get_workspace_schema(conn, workspace_id).await?;

    let mut rows = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .order_by_asc(Column::Id)
        .paginate(conn, 200);

    let mut total = 0i64;
    let mut current = 0i64;
    let mut behind_valid = 0i64;
    let mut needs_values = 0i64;
    let mut by_type: std::collections::BTreeMap<String, DryRunByType> =
        std::collections::BTreeMap::new();

    while let Some(page) = rows.fetch_and_next().await.internal()? {
        for row in page {
            total += 1;
            if Some(row.schema_id) == active.schema_body_id && row.schema_version == active.version
            {
                current += 1;
                continue;
            }
            let missing: Vec<String> = active
                .definition
                .entity_types
                .get(&row.entity_type)
                .map_or_default(|definition| {
                    missing_fields_in_value(&row.data, &definition.fields, "")
                })
                .into_iter()
                .filter(|field| field.required)
                .map(|field| field.name)
                .collect();

            let entry = by_type
                .entry(row.entity_type.clone())
                .or_insert_with(|| DryRunByType {
                    entity_type: row.entity_type,
                    behind: 0,
                    needs_values: 0,
                    missing_required: Vec::new(),
                });
            entry.behind += 1;

            if missing.is_empty() {
                behind_valid += 1;
            } else {
                needs_values += 1;
                entry.needs_values += 1;
                for name in missing {
                    if !entry.missing_required.contains(&name) {
                        entry.missing_required.push(name);
                    }
                }
            }
        }
    }

    for entry in by_type.values_mut() {
        entry.missing_required.sort();
    }

    Ok(MigrationDryRun {
        schema_name: active.name.clone(),
        active_version: active.version,
        total_entities: total,
        current,
        behind_but_valid: behind_valid,
        needs_values,
        by_entity_type: by_type.into_values().collect(),
    })
}

/// Lists absent fields inside existing objects, including objects in arrays, as fill-defaults does.
/// A present null or a value of the wrong type is not an absent field.
fn missing_fields_in_value(
    data: &Value,
    fields: &std::collections::BTreeMap<String, metaschema::FieldDef>,
    parent: &str,
) -> Vec<DriftField> {
    let Some(object) = data.as_object() else {
        return Vec::new();
    };
    let mut missing = Vec::new();
    for (name, definition) in fields {
        let pointer = format!("{parent}/{}", name.replace('~', "~0").replace('/', "~1"));
        match object.get(name) {
            None => missing.push(DriftField {
                name: if parent.is_empty() {
                    name.clone()
                } else {
                    pointer
                },
                r#type: definition.r#type,
                required: definition.is_required_in(object),
            }),
            Some(value) => {
                if let Some(properties) = &definition.properties {
                    missing.extend(missing_fields_in_value(value, properties, &pointer));
                }
                if let Some(items) = value.as_array()
                    && let Some(properties) = definition
                        .items
                        .as_ref()
                        .and_then(|items| items.properties.as_ref())
                {
                    for (index, item) in items.iter().enumerate() {
                        missing.extend(missing_fields_in_value(
                            item,
                            properties,
                            &format!("{pointer}/{index}"),
                        ));
                    }
                }
            }
        }
    }
    missing
}

/// Fills absent required fields in entities behind the active schema version and brings every entity the active version accepts to that version, so its data and the reference it claims stay in step. An entity that already holds the required values is migrated too: otherwise a schema change such as a new relation type could never apply to it. Snapshots each first so `undo_job` can reverse the batch.
///
/// An entity the active version still would not accept, because a type changed or a field it holds was removed, keeps what it has: moving it would leave a row no later write could save. Those are counted as skipped.
///
/// `updated_by` is the acting user's ID, or `None` for an unattributed access key.
pub(crate) async fn fill_defaults(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    job_id: Uuid,
    updated_by: Option<Uuid>,
) -> Result<FillDefaultsReport, YorishiroError> {
    use crate::models::_entities::entity_entities::Column;

    let active = crate::models::schema_schemas::get_workspace_schema(conn, workspace_id).await?;
    let schema_id = active
        .schema_body_id
        .or_internal("schema body is missing")?;

    let rows = Entity::find()
        .select_only()
        .columns([
            Column::Id,
            Column::EntityType,
            Column::Data,
            Column::EmbeddingSyncToken,
        ])
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .filter(
            Column::SchemaId
                .ne(active.schema_body_id)
                .or(Column::SchemaVersion.ne(active.version)),
        )
        .order_by_asc(Column::Id)
        .into_model::<FillCandidate>()
        .all(conn)
        .await
        .internal()?;

    // A snapshot locks its entity row, so the workspace row is locked first, as embedding publication does.
    // Entity locks come before both, as every entity write takes them, in the ID order a bulk patch uses.
    for record in &rows {
        crate::models::entity_versions::lock_entity(conn, workspace_id, record.id).await?;
    }
    if !rows.is_empty() {
        super::touch_content_revision(conn, workspace_id)
            .await
            .internal()?;
    }

    let mut updated_tokens = std::collections::BTreeMap::new();
    let mut fields_filled = 0i64;
    let mut skipped = 0i64;

    for record in rows {
        let entity_type = &record.entity_type;

        let Some(active_entity) = active.definition.entity_types.get(entity_type.as_str()) else {
            // The active version dropped this entity type.
            skipped += 1;
            continue;
        };

        let mut data = record.data;
        let filled = fill_fields_in_value(&mut data, &active_entity.fields);

        if let Err(error) = super::snapshots::snapshot(conn, workspace_id, record.id, job_id).await
        {
            if matches!(error, YorishiroError::NotFound { .. }) {
                skipped += 1;
                continue;
            }
            return Err(error);
        }

        let write = super::operations::write_at_schema_version(
            conn,
            workspace_id,
            super::WriteAtSchemaVersionInput {
                entity_id: record.id,
                schema_id,
                schema_version: active.version,
                data,
                updated_by: ActiveValue::Set(updated_by),
                expected_token: record.embedding_sync_token,
            },
        )
        .await;
        match write {
            Ok(Some(updated)) => {
                updated_tokens.insert(record.id, updated.embedding_sync_token);
                fields_filled += filled;
            }
            Ok(None) | Err(YorishiroError::ValidationFailed { .. }) => {
                super::snapshots::delete_snapshot(conn, workspace_id, record.id, job_id).await?;
                skipped += 1;
            }
            Err(error) => return Err(error),
        }
    }

    Ok(FillDefaultsReport {
        schema_name: active.name.clone(),
        job_id,
        entities_updated: i64::try_from(updated_tokens.len()).internal()?,
        entities_skipped: skipped,
        fields_filled,
        updated_tokens,
    })
}

#[derive(sea_orm::FromQueryResult)]
struct FillCandidate {
    id: Uuid,
    entity_type: String,
    data: Value,
    embedding_sync_token: String,
}

/// Recursively fill missing required fields in a JSON value.
fn fill_fields_in_value(
    data: &mut Value,
    fields: &std::collections::BTreeMap<String, metaschema::FieldDef>,
) -> i64 {
    let mut count = 0i64;

    let Some(obj) = data.as_object_mut() else {
        return count;
    };

    // A filled field can trigger another condition in the same object.
    loop {
        let before = count;
        for (name, field) in fields {
            if !obj.contains_key(name) && field.is_required_in(obj) {
                let value = field
                    .default
                    .clone()
                    .unwrap_or_else(|| empty_value_for_type(field.r#type));
                obj.insert(name.clone(), value);
                count += 1;
            }
        }
        if count == before {
            break;
        }
    }

    for (name, prop_def) in fields {
        if let Some(child) = obj.get_mut(name) {
            if let Some(properties) = &prop_def.properties {
                count += fill_fields_in_value(child, properties);
            }
            if let Some(items) = child.as_array_mut()
                && let Some(properties) = prop_def
                    .items
                    .as_ref()
                    .and_then(|items| items.properties.as_ref())
            {
                for item in items {
                    count += fill_fields_in_value(item, properties);
                }
            }
        }
    }

    count
}

fn empty_value_for_type(type_name: metaschema::FieldTypeName) -> Value {
    match type_name {
        metaschema::FieldTypeName::Boolean => Value::Bool(false),
        metaschema::FieldTypeName::Integer | metaschema::FieldTypeName::Number => {
            Value::Number(serde_json::Number::from(0))
        }
        metaschema::FieldTypeName::String => Value::String(String::new()),
        metaschema::FieldTypeName::Object => Value::Object(serde_json::Map::new()),
        metaschema::FieldTypeName::Array => Value::Array(vec![]),
    }
}

/// Opens the caller's read session and reports an entity's drift from the active schema.
pub(crate) async fn drift_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<EntityDrift, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Entity(id),
        crate::models::iam::policy::Action::GetEntityDrift,
        async |session| drift(session.txn(), session.workspace_id()?, id).await,
    )
    .await
}

/// Opens the caller's read session and counts what migrating a schema's entities would face.
pub(crate) async fn migration_dry_run_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
) -> Result<MigrationDryRun, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Permission(
            crate::models::iam::policy::Action::PreviewMigration,
        ),
        crate::models::iam::policy::Action::PreviewMigration,
        async |session| migration_dry_run(session.txn(), session.workspace_id()?).await,
    )
    .await
}
