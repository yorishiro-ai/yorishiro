//! Stable identity for a workspace's schema across versions.

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, QuerySelect};

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::schema_bodies::{ActiveModel, Column, Entity, Model};

impl ActiveModelBehavior for ActiveModel {}

pub(super) async fn get(conn: &impl ConnectionTrait, id: Uuid) -> Result<Model, YorishiroError> {
    Entity::find_by_id(id)
        .one(conn)
        .await
        .internal()?
        .or_not_found("schema body was not found")
}

pub(super) async fn get_in_workspace(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<Model, YorishiroError> {
    Entity::find_by_id(id)
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?
        .or_not_found("schema body was not found")
}

pub(crate) async fn workspace_for_actor(
    conn: &impl ConnectionTrait,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let body = get(conn, id).await?;
    crate::models::iam::access::check_workspace_target(conn, actor, body.workspace_id).await
}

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
