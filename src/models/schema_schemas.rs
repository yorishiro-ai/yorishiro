//! Schema model: versioned schemas per workspace, with the version lock, archiving and deleting of versions.

use std::collections::BTreeMap;

use crate::error::OptionExt;
use chrono::{DateTime, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{Alias, Expr, Func, Query};
use sea_orm::{ActiveValue, ExprTrait, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::dtos::schemas::CreateSchemaSource;
use crate::error::{ResultExt, YorishiroError};
pub use crate::models::_entities::schema_schemas::{ActiveModel, Entity, Model};
use crate::models::db_enum::db_enum;

pub mod metaschema;

use metaschema::{MetaSchemaDefinition, VersioningDiff, validate_definition};

crate::models::stamped::stamped_behavior!(id, created, updated_optional);

db_enum! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum SchemaStatus {
        Active = "active",
        Archived = "archived",
    }
}

db_enum! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum SchemaOriginStatus {
        Linked = "linked",
        Detached = "detached",
    }
}

/// Serializes every producer of a schema version for one workspace: a workspace has one schema, so one lock covers its versions.
///
/// Fork heads use this same lock as ordinary schema creation, so both paths observe one version sequence even when they run concurrently.
/// The template deletion lock is shared first, so that nothing waits for a deletion while holding a workspace's version lock.
pub async fn lock_version(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    crate::db::lock_for_share(conn, crate::models::template_templates::DELETION_LOCK)
        .await
        .internal()?;
    crate::db::lock_for_update(conn, &format!("{workspace_id}:schema"))
        .await
        .internal()
}

/// Retires one version without deleting entity, migration or fork history.
pub(crate) async fn archive(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_id: Uuid,
) -> Result<SchemaRecord, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    lock_version(conn, workspace_id).await?;
    Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(SchemaStatus::Archived.as_db_str()),
        )
        .col_expr(Column::UpdatedAt, Expr::value(crate::data::time::now()))
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(schema_id))
        .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
        .exec(conn)
        .await
        .internal()?;
    get_by_id(conn, workspace_id, schema_id).await
}

/// Deletes one archived schema version that nothing references.
///
/// # Errors
/// Returns an error when the version is still active, when entities, snapshots, forks or workspaces still point at it, or when persistence fails.
pub(crate) async fn delete(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_id: Uuid,
) -> Result<(), YorishiroError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    lock_version(conn, workspace_id).await?;
    // The row lock also fences reference writers that rely on the foreign key rather than the version lock.
    let row = Entity::find_by_id(schema_id)
        .filter(crate::models::_entities::schema_schemas::Column::WorkspaceId.eq(workspace_id))
        .lock_exclusive()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("schema '{schema_id}' was not found"))?;
    let schema = SchemaRecord::try_from(row)?;
    if schema.status != SchemaStatus::Archived {
        return Err(YorishiroError::Conflict {
            message: format!(
                "schema '{}' version {} is still active; archive it before deleting",
                schema.name, schema.version
            ),
        });
    }
    // References are retained history, so deletion refuses and names them instead of cascading.
    let blockers = deletion_blockers(conn, &schema).await?;
    if !blockers.is_empty() {
        return Err(YorishiroError::Conflict {
            message: format!(
                "schema '{}' version {} is still referenced by: {}",
                schema.name,
                schema.version,
                blockers.join(", ")
            ),
        });
    }
    require_kept_omissions_around(conn, &schema).await?;
    Entity::delete_by_id(schema_id)
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Refuses removing the version that separates two declarations of one field, because an import replays the remaining versions in order.
async fn require_kept_omissions_around(
    conn: &impl ConnectionTrait,
    schema: &SchemaRecord,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let body = || Entity::find().filter(Column::SchemaBodyId.eq(schema.schema_body_id));
    let before = body()
        .filter(Column::Version.lt(schema.version))
        .order_by_desc(Column::Version)
        .one(conn)
        .await
        .internal()?;
    let after = body()
        .filter(Column::Version.gt(schema.version))
        .order_by_asc(Column::Version)
        .one(conn)
        .await
        .internal()?;
    let Some((before, after)) = before.zip(after) else {
        return Ok(());
    };
    let redeclared = metaschema::redeclared_omissions(
        &SchemaRecord::try_from(before)?.definition,
        &SchemaRecord::try_from(after)?.definition,
    );
    if redeclared.is_empty() {
        return Ok(());
    }
    Err(YorishiroError::Conflict {
        message: format!(
            "schema '{}' version {} separates two x-omitted-means declarations of: {}",
            schema.name,
            schema.version,
            redeclared.join(", ")
        ),
    })
}

async fn deletion_blockers(
    conn: &impl ConnectionTrait,
    schema: &SchemaRecord,
) -> Result<Vec<&'static str>, YorishiroError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let schema_id = schema.id;

    let mut blockers: Vec<&str> = Vec::new();
    if crate::models::_entities::entity_entities::Entity::find()
        .filter(
            crate::models::_entities::entity_entities::Column::SchemaId.eq(schema.schema_body_id),
        )
        .filter(crate::models::_entities::entity_entities::Column::SchemaVersion.eq(schema.version))
        .exists(conn)
        .await
        .internal()?
    {
        blockers.push("entities");
    }
    if crate::models::_entities::entity_versions::Entity::find()
        .filter(
            crate::models::_entities::entity_versions::Column::SchemaId.eq(schema.schema_body_id),
        )
        .filter(crate::models::_entities::entity_versions::Column::SchemaVersion.eq(schema.version))
        .exists(conn)
        .await
        .internal()?
    {
        blockers.push("entity versions");
    }
    if crate::models::_entities::entity_snapshots::Entity::find()
        .filter(
            crate::models::_entities::entity_snapshots::Column::SchemaId.eq(schema.schema_body_id),
        )
        .filter(
            crate::models::_entities::entity_snapshots::Column::SchemaVersion.eq(schema.version),
        )
        .exists(conn)
        .await
        .internal()?
    {
        blockers.push("entity snapshots");
    }
    let (forks, fork_heads) = if crate::db::is_postgres(conn) {
        // Incoming forks can live outside the selected workspace, so a scoped query misses them.
        let counts = Query::select()
            .columns([Alias::new("forks"), Alias::new("fork_heads")])
            .from_function(
                Func::cust(Alias::new("schema_fork_reference_counts")).arg(Expr::val(schema_id)),
                Alias::new("counts"),
            )
            .to_owned();
        let row = conn
            .query_one_raw(conn.get_database_backend().build(&counts))
            .await
            .internal()?
            .ok_or_else(|| {
                YorishiroError::not_found(format!("schema '{schema_id}' was not found"))
            })?;
        (
            row.try_get::<i64>("", "forks").internal()? > 0,
            row.try_get::<i64>("", "fork_heads").internal()? > 0,
        )
    } else {
        use crate::models::_entities::{workspace_schema_fork_heads, workspace_schema_forks};

        let forks = workspace_schema_forks::Entity::find()
            .filter(
                workspace_schema_forks::Column::SourceSchemaBodyId
                    .eq(schema.schema_body_id)
                    .and(workspace_schema_forks::Column::SourceSchemaVersion.eq(schema.version))
                    .or(workspace_schema_forks::Column::ForkSchemaBodyId
                        .eq(schema.schema_body_id)
                        .and(workspace_schema_forks::Column::ForkSchemaVersion.eq(schema.version))),
            )
            .exists(conn)
            .await
            .internal()?;
        let fork_heads = workspace_schema_fork_heads::Entity::find()
            .filter(workspace_schema_fork_heads::Column::SchemaBodyId.eq(schema.schema_body_id))
            .filter(workspace_schema_fork_heads::Column::SchemaVersion.eq(schema.version))
            .exists(conn)
            .await
            .internal()?;
        (forks, fork_heads)
    };
    if forks {
        blockers.push("schema forks");
    }
    if fork_heads {
        blockers.push("schema fork heads");
    }
    Ok(blockers)
}

/// One version of a workspace's schema.
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SchemaRecord {
    #[serde(skip_serializing, rename(deserialize = "schema_id"))]
    #[schemars(skip)]
    pub id: Uuid,
    #[serde(rename(serialize = "schema_id"))]
    #[schemars(rename = "schema_id")]
    pub schema_body_id: Option<Uuid>,
    pub tenant_id: Uuid,
    pub workspace_id: Uuid,
    pub name: String,
    pub version: i32,
    #[schemars(with = "serde_json::Value")]
    pub definition: MetaSchemaDefinition,
    pub status: SchemaStatus,
    pub origin_template_id: Option<Uuid>,
    pub origin_status: SchemaOriginStatus,
    #[schemars(with = "Option<serde_json::Value>")]
    pub origin_snapshot: Option<MetaSchemaDefinition>,
    pub origin_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl TryFrom<Model> for SchemaRecord {
    type Error = YorishiroError;

    fn try_from(row: Model) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            schema_body_id: row.schema_body_id.into(),
            tenant_id: row.tenant_id,
            workspace_id: row.workspace_id,
            name: row.name,
            version: row.version,
            definition: serde_json::from_value(row.definition).internal()?,
            status: SchemaStatus::from_db_str(&row.status).ok_or_else(|| {
                YorishiroError::Internal(format!("unknown schema status: {}", row.status).into())
            })?,
            origin_template_id: row.origin_template_id,
            origin_status: SchemaOriginStatus::from_db_str(&row.origin_status).ok_or_else(
                || {
                    YorishiroError::Internal(
                        format!("unknown schema origin status: {}", row.origin_status).into(),
                    )
                },
            )?,
            origin_snapshot: row
                .origin_snapshot
                .map(serde_json::from_value)
                .transpose()
                .internal()?,
            origin_updated_at: row.origin_updated_at.map(Into::into),
            created_at: row.created_at.into(),
        })
    }
}

/// The workspace's schema: its active version.
/// A workspace has one schema, so no name is needed; not-found means it has none yet.
pub async fn get_workspace_schema(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<SchemaRecord, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
        .order_by_desc(Column::Version)
        .one(conn)
        .await
        .internal()?;

    row.or_not_found("the workspace has no active schema")?
        .try_into()
}

/// Locks the workspace's schema against concurrent versions and returns its active version.
pub async fn get_workspace_schema_locked(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<SchemaRecord, YorishiroError> {
    get_workspace_schema(conn, workspace_id).await?;
    lock_version(conn, workspace_id).await?;
    get_workspace_schema(conn, workspace_id).await
}

/// Counts every schema version a workspace holds, archived ones included.
pub(crate) async fn count_all(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<i64, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

pub(crate) async fn count_active(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<i64, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

pub(crate) async fn get_by_id(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_id: Uuid,
) -> Result<SchemaRecord, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(schema_id))
        .one(conn)
        .await
        .internal()?;

    row.or_not_found(format!("schema '{schema_id}' was not found"))?
        .try_into()
}

pub(crate) async fn get_exact_version(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_body_id: Uuid,
    version: i32,
) -> Result<SchemaRecord, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::SchemaBodyId.eq(schema_body_id))
        .filter(Column::Version.eq(version))
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!(
            "schema '{schema_body_id}' version {version} was not found"
        ))?
        .try_into()
}

/// Every field that any version of the schema body declares for `entity_type`.
pub(crate) async fn declared_fields(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_body_id: Uuid,
    entity_type: &str,
) -> Result<std::collections::HashSet<String>, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let mut fields = std::collections::HashSet::new();
    for row in Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::SchemaBodyId.eq(schema_body_id))
        .all(conn)
        .await
        .internal()?
    {
        let record = SchemaRecord::try_from(row)?;
        if let Some(definition) = record.definition.entity_types.get(entity_type) {
            fields.extend(definition.fields.keys().cloned());
        }
    }
    Ok(fields)
}

/// A schema in a listing.
/// A lightweight summary that omits the `definition` body.
#[derive(Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct SchemaSummary {
    pub schema_id: Uuid,
    pub workspace_id: Uuid,
    pub name: String,
    pub version: i32,
    pub status: SchemaStatus,
    pub created_at: DateTime<Utc>,
}

impl TryFrom<Model> for SchemaSummary {
    type Error = YorishiroError;

    fn try_from(model: Model) -> Result<Self, Self::Error> {
        let status = SchemaStatus::from_db_str(&model.status).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown schema status: {}", model.status).into())
        })?;
        Ok(Self {
            schema_id: model.schema_body_id,
            workspace_id: model.workspace_id,
            name: model.name,
            version: model.version,
            status,
            created_at: model.created_at.into(),
        })
    }
}

/// Lists the schemas of every workspace the caller may list (every version, including archived), ordered by name and version.
pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<SchemaSummary>, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListSchemas).await?;
    let txn = crate::db::begin_workspace_list(ctx, actor.tenant_id, &workspaces).await?;
    let rows = Entity::find()
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.is_in(workspaces))
        .order_by_asc(Column::Name)
        .order_by_asc(Column::Version)
        .order_by_asc(Column::Id)
        .limit(page.limit())
        .offset(page.offset())
        .all(&txn)
        .await
        .internal()?;
    txn.commit().await.internal()?;
    rows.into_iter().map(SchemaSummary::try_from).collect()
}

/// Marks every schema that follows `template_id` as having a pending upstream notification.
/// A merge sets it back to the current time.
pub(crate) async fn notify_upstream_change(
    conn: &impl ConnectionTrait,
    template_id: Uuid,
) -> Result<usize, YorishiroError> {
    use crate::models::_entities::schema_schemas::{Column, Entity};
    use sea_orm::EntityTrait;

    let result = Entity::update_many()
        .col_expr(Column::OriginUpdatedAt, Expr::value(None::<DateTime<Utc>>))
        .filter(Column::OriginTemplateId.eq(template_id))
        .filter(Column::OriginStatus.eq(SchemaOriginStatus::Linked.as_db_str()))
        .exec(conn)
        .await
        .internal()?;

    usize::try_from(result.rows_affected).internal()
}

/// Detaches every linked schema whose origin template matches `origin`.
///
/// Call it before deleting those templates.
/// It runs on a connection that is not scoped to one workspace, because the schemas live in other workspaces and tenants.
pub(crate) async fn detach_origins(
    conn: &impl ConnectionTrait,
    origin: impl sea_orm::sea_query::IntoCondition,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::schema_schemas::{Column, Entity};
    use sea_orm::EntityTrait;

    Entity::update_many()
        .col_expr(
            Column::OriginStatus,
            Expr::value(SchemaOriginStatus::Detached.as_db_str()),
        )
        .col_expr(
            Column::UpdatedAt,
            Expr::value(Some(crate::data::time::now())),
        )
        .filter(origin)
        .filter(Column::OriginStatus.eq(SchemaOriginStatus::Linked.as_db_str()))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

/// Selects how a new schema version gets its template origin.
pub enum SchemaOrigin {
    Inherit,
    FromTemplate {
        id: Uuid,
        snapshot: MetaSchemaDefinition,
    },
}

/// The next version of the workspace's schema body as an unsaved row, archived and following no template.
/// Call under [`lock_version`].
pub(crate) async fn next_version_row(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    definition: &MetaSchemaDefinition,
    schema_name: Option<&str>,
) -> Result<ActiveModel, YorishiroError> {
    let (body_id, version) =
        super::schema_bodies::issue_version(conn, tenant_id, workspace_id, schema_name).await?;
    require_kept_omissions(conn, workspace_id, body_id, definition).await?;
    Ok(ActiveModel {
        id: ActiveValue::Set(if version == 1 {
            body_id
        } else {
            crate::db::new_id()
        }),
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        schema_body_id: ActiveValue::Set(body_id),
        // Each version carries the name from its definition; the body's own name is fixed.
        name: ActiveValue::Set(definition.name.clone()),
        version: ActiveValue::Set(version),
        definition: ActiveValue::Set(serde_json::to_value(definition).internal()?),
        status: ActiveValue::Set(SchemaStatus::Archived.as_db_str().to_string()),
        origin_template_id: ActiveValue::Set(None),
        origin_status: ActiveValue::Set(SchemaOriginStatus::Detached.as_db_str().to_string()),
        origin_snapshot: ActiveValue::Set(None),
        origin_updated_at: ActiveValue::Set(None),
        ..Default::default()
    })
}

/// Refuses a version that changes what omitting a field means, compared with the newest version of the same schema.
/// An import that appends to an existing schema is held to this too, so replayed history never drops a declaration the schema already holds.
async fn require_kept_omissions(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    body_id: Uuid,
    definition: &MetaSchemaDefinition,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let Some(latest) = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::SchemaBodyId.eq(body_id))
        .order_by_desc(Column::Version)
        .one(conn)
        .await
        .internal()?
    else {
        return Ok(());
    };
    let latest = SchemaRecord::try_from(latest)?;
    let redeclared = metaschema::redeclared_omissions(&latest.definition, definition);
    if redeclared.is_empty() {
        return Ok(());
    }
    Err(YorishiroError::invalid_input(
        format!(
            "x-omitted-means cannot change or be removed: {}",
            redeclared.join(", ")
        ),
        "keep the declaration, or give the new meaning to a field with another name",
    ))
}

/// Creates the next version of a schema and archives the previous active one.
///
/// # Errors
/// Returns an error if the definition is invalid, the version number is taken or persistence fails.
pub async fn create_schema(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    definition: MetaSchemaDefinition,
    origin: SchemaOrigin,
) -> Result<(SchemaRecord, VersioningDiff), YorishiroError> {
    create_schema_with_status(
        conn,
        tenant_id,
        workspace_id,
        definition,
        origin,
        SchemaStatus::Active,
        None,
    )
    .await
}

pub(crate) async fn create_schema_with_status(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
    definition: MetaSchemaDefinition,
    origin: SchemaOrigin,
    status: SchemaStatus,
    schema_name: Option<&str>,
) -> Result<(SchemaRecord, VersioningDiff), YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    validate_definition(&definition)?;

    lock_version(conn, workspace_id).await?;

    let previous = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
        .order_by_desc(Column::Version)
        .one(conn)
        .await
        .internal()?
        .map(SchemaRecord::try_from)
        .transpose()?;

    // A later version without an explicit origin inherits its predecessor's origin state, including a pending notification.
    // Creating a local version must not acknowledge an upstream update.
    let (origin_template_id, origin_snapshot, origin_updated_at) = match origin {
        SchemaOrigin::Inherit => previous.as_ref().map_or((None, None, None), |previous| {
            (
                previous.origin_template_id,
                previous.origin_snapshot.clone(),
                previous.origin_updated_at,
            )
        }),
        SchemaOrigin::FromTemplate { id, snapshot } => {
            (Some(id), Some(snapshot), Some(crate::data::time::now()))
        }
    };

    let row = next_version_row(conn, tenant_id, workspace_id, &definition, schema_name).await?;
    let next_version = *row.version.as_ref();
    let diff = previous.as_ref().map_or_else(
        || VersioningDiff {
            is_breaking: false,
            reasons: Vec::new(),
        },
        |previous| metaschema::diff(&previous.definition, &definition),
    );

    if status == SchemaStatus::Active && previous.is_some() {
        // `update_many` skips `before_save`, so `updated_at` is set explicitly.
        Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(SchemaStatus::Archived.as_db_str()),
            )
            .col_expr(Column::UpdatedAt, Expr::value(crate::data::time::now()))
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
            .exec(conn)
            .await
            .internal()?;
    }

    let origin_snapshot_json = origin_snapshot
        .map(|snapshot| serde_json::to_value(&snapshot))
        .transpose()
        .internal()?;
    let origin_status = if origin_template_id.is_some() {
        SchemaOriginStatus::Linked.as_db_str()
    } else {
        SchemaOriginStatus::Detached.as_db_str()
    };

    let active = ActiveModel {
        status: ActiveValue::Set(status.as_db_str().to_string()),
        origin_template_id: ActiveValue::Set(origin_template_id),
        origin_status: ActiveValue::Set(origin_status.to_string()),
        origin_snapshot: ActiveValue::Set(origin_snapshot_json),
        origin_updated_at: ActiveValue::Set(origin_updated_at.map(Into::into)),
        ..row
    };
    let row = active.insert(conn).await.map_err(|err| {
        // The template can be deleted between being read and being recorded as the origin.
        if origin_template_id.is_some()
            && matches!(
                err.sql_err(),
                Some(SqlErr::ForeignKeyConstraintViolation(_))
            )
        {
            return YorishiroError::not_found("template was not found");
        }
        YorishiroError::conflict_on_unique(
            err,
            format!(
                "schema '{}' version {next_version} already exists (concurrent create?)",
                definition.name
            ),
        )
    })?;

    crate::models::workspace_workspaces::set_schema_status(
        conn,
        workspace_id,
        crate::models::workspace_workspaces::WorkspaceStatus::Active,
    )
    .await?;

    Ok((row.try_into()?, diff))
}

/// Archives a schema version.
pub(crate) async fn archive_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    version: i32,
) -> Result<SchemaRecord, YorishiroError> {
    let done = crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::SchemaBody(schema_id),
        Some(crate::models::iam::policy::Action::ArchiveSchema),
        async |session| {
            let workspace_id = session.workspace_id()?;
            let id = get_exact_version(session.txn(), workspace_id, schema_id, version)
                .await?
                .id;
            archive(session.txn(), workspace_id, id).await
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::ArchiveSchema,
        &serde_json::json!({"schema_id": schema_id, "version": version}),
    );
    Ok(done)
}

/// Deletes an unreferenced schema body, or one unreferenced archived version.
/// A body with more than one version is deleted only with `all_versions`.
pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    version: Option<i32>,
    all_versions: bool,
) -> Result<(), YorishiroError> {
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::SchemaBody(schema_id),
        Some(crate::models::iam::policy::Action::DeleteSchema),
        async |session| {
            let workspace_id = session.workspace_id()?;
            match version {
                Some(version) => {
                    let id = get_exact_version(session.txn(), workspace_id, schema_id, version)
                        .await?
                        .id;
                    delete(session.txn(), workspace_id, id).await
                }
                None => delete_body(session.txn(), workspace_id, schema_id, all_versions).await,
            }
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::DeleteSchema,
        &serde_json::json!({"schema_id": schema_id, "version": version}),
    );
    Ok(())
}

async fn delete_body(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    schema_id: Uuid,
    all_versions: bool,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::{schema_bodies, schema_schemas::Column};
    use crate::models::workspace_workspaces::{WorkspaceStatus, set_schema_status};

    lock_version(conn, workspace_id).await?;
    super::schema_bodies::get_in_workspace(conn, workspace_id, schema_id).await?;
    let versions = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::SchemaBodyId.eq(schema_id))
        .order_by_asc(Column::Version)
        .lock_exclusive()
        .all(conn)
        .await
        .internal()?;
    // Deleting every version of a schema is never implied: a body with several versions needs an explicit request.
    if versions.len() > 1 && !all_versions {
        return Err(YorishiroError::Conflict {
            message: format!(
                "schema '{schema_id}' has {} versions; pass all_versions=true to delete the schema and every version, or delete one version with its version number",
                versions.len()
            ),
        });
    }
    for row in versions {
        let version = SchemaRecord::try_from(row)?;
        let blockers = deletion_blockers(conn, &version).await?;
        if !blockers.is_empty() {
            return Err(YorishiroError::Conflict {
                message: format!(
                    "schema '{schema_id}' version {} is still referenced by: {}",
                    version.version,
                    blockers.join(", ")
                ),
            });
        }
    }

    schema_bodies::Entity::delete_by_id(schema_id)
        .filter(schema_bodies::Column::WorkspaceId.eq(workspace_id))
        .exec(conn)
        .await
        .map_err(|error| YorishiroError::conflict_on_fk(error, "the schema is still referenced"))?;
    set_schema_status(conn, workspace_id, WorkspaceStatus::SchemaPending).await
}

/// Creates a schema version from a definition or a template.
pub(crate) async fn create_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    source: CreateSchemaSource,
) -> Result<crate::dtos::schemas::CreateSchemaResponse, YorishiroError> {
    let done = crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Permission(
            crate::models::iam::policy::Action::CreateSchema,
        ),
        Some(crate::models::iam::policy::Action::CreateSchema),
        async |session| {
            let tenant_id = session.ctx.tenant_id;
            let (definition, origin, schema_name) = match source {
                CreateSchemaSource::Definition {
                    definition,
                    schema_name,
                } => (definition, SchemaOrigin::Inherit, schema_name),
                CreateSchemaSource::Template {
                    template_id,
                    schema_name,
                } => {
                    let definition = crate::models::template_templates::get_template(
                        &ctx.db,
                        tenant_id,
                        crate::models::template_templates::shared_templates(ctx),
                        template_id,
                    )
                    .await?
                    .definition;
                    let origin = SchemaOrigin::FromTemplate {
                        id: template_id,
                        snapshot: definition.clone(),
                    };
                    (definition, origin, schema_name)
                }
            };
            let (schema, diff) = create_schema_with_status(
                session.txn(),
                tenant_id,
                session.workspace_id()?,
                definition,
                origin,
                SchemaStatus::Active,
                schema_name.as_deref(),
            )
            .await?;
            Ok(crate::dtos::schemas::CreateSchemaResponse { schema, diff })
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::CreateSchema,
        &serde_json::json!({"schema_id": done.schema.schema_body_id, "version": done.schema.version}),
    );
    Ok(done)
}

/// Reads the workspace's schema.
pub(crate) async fn get_active_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
) -> Result<SchemaRecord, YorishiroError> {
    active_for_action(
        ctx,
        actor,
        crate::models::iam::policy::Action::GetActiveSchema,
    )
    .await
}

async fn active_for_action(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<SchemaRecord, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Permission(action),
        action,
        async |session| get_workspace_schema(session.txn(), session.workspace_id()?).await,
    )
    .await
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SchemaBodyRecord {
    schema_id: Uuid,
    workspace_id: Uuid,
    name: String,
    active_version: Option<i32>,
    resource_tags: serde_json::Value,
}

pub(crate) async fn get_body_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
) -> Result<SchemaBodyRecord, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    WorkspaceSession::read(
        ctx,
        actor,
        WorkspaceTarget::SchemaBody(schema_id),
        Action::GetSchema,
        async |session| {
            let body = super::schema_bodies::get_in_workspace(
                session.txn(),
                session.workspace_id()?,
                schema_id,
            )
            .await?;
            body_record(session.txn(), body).await
        },
    )
    .await
}

async fn body_record(
    conn: &impl ConnectionTrait,
    body: crate::models::_entities::schema_bodies::Model,
) -> Result<SchemaBodyRecord, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;

    let active_version = Entity::find()
        .select_only()
        .column(Column::Version)
        .filter(Column::WorkspaceId.eq(body.workspace_id))
        .filter(Column::SchemaBodyId.eq(body.id))
        .filter(Column::Status.eq(SchemaStatus::Active.as_db_str()))
        .into_tuple::<i32>()
        .one(conn)
        .await
        .internal()?;
    Ok(SchemaBodyRecord {
        schema_id: body.id,
        workspace_id: body.workspace_id,
        name: body.name,
        active_version,
        resource_tags: body.resource_tags,
    })
}

pub(crate) async fn update_body_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    changes: BTreeMap<String, Option<String>>,
) -> Result<SchemaBodyRecord, YorishiroError> {
    use crate::models::_entities::schema_bodies::ActiveModel;
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
    use crate::models::resource_tags::{Keys, apply_changes};

    let done = WorkspaceSession::run(
        ctx,
        actor,
        WorkspaceTarget::SchemaBody(schema_id),
        Some(Action::UpdateSchema),
        async |session| {
            let workspace_id = session.workspace_id()?;
            let conn = session.txn();
            lock_version(conn, workspace_id).await?;
            let body =
                super::schema_bodies::get_in_workspace(conn, workspace_id, schema_id).await?;
            let mut tags = body.resource_tags.clone();
            apply_changes(&mut tags, changes, Keys::Exact)?;
            let body = if tags == body.resource_tags {
                body
            } else {
                let mut active: ActiveModel = body.into();
                active.resource_tags = ActiveValue::Set(tags);
                active.update(conn).await.internal()?
            };
            body_record(conn, body).await
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::UpdateSchema,
        &serde_json::json!({"schema_id": schema_id}),
    );
    Ok(done)
}

pub(crate) async fn get_version_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    version: i32,
) -> Result<SchemaRecord, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    WorkspaceSession::read(
        ctx,
        actor,
        WorkspaceTarget::SchemaBody(schema_id),
        Action::GetSchema,
        async |session| {
            get_exact_version(session.txn(), session.workspace_id()?, schema_id, version).await
        },
    )
    .await
}

pub(crate) async fn list_versions_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_id: Uuid,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<SchemaSummary>, YorishiroError> {
    use crate::models::_entities::schema_schemas::Column;
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    WorkspaceSession::read(
        ctx,
        actor,
        WorkspaceTarget::SchemaBody(schema_id),
        Action::ListSchemas,
        async |session| {
            let workspace_id = session.workspace_id()?;
            super::schema_bodies::get_in_workspace(session.txn(), workspace_id, schema_id).await?;
            let rows = Entity::find()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .filter(Column::SchemaBodyId.eq(schema_id))
                .order_by_asc(Column::Version)
                .limit(page.limit())
                .offset(page.offset())
                .all(session.txn())
                .await
                .internal()?;
            rows.into_iter().map(SchemaSummary::try_from).collect()
        },
    )
    .await
}

/// The JSON Schema one entity type of the active schema validates against.
///
/// # Errors
/// Returns the lookup error, or not-found when the entity type is not in the schema.
pub(crate) async fn entity_type_json_schema_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    entity_type: &str,
) -> Result<serde_json::Value, YorishiroError> {
    let record = active_for_action(
        ctx,
        actor,
        crate::models::iam::policy::Action::GetEntityTypeJsonSchema,
    )
    .await?;
    let definition = record
        .definition
        .entity_types
        .get(entity_type)
        .ok_or_else(|| {
            YorishiroError::not_found(format!(
                "entity_type '{entity_type}' not found in schema '{}'",
                record.name
            ))
        })?;
    Ok(metaschema::entity_type_to_json_schema(definition))
}
