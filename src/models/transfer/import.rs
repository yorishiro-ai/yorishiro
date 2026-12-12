//! JSON Lines import that reads what `export` writes, re-creating schemas, entities and relations in the caller's tenant.

use std::collections::HashMap;
use std::io::BufRead;

use sea_orm::ConnectionTrait;
use serde::Serialize;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_entities;
use crate::models::entity_relations::{self, CreateRelationInput};
use crate::models::schema_schemas;

use super::ExportRecord;

/// Outcome of a successful import: how many records of each kind were inserted.
//
// The caller supplies an RLS-scoped transaction and commits only after all records and embedding jobs succeed.
#[derive(Clone, Default, Serialize, schemars::JsonSchema)]
pub struct ImportResult {
    pub schemas: u64,
    pub entities: u64,
    pub relations: u64,
    #[serde(skip)]
    pub(crate) entity_ids: Vec<Uuid>,
}

/// Imports a JSON Lines document produced by `export::export_jsonl` (or hand-written in the same shape): one `{"kind":"schema"|"entity"|"relation","record":{...}}` object per line.
///
/// Records are re-inserted with freshly generated IDs.
/// Source schema IDs and source entity IDs must each be unique within the document.
/// A schema line preserves its exported status.
/// Entity references resolve by schema body ID and version.
/// A relation line preserves its exported status and remaps `source_id` and `target_id` through the entity lines already processed.
/// A schema or entity line must therefore appear before anything that references it, which is the order `export::export_jsonl` produces.
///
/// `tenant_id` comes from the authenticated request, not the export, because an exported `tenant_id` is only meaningful in its source tenant.
///
/// Every imported entity is attributed to `imported_by`, not the exported `created_by`, which names a user the destination tenant may not have.
pub async fn import_jsonl(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    imported_by: Option<Uuid>,
    reader: impl BufRead,
) -> Result<ImportResult, YorishiroError> {
    import_with_quota(conn, tenant_id, workspace_id, imported_by, reader, None).await
}

pub(crate) async fn import_with_quota(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    imported_by: Option<Uuid>,
    reader: impl BufRead,
    entity_quota: Option<i32>,
) -> Result<ImportResult, YorishiroError> {
    let mut result = ImportResult::default();
    let mut entity_id_map: HashMap<Uuid, Uuid> = HashMap::new();
    let mut schema_versions = HashMap::new();

    for (line_no, line) in reader.lines().enumerate() {
        let line_no = line_no + 1;
        let line = line.internal()?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let record: ExportRecord =
            serde_json::from_str(line).map_err(|err| YorishiroError::ValidationFailed {
                message: format!("line {line_no}: invalid JSONL record: {err}"),
                details: vec![],
                hint: "each line must be a JSON object of the form \
                       {\"kind\":\"schema\"|\"entity\"|\"relation\",\"record\":{...}}"
                    .into(),
            })?;

        match record {
            ExportRecord::Schema(schema) => {
                let source = (schema.schema_body_id.unwrap_or(schema.id), schema.version);
                if schema_versions.contains_key(&source) {
                    return Err(YorishiroError::ValidationFailed {
                        message: format!(
                            "line {line_no}: duplicate source schema ID {} version {}",
                            source.0, source.1
                        ),
                        details: vec![],
                        hint: "each source schema body ID and version may appear only once".into(),
                    });
                }
                let (created, _) = schema_schemas::create_schema_with_status(
                    conn,
                    tenant_id,
                    workspace_id,
                    schema.definition,
                    schema_schemas::SchemaOrigin::Inherit,
                    schema.status,
                    None,
                )
                .await
                .map_err(|err| annotate_line(line_no, err))?;
                let body_id = created.schema_body_id.ok_or_else(|| {
                    YorishiroError::Internal("imported schema has no body".into())
                })?;
                schema_versions.insert(source, (body_id, created.version));
                result.schemas += 1;
            }
            ExportRecord::Entity(entity) => {
                let old_id = entity.id;
                reject_duplicate(&entity_id_map, old_id, "entity", line_no)?;

                let source = (entity.schema_id, entity.schema_version);
                let schema = schema_versions.get(&source).copied().unwrap_or(source);
                let created = entity_entities::create_at_schema_version(
                    conn,
                    workspace_id,
                    schema,
                    entity.entity_type,
                    entity.data,
                    imported_by,
                    entity_quota,
                )
                .await
                .map_err(|err| annotate_line(line_no, err))?;
                entity_id_map.insert(old_id, created.id);
                result.entity_ids.push(created.id);
                result.entities += 1;
            }
            ExportRecord::Relation(relation) => {
                let source_id = entity_id_map
                    .get(&relation.source_id)
                    .copied()
                    .unwrap_or(relation.source_id);
                let target_id = entity_id_map
                    .get(&relation.target_id)
                    .copied()
                    .unwrap_or(relation.target_id);

                let input = CreateRelationInput {
                    source_id,
                    target_id,
                    relation_type: relation.relation_type,
                    properties: relation.properties,
                };
                entity_relations::create_with_status(conn, workspace_id, input, relation.status)
                    .await
                    .map_err(|err| annotate_line(line_no, err))?;
                result.relations += 1;
            }
        }
    }

    Ok(result)
}

fn reject_duplicate(
    ids: &HashMap<Uuid, Uuid>,
    id: Uuid,
    kind: &str,
    line_no: usize,
) -> Result<(), YorishiroError> {
    if ids.contains_key(&id) {
        return Err(YorishiroError::ValidationFailed {
            message: format!("line {line_no}: duplicate source {kind} ID {id}"),
            details: vec![],
            hint: "each source schema or entity ID may appear only once per record kind".into(),
        });
    }
    Ok(())
}

fn annotate_line(line_no: usize, err: YorishiroError) -> YorishiroError {
    match err {
        YorishiroError::ValidationFailed {
            message,
            details,
            hint,
        } => YorishiroError::ValidationFailed {
            message: if details.is_empty() {
                format!("line {line_no}: {message}")
            } else {
                let fields: Vec<&str> =
                    details.iter().map(|detail| detail.field.as_str()).collect();
                format!("line {line_no} (fields {}): {message}", fields.join(", "))
            },
            details,
            hint,
        },
        YorishiroError::NotFound { message } => YorishiroError::NotFound {
            message: format!("line {line_no}: {message}"),
        },
        YorishiroError::Conflict { message } => YorishiroError::Conflict {
            message: format!("line {line_no}: {message}"),
        },
        YorishiroError::RelationTypeMismatch { message } => YorishiroError::RelationTypeMismatch {
            message: format!("line {line_no}: {message}"),
        },
        other => other,
    }
}
