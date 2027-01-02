//! JSON Lines import that reads what `export` writes, re-creating schemas, entities and relations in the caller's tenant.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::BufRead;

use sea_orm::ConnectionTrait;
use serde::Serialize;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_entities;
use crate::models::entity_relations::{self, CreateRelationInput};
use crate::models::schema_schemas;

use super::{ExportRecord, ExportedSchema};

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

/// A line-level validation error that names the offending line.
fn invalid_line(line_no: usize, message: &str, hint: &str) -> YorishiroError {
    YorishiroError::invalid_input(format!("line {line_no}: {message}"), hint)
}

/// The source schema body's fixed name, when a restored workspace may take it.
///
/// An existing destination body keeps its name, so a later version never asks to rename it, and a name already used in the tenant is left to the generated one.
async fn imported_body_name<'a>(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    exported: Option<&'a str>,
) -> Result<Option<&'a str>, YorishiroError> {
    let Some(name) = exported else {
        return Ok(None);
    };
    if crate::models::schema_bodies::workspace_schema_id(conn, workspace_id)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    Ok(
        crate::models::schema_bodies::name_is_available(conn, tenant_id, name)
            .await?
            .then_some(name),
    )
}

/// Re-creates one schema version, keeping the source body's fixed name when the workspace can take it.
async fn import_schema(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    line_no: usize,
    schema: ExportedSchema,
    schema_versions: &mut HashMap<(Uuid, i32), (Uuid, i32)>,
) -> Result<(), YorishiroError> {
    let record = schema.record;
    let source = (record.schema_body_id.unwrap_or(record.id), record.version);
    if schema_versions.contains_key(&source) {
        return Err(invalid_line(
            line_no,
            &format!(
                "duplicate source schema ID {} version {}",
                source.0, source.1
            ),
            "each source schema body ID and version may appear only once",
        ));
    }
    let body_name = imported_body_name(
        conn,
        tenant_id,
        workspace_id,
        schema.schema_body_name.as_deref(),
    )
    .await?;
    let (created, _) = schema_schemas::create_schema_with_status(
        conn,
        tenant_id,
        workspace_id,
        record.definition,
        schema_schemas::SchemaOrigin::Inherit,
        record.status,
        body_name,
    )
    .await
    .map_err(|err| annotate_line(line_no, err))?;
    let body_id = created
        .schema_body_id
        .ok_or_else(|| YorishiroError::Internal("imported schema has no body".into()))?;
    schema_versions.insert(source, (body_id, created.version));
    Ok(())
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

    // Blank lines are dropped as they are read, so a body of newlines does not occupy memory; numbers stay the file's.
    let lines = reader
        .lines()
        .zip(1..)
        .filter(|(line, _)| !line.as_ref().is_ok_and(|line| line.trim().is_empty()))
        .map(|(line, line_no)| line.map(|line| (line_no, line)))
        .collect::<Result<Vec<(usize, String)>, _>>()
        .internal()?;
    lock_existing_endpoints(conn, workspace_id, &lines).await?;

    for &(line_no, ref line) in &lines {
        let record: ExportRecord = serde_json::from_str(line.trim()).map_err(|err| {
            YorishiroError::invalid_input(
                format!("line {line_no}: invalid JSONL record: {err}"),
                "each line must be a JSON object of the form \
                       {\"kind\":\"schema\"|\"entity\"|\"relation\",\"record\":{...}}",
            )
        })?;

        match record {
            ExportRecord::Schema(schema) => {
                import_schema(
                    conn,
                    tenant_id,
                    workspace_id,
                    line_no,
                    schema,
                    &mut schema_versions,
                )
                .await?;
                result.schemas += 1;
            }
            ExportRecord::Entity(entity) => {
                let old_id = entity.id;
                reject_duplicate(&entity_id_map, old_id, "entity", line_no)?;

                let source = (entity.schema_id, entity.schema_version);
                let schema = schema_versions.get(&source).copied().unwrap_or(source);
                let created = entity_entities::insert_entity(
                    conn,
                    workspace_id,
                    entity_entities::SchemaVersion::Exact(schema),
                    entity_entities::CreateEntityInput {
                        entity_type: entity.entity_type,
                        data: entity.data,
                        provenance: entity.provenance,
                    },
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

                let stamps = entity_relations::RelationStamps::from(&relation);
                let input = CreateRelationInput {
                    source_id,
                    target_id,
                    relation_type: relation.relation_type,
                    properties: relation.properties,
                };
                entity_relations::create_with_stamps(
                    conn,
                    workspace_id,
                    input,
                    relation.status,
                    Some(stamps),
                )
                .await
                .map_err(|err| annotate_line(line_no, err))?;
                result.relations += 1;
            }
        }
    }

    Ok(result)
}

/// Locks the entities the file's relations point at but does not create, before any schema line takes the schema lock.
///
/// Every writer locks entities first and the schema second; taking them in the other order here would deadlock with one.
/// A line that does not parse is left for the import loop to report.
async fn lock_existing_endpoints(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    lines: &[(usize, String)],
) -> Result<(), YorishiroError> {
    let mut created = HashSet::new();
    let mut ends = BTreeSet::new();
    for (_, line) in lines {
        match serde_json::from_str::<ExportRecord>(line.trim()) {
            Ok(ExportRecord::Entity(entity)) => {
                created.insert(entity.id);
            }
            Ok(ExportRecord::Relation(relation)) => {
                // Only an earlier entity line is what the import loop resolves the id to.
                ends.extend(
                    [relation.source_id, relation.target_id]
                        .into_iter()
                        .filter(|id| !created.contains(id)),
                );
            }
            _ => {}
        }
    }
    for id in ends {
        crate::models::entity_versions::lock_entity(conn, workspace_id, id).await?;
    }
    Ok(())
}

fn reject_duplicate(
    ids: &HashMap<Uuid, Uuid>,
    id: Uuid,
    kind: &str,
    line_no: usize,
) -> Result<(), YorishiroError> {
    if ids.contains_key(&id) {
        return Err(YorishiroError::invalid_input(
            format!("line {line_no}: duplicate source {kind} ID {id}"),
            "each source schema or entity ID may appear only once per record kind",
        ));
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
