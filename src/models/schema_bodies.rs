//! Stable identity for a workspace's schema across versions.

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, QuerySelect};

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::schema_bodies::{ActiveModel, Column, Entity, Model};
use crate::models::iam::names::{name_key, validate_name};

const MAX_SCHEMA_NAME_CHARS: usize = 128;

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

pub(crate) async fn workspace_schema_id(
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

/// Issues the next version number from the body's counter, so a deleted version's number is never reused.
/// Call under the workspace's schema version lock.
pub(crate) async fn issue_version(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    schema_name: Option<&str>,
) -> Result<(Uuid, i32), YorishiroError> {
    use sea_orm::ExprTrait;
    use sea_orm::sea_query::Expr;

    let body_id = ensure(conn, tenant_id, workspace_id, schema_name).await?;
    Entity::update_many()
        .col_expr(
            Column::LastIssuedVersion,
            Expr::col(Column::LastIssuedVersion).add(1),
        )
        .filter(Column::Id.eq(body_id))
        .exec(conn)
        .await
        .internal()?;
    let version = Entity::find_by_id(body_id)
        .select_only()
        .column(Column::LastIssuedVersion)
        .into_tuple::<i32>()
        .one(conn)
        .await
        .internal()?
        .or_not_found("schema body was not found")?;
    Ok((body_id, version))
}

/// Whether an import may reuse a fixed schema name in this tenant.
pub(crate) async fn name_is_available(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    name: &str,
) -> Result<bool, YorishiroError> {
    if validate_name("schema", name, MAX_SCHEMA_NAME_CHARS).is_err() {
        return Ok(false);
    }
    // On PostgreSQL schema_bodies is isolated to the session's workspace, so a tenant-wide check calls the SECURITY DEFINER function, as a function-call `SELECT` built with `sea-query`.
    if conn.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        use sea_orm::sea_query::Expr;
        let lookup = crate::db::select_calls([])
            .expr_as(
                crate::db::call(
                    "schema_body_name_taken",
                    [Expr::val(tenant_id), Expr::val(name_key(name))],
                ),
                "taken",
            )
            .to_owned();
        let row = conn
            .query_one_raw(sea_orm::DatabaseBackend::Postgres.build(&lookup))
            .await
            .internal()?
            .or_not_found("schema name lookup returned no row")?;
        return Ok(!row.try_get::<bool>("", "taken").internal()?);
    }
    Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::NameKey.eq(name_key(name)))
        .one(conn)
        .await
        .map(|row| row.is_none())
        .internal()
}

/// Finds or creates the body under the workspace's schema version lock.
async fn ensure(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    schema_name: Option<&str>,
) -> Result<Uuid, YorishiroError> {
    if let Some(id) = workspace_schema_id(conn, workspace_id).await? {
        if let Some(name) = schema_name
            && get_in_workspace(conn, workspace_id, id).await?.name != name
        {
            return Err(YorishiroError::Conflict {
                message: "the schema name is immutable".into(),
            });
        }
        return Ok(id);
    }
    let id = crate::db::new_id();
    let name = match schema_name {
        Some(name) => {
            validate_name("schema", name, MAX_SCHEMA_NAME_CHARS)?;
            name.to_owned()
        }
        None => format!("schema-{}", id.simple()),
    };
    ActiveModel {
        id: ActiveValue::Set(id),
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        name_key: ActiveValue::Set(name_key(&name)),
        name: ActiveValue::Set(name),
        ..Default::default()
    }
    .insert(conn)
    .await
    .map_err(|error| {
        YorishiroError::conflict_on_unique(error, "a schema with this name already exists")
    })?;
    Ok(id)
}
