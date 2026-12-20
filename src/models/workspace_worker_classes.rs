//! The `workspace_worker_classes` table.
//! Only the overlay reads and writes it, but every generated entity needs its own module so its `ActiveModelBehavior` is implemented in every build.

pub use crate::models::_entities::workspace_worker_classes::{ActiveModel, Entity, Model};

use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::workspace_worker_classes::Column;
use crate::workers::embedding_sync::WorkerClass;

crate::models::stamped::stamped_behavior!(created, updated);

/// The class assigned to a workspace, or `None` when it has none.
pub(crate) async fn assigned(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<WorkerClass>, YorishiroError> {
    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?;
    let Some(row) = row else {
        return Ok(None);
    };
    WorkerClass::from_db_str(&row.worker_class)
        .map(Some)
        .ok_or_else(|| {
            YorishiroError::Internal(
                format!("unknown worker class in database: {}", row.worker_class).into(),
            )
        })
}
