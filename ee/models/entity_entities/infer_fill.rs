//! Finding the entities `infer_fill` should consider.

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::entity_entities as content_entities_entity;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use serde_json::Value;
use uuid::Uuid;

/// One entity `infer_fill` should consider: still on some earlier version of `name`, not yet on `active_schema_id`.
pub(crate) struct OutdatedEntity {
    pub(crate) id: Uuid,
    pub(crate) entity_type: String,
    pub(crate) data: Value,
}

/// Every entity in `workspace_id` still on a version of the workspace schema other than `active_schema_id`.
/// The set `infer_fill` walks: an entity already on the active version has nothing the schema says is missing.
///
/// A workspace has one schema, so every entity not on the active version is on an older one.
pub(crate) async fn entities_on_outdated_schema(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    active_schema_id: Uuid,
) -> Result<Vec<OutdatedEntity>, YorishiroError> {
    let rows = content_entities_entity::Entity::find()
        .filter(content_entities_entity::Column::WorkspaceId.eq(workspace_id))
        .filter(content_entities_entity::Column::SchemaId.ne(active_schema_id))
        .all(conn)
        .await
        .internal()?;

    Ok(rows
        .into_iter()
        .map(|row| OutdatedEntity {
            id: row.id,
            entity_type: row.entity_type,
            data: row.data,
        })
        .collect())
}
