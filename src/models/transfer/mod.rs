//! The shared JSON Lines format for workspace export and import.

use serde::{Deserialize, Serialize};

use super::entity_entities::EntityRecord;
use super::entity_relations::RelationRecord;
use super::schema_schemas::SchemaRecord;

pub mod export;
pub mod import;
pub(crate) mod verification;

pub(crate) const MAX_JSONL_MIB: usize = 8;
pub(crate) const MAX_JSONL_BYTES: usize = MAX_JSONL_MIB * 1024 * 1024;

/// One schema version line, with the workspace's fixed schema name when the export knows it.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ExportedSchema {
    #[serde(flatten)]
    pub record: SchemaRecord,
    /// The schema body's fixed name. Older exports omit it, so import falls back to a generated name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_body_name: Option<String>,
}

/// One JSONL record, tagged so import can distinguish schemas, entities and relations.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "record", rename_all = "snake_case")]
pub(crate) enum ExportRecord {
    Schema(ExportedSchema),
    Entity(EntityRecord),
    Relation(RelationRecord),
}
