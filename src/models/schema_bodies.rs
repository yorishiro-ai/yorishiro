//! Stable identity for a workspace's schema across versions.

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, QuerySelect, sea_query::Expr};

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::schema_bodies::{ActiveModel, Column, Entity};

impl ActiveModelBehavior for ActiveModel {}

pub(super) async fn workspace_schema_id(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<Uuid>, YorishiroError> {
    Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .into_tuple::<Uuid>()
        .one(conn)
        .await
        .internal()
}

pub(super) async fn set_active_version(
    conn: &impl ConnectionTrait,
    body_id: Uuid,
    version: i32,
) -> Result<(), YorishiroError> {
    Entity::update_many()
        .col_expr(Column::ActiveVersion, Expr::val(version))
        .filter(Column::Id.eq(body_id))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Finds or creates the body under the workspace's schema version lock.
pub(crate) async fn ensure(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Uuid, YorishiroError> {
    if let Some(id) = workspace_schema_id(conn, workspace_id).await? {
        return Ok(id);
    }
    let id = crate::db::new_id();
    ActiveModel {
        id: ActiveValue::Set(id),
        workspace_id: ActiveValue::Set(workspace_id),
        ..Default::default()
    }
    .insert(conn)
    .await
    .internal()?;
    Ok(id)
}
