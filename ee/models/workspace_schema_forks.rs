//! Workspace-owned schema fork metadata and immutable fork heads.

use crate::error::OptionExt;
use chrono::{DateTime, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{Alias, Asterisk, Expr, Func, Query};
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, ExprTrait, FromQueryResult,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::schema_schemas;
use crate::models::schema_schemas::metaschema::{MetaSchemaDefinition, validate_definition};

use crate::models::_entities::schema_schemas::Column as SchemaColumn;
use crate::models::_entities::workspace_schema_fork_heads as fork_heads;
pub use crate::models::_entities::workspace_schema_forks::{ActiveModel, Column, Entity, Model};

pub(crate) async fn workspace_for_actor(
    db: &impl ConnectionTrait,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<Uuid, YorishiroError> {
    if let Some(workspace_id) = actor.workspace_id {
        return Ok(workspace_id);
    }
    let fork = Entity::find_by_id(id)
        .one(db)
        .await
        .internal()?
        .or_not_found("schema fork was not found")?;
    crate::models::iam::access::check_workspace_target(db, actor, fork.workspace_id).await
}

/// The target of an operation on one fork.
/// With an inferred workspace the session only knows the caller may read the workspace, so fork access is decided here: a caller who may neither read the fork nor perform `action` gets the answer a missing fork gets, and one who may only read it is refused.
async fn target_for_actor(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    fork_id: Uuid,
    action: crate::models::iam::policy::Action,
) -> Result<crate::models::iam::access::WorkspaceTarget, YorishiroError> {
    use crate::models::iam::access::{
        WorkspaceTarget, hide_inferred_resource, permits_iam_action, require_iam_action,
    };
    use crate::models::iam::policy::{Action, Resource};

    let inferred = actor.workspace_id.is_none();
    let workspace_id = workspace_for_actor(db, actor, fork_id)
        .await
        .map_err(|error| hide_inferred_resource(inferred, error))?;
    if inferred {
        let txn = sea_orm::TransactionTrait::begin(db).await.internal()?;
        let resource = Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        };
        if !permits_iam_action(&txn, actor, action, resource).await? {
            if !permits_iam_action(&txn, actor, Action::GetSchemaFork, resource).await? {
                return Err(YorishiroError::not_found("resource was not found"));
            }
            require_iam_action(&txn, actor, action, resource).await?;
        }
    }
    Ok(WorkspaceTarget::Workspace(workspace_id))
}

pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<ForkRecord>, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListSchemaForks).await?;
    let txn = crate::db::begin_workspace_list(ctx, actor.tenant_id, &workspaces).await?;
    let rows = Entity::find()
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.is_in(workspaces))
        .order_by_asc(Column::CreatedAt)
        .order_by_asc(Column::Id)
        .limit(page.limit())
        .offset(page.offset())
        .all(&txn)
        .await
        .internal()?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        records.push(to_record(&txn, row).await?);
    }
    txn.commit().await.internal()?;
    Ok(records)
}

#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct ForkRecord {
    #[serde(rename = "fork_id")]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub workspace_id: Uuid,
    pub source_workspace_id: Uuid,
    pub source_schema_id: Uuid,
    pub source_schema_version: i32,
    pub source_schema_name: String,
    pub fork_schema_id: Uuid,
    pub fork_schema_version: i32,
    pub customized: bool,
    pub upstream_version: Option<i32>,
    #[schemars(with = "serde_json::Value")]
    pub definition: MetaSchemaDefinition,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "CreateForkRequest")]
#[expect(
    clippy::struct_field_names,
    reason = "the request groups the three source selectors"
)]
pub struct CreateInput {
    pub source_workspace_id: Uuid,
    pub source_schema_id: Uuid,
    pub source_schema_version: i32,
}

#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "UpdateForkRequest")]
pub struct UpdateInput {
    #[schemars(with = "Option<serde_json::Value>")]
    pub definition: Option<MetaSchemaDefinition>,
    pub action: Option<String>,
    #[serde(default)]
    pub force: bool,
    pub expected_fork_schema_version: Option<i32>,
    pub expected_source_schema_version: Option<i32>,
}

#[derive(FromQueryResult)]
struct ForkEdge {
    source_workspace_id: Uuid,
}

fn parse_definition(value: Json) -> Result<MetaSchemaDefinition, YorishiroError> {
    serde_json::from_value(value).internal()
}

async fn source_by_version<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    source_workspace_id: Uuid,
    source_schema_id: Uuid,
    version: i32,
) -> Result<Option<schema_schemas::Model>, YorishiroError> {
    // PostgreSQL uses the scoped SECURITY DEFINER function so fork source reads can cross workspace RLS; SQLite is single-tenant.
    if crate::db::is_postgres(conn) {
        let query = Query::select()
            .column(Asterisk)
            .from_function(
                Func::cust(Alias::new("workspace_schema_fork_source_version")).args([
                    Expr::val(tenant_id),
                    Expr::val(source_workspace_id),
                    Expr::val(source_schema_id),
                    Expr::val(version),
                ]),
                Alias::new("source"),
            )
            .to_owned();
        return schema_schemas::Model::find_by_statement(conn.get_database_backend().build(&query))
            .one(conn)
            .await
            .internal();
    }

    schema_schemas::Entity::find()
        .filter(SchemaColumn::SchemaBodyId.eq(source_schema_id))
        .filter(SchemaColumn::Version.eq(version))
        .filter(SchemaColumn::TenantId.eq(tenant_id))
        .filter(SchemaColumn::WorkspaceId.eq(source_workspace_id))
        .one(conn)
        .await
        .internal()
}

/// The source workspace's schema at its latest active version, whatever name that version carries.
async fn latest_source_by_name<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    source_workspace_id: Uuid,
) -> Result<Option<schema_schemas::Model>, YorishiroError> {
    // Keep the PostgreSQL RLS crossing in its scoped database function; the SQLite query has no RLS boundary.
    if crate::db::is_postgres(conn) {
        let query = Query::select()
            .column(Asterisk)
            .from_function(
                Func::cust(Alias::new("workspace_schema_fork_latest_source"))
                    .args([Expr::val(tenant_id), Expr::val(source_workspace_id)]),
                Alias::new("source"),
            )
            .to_owned();
        return schema_schemas::Model::find_by_statement(conn.get_database_backend().build(&query))
            .one(conn)
            .await
            .internal();
    }

    schema_schemas::Entity::find()
        .filter(SchemaColumn::TenantId.eq(tenant_id))
        .filter(SchemaColumn::WorkspaceId.eq(source_workspace_id))
        .filter(SchemaColumn::Status.eq(schema_schemas::SchemaStatus::Active.as_db_str()))
        .order_by_desc(SchemaColumn::Version)
        .one(conn)
        .await
        .internal()
}

async fn fork_edges<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, YorishiroError> {
    // The PostgreSQL function traverses fork edges across workspace RLS; SQLite can read the table directly.
    if crate::db::is_postgres(conn) {
        let query = Query::select()
            .column(Alias::new("source_workspace_id"))
            .from_function(
                Func::cust(Alias::new("workspace_schema_fork_edges"))
                    .args([Expr::val(tenant_id), Expr::val(workspace_id)]),
                Alias::new("edge"),
            )
            .to_owned();
        return ForkEdge::find_by_statement(conn.get_database_backend().build(&query))
            .all(conn)
            .await
            .internal()
            .map(|edges| {
                edges
                    .into_iter()
                    .map(|edge| edge.source_workspace_id)
                    .collect()
            });
    }

    Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::WorkspaceId.eq(workspace_id))
        .all(conn)
        .await
        .internal()
        .map(|rows| {
            rows.into_iter()
                .map(|row| row.source_workspace_id)
                .collect()
        })
}

async fn current_source<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    source_workspace_id: Uuid,
    source_schema_id: Uuid,
    version: i32,
) -> Result<schema_schemas::Model, YorishiroError> {
    let source = source_by_version(
        conn,
        tenant_id,
        source_workspace_id,
        source_schema_id,
        version,
    )
    .await?
    .or_not_found("source schema was not found")?;
    if source.status != schema_schemas::SchemaStatus::Active.as_db_str() {
        return Err(YorishiroError::ValidationFailed {
            message: "the source schema version must be active".into(),
            details: vec![],
            hint: "use the current active schema version".into(),
        });
    }
    Ok(source)
}

async fn latest_source<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    source_workspace_id: Uuid,
) -> Result<schema_schemas::Model, YorishiroError> {
    latest_source_by_name(conn, tenant_id, source_workspace_id)
        .await?
        .or_not_found("source schema was not found")
}

async fn get_fork<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    fork_id: Uuid,
) -> Result<Model, YorishiroError> {
    Entity::find()
        .filter(Column::Id.eq(fork_id))
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("schema fork '{fork_id}' was not found"))
}

async fn insert_fork_head<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    definition: &MetaSchemaDefinition,
) -> Result<schema_schemas::Model, YorishiroError> {
    validate_definition(definition)?;
    let name = definition.name.clone();
    schema_schemas::lock_version(conn, workspace_id).await?;
    let (body_id, version) =
        crate::models::schema_bodies::issue_version(conn, tenant_id, workspace_id, None).await?;
    schema_schemas::ActiveModel {
        id: ActiveValue::Set(if version == 1 {
            body_id
        } else {
            crate::db::new_id()
        }),
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        schema_body_id: ActiveValue::Set(body_id),
        name: ActiveValue::Set(name),
        version: ActiveValue::Set(version),
        definition: ActiveValue::Set(serde_json::to_value(definition).internal()?),
        status: ActiveValue::Set(schema_schemas::SchemaStatus::Archived.as_db_str().into()),
        origin_template_id: ActiveValue::Set(None),
        origin_status: ActiveValue::Set(
            schema_schemas::SchemaOriginStatus::Detached
                .as_db_str()
                .into(),
        ),
        origin_snapshot: ActiveValue::Set(None),
        origin_updated_at: ActiveValue::Set(None),
        ..Default::default()
    }
    .insert(conn)
    .await
    .internal()
}

async fn to_record<C: ConnectionTrait>(conn: &C, row: Model) -> Result<ForkRecord, YorishiroError> {
    let head = schema_schemas::get_exact_version(
        conn,
        row.workspace_id,
        row.fork_schema_body_id,
        row.fork_schema_version,
    )
    .await?;
    let source_active = latest_source_by_name(conn, row.tenant_id, row.source_workspace_id).await?;
    let upstream_version = source_active
        .filter(|source| {
            source.schema_body_id == row.source_schema_body_id
                && source.version > row.source_schema_version
        })
        .map(|source| source.version);
    Ok(ForkRecord {
        id: row.id,
        tenant_id: row.tenant_id,
        workspace_id: row.workspace_id,
        source_workspace_id: row.source_workspace_id,
        source_schema_id: row.source_schema_body_id,
        source_schema_version: row.source_schema_version,
        source_schema_name: row.source_schema_name,
        fork_schema_id: row.fork_schema_body_id,
        fork_schema_version: head.version,
        customized: row.customized,
        upstream_version,
        definition: head.definition,
        created_at: row.created_at.into(),
        updated_at: row.updated_at.into(),
    })
}

pub async fn get<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    fork_id: Uuid,
) -> Result<ForkRecord, YorishiroError> {
    to_record(
        conn,
        get_fork(conn, tenant_id, workspace_id, fork_id).await?,
    )
    .await
}

pub async fn create<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    input: CreateInput,
) -> Result<ForkRecord, YorishiroError> {
    if input.source_workspace_id == workspace_id {
        return Err(YorishiroError::ValidationFailed {
            message: "a workspace cannot fork itself".into(),
            details: vec![],
            hint: "choose a schema from another workspace in the same tenant".into(),
        });
    }
    let target = crate::models::workspace_workspaces::get_workspace(conn, workspace_id).await?;
    if target.tenant_id != tenant_id {
        return Err(YorishiroError::not_found("workspace was not found"));
    }
    // A single transaction-wide lock makes cycle validation atomic even when two requests try to create opposite edges at the same time.
    crate::db::lock_for_update(conn, "schema-fork-cycle")
        .await
        .internal()?;
    let source = current_source(
        conn,
        tenant_id,
        input.source_workspace_id,
        input.source_schema_id,
        input.source_schema_version,
    )
    .await?;
    let mut pending = vec![input.source_workspace_id];
    let mut visited = std::collections::HashSet::new();
    while let Some(source_id) = pending.pop() {
        if !visited.insert(source_id) {
            continue;
        }
        if source_id == workspace_id {
            return Err(YorishiroError::Conflict {
                message: "creating this fork would create a workspace cycle".into(),
            });
        }
        pending.extend(fork_edges(conn, tenant_id, source_id).await?);
    }
    let head = insert_fork_head(
        conn,
        tenant_id,
        workspace_id,
        &parse_definition(source.definition.clone())?,
    )
    .await?;
    let row = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        source_workspace_id: ActiveValue::Set(input.source_workspace_id),
        source_schema_body_id: ActiveValue::Set(source.schema_body_id),
        source_schema_version: ActiveValue::Set(source.version),
        source_schema_name: ActiveValue::Set(source.name),
        fork_schema_body_id: ActiveValue::Set(head.schema_body_id),
        fork_schema_version: ActiveValue::Set(head.version),
        customized: ActiveValue::Set(false),
        ..Default::default()
    };
    let row = row.insert(conn).await.map_err(|err| {
        YorishiroError::conflict_on_unique(
            err,
            "this workspace already has a fork for that source schema",
        )
    })?;
    fork_heads::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        fork_id: ActiveValue::Set(row.id),
        schema_body_id: ActiveValue::Set(row.fork_schema_body_id),
        schema_version: ActiveValue::Set(row.fork_schema_version),
        ..Default::default()
    }
    .insert(conn)
    .await
    .internal()?;
    to_record(conn, row).await
}

pub async fn update<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    fork_id: Uuid,
    input: UpdateInput,
) -> Result<ForkRecord, YorishiroError> {
    if input.definition.is_some() == input.action.is_some() {
        return Err(YorishiroError::ValidationFailed {
            message: "provide exactly one of definition or action=follow".into(),
            details: vec![],
            hint: "local updates use definition; synchronization uses action=follow".into(),
        });
    }
    crate::db::lock_for_update(conn, &format!("schema-fork:{workspace_id}:{fork_id}"))
        .await
        .internal()?;
    let fork = get_fork(conn, tenant_id, workspace_id, fork_id).await?;
    if let Some(expected) = input.expected_fork_schema_version
        && expected != fork.fork_schema_version
    {
        return Err(YorishiroError::Conflict {
            message: "the schema fork changed since it was read".into(),
        });
    }
    let (definition, source_update) = if let Some(definition) = input.definition {
        validate_definition(&definition)?;
        (definition, None)
    } else {
        if input.action.as_deref() != Some("follow") {
            return Err(YorishiroError::ValidationFailed {
                message: "the only supported fork action is follow".into(),
                details: vec![],
                hint: "use action=follow".into(),
            });
        }
        if fork.customized && !input.force {
            return Err(YorishiroError::Conflict {
                message: "following would discard local fork edits; set force=true".into(),
            });
        }
        let source = latest_source(conn, tenant_id, fork.source_workspace_id).await?;
        if source.schema_body_id != fork.source_schema_body_id {
            return Err(YorishiroError::Conflict {
                message: "the source workspace has a different schema body".into(),
            });
        }
        if let Some(expected) = input.expected_source_schema_version
            && expected != source.version
        {
            return Err(YorishiroError::Conflict {
                message: "the source schema changed since it was read".into(),
            });
        }
        (parse_definition(source.definition.clone())?, Some(source))
    };
    let previous_head = (fork.fork_schema_body_id, fork.fork_schema_version);
    let head = insert_fork_head(conn, tenant_id, workspace_id, &definition).await?;
    let head_body_id = head.schema_body_id;
    let mut active: ActiveModel = fork.into();
    active.fork_schema_body_id = ActiveValue::Set(head_body_id);
    active.fork_schema_version = ActiveValue::Set(head.version);
    active.customized = ActiveValue::Set(source_update.is_none());
    active.updated_at = ActiveValue::Set(crate::data::time::now().into());
    if let Some(source) = source_update {
        active.source_schema_version = ActiveValue::Set(source.version);
        active.source_schema_name = ActiveValue::Set(source.name);
    }
    let updated = Entity::update_many()
        .set(active)
        .filter(Column::Id.eq(fork_id))
        .filter(Column::ForkSchemaBodyId.eq(previous_head.0))
        .filter(Column::ForkSchemaVersion.eq(previous_head.1))
        .exec(conn)
        .await
        .internal()?;
    if updated.rows_affected == 0 {
        return Err(YorishiroError::Conflict {
            message: "the schema fork changed since it was read".into(),
        });
    }
    fork_heads::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        workspace_id: ActiveValue::Set(workspace_id),
        fork_id: ActiveValue::Set(fork_id),
        schema_body_id: ActiveValue::Set(head_body_id),
        schema_version: ActiveValue::Set(head.version),
        ..Default::default()
    }
    .insert(conn)
    .await
    .internal()?;
    get(conn, tenant_id, workspace_id, fork_id).await
}

pub async fn delete<C: ConnectionTrait>(
    conn: &C,
    tenant_id: Uuid,
    workspace_id: Uuid,
    fork_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_entities as entities;

    crate::db::lock_for_update(conn, &format!("schema-fork:{workspace_id}:{fork_id}"))
        .await
        .internal()?;
    let fork = get_fork(conn, tenant_id, workspace_id, fork_id).await?;
    let referenced_heads = Query::select()
        .expr(Expr::val(1))
        .from(fork_heads::Entity)
        .and_where(fork_heads::Column::ForkId.eq(fork.id))
        .and_where(fork_heads::Column::TenantId.eq(tenant_id))
        .and_where(fork_heads::Column::WorkspaceId.eq(workspace_id))
        .and_where(
            Expr::col((fork_heads::Entity, fork_heads::Column::SchemaBodyId))
                .equals((entities::Entity, entities::Column::SchemaId)),
        )
        .and_where(
            Expr::col((fork_heads::Entity, fork_heads::Column::SchemaVersion))
                .equals((entities::Entity, entities::Column::SchemaVersion)),
        )
        .to_owned();
    let referenced = entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace_id))
        .filter(Expr::exists(referenced_heads))
        .count(conn)
        .await
        .internal()?
        > 0;
    if referenced {
        return Err(YorishiroError::Conflict {
            message: "the schema fork is referenced by an entity and cannot be detached".into(),
        });
    }
    Entity::delete_by_id(fork_id).exec(conn).await.internal()?;
    Ok(())
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    fork_id: Uuid,
) -> Result<ForkRecord, YorishiroError> {
    let target = target_for_actor(
        &ctx.db,
        &actor,
        fork_id,
        crate::models::iam::policy::Action::GetSchemaFork,
    )
    .await?;
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        target,
        crate::models::iam::policy::Action::GetSchemaFork,
        async |session| {
            get(
                session.txn(),
                session.ctx.tenant_id,
                session.workspace_id()?,
                fork_id,
            )
            .await
        },
    )
    .await
}

pub(crate) async fn create_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    input: CreateInput,
) -> Result<ForkRecord, YorishiroError> {
    // The fork copies the source schema's definition, so the caller needs the permission to read it there too.
    let source_actor = crate::models::access_keys::AuthContext {
        workspace_id: None,
        ..actor.clone()
    };
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        source_actor,
        crate::models::iam::access::WorkspaceTarget::Workspace(input.source_workspace_id),
        Some(crate::models::iam::policy::Action::GetSchema),
        async |_| Ok(()),
    )
    .await?;
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Permission(
            crate::models::iam::policy::Action::CreateSchemaFork,
        ),
        Some(crate::models::iam::policy::Action::CreateSchemaFork),
        async |session| {
            create(
                session.txn(),
                session.ctx.tenant_id,
                session.workspace_id()?,
                input,
            )
            .await
        },
    )
    .await
}

pub(crate) async fn update_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    fork_id: Uuid,
    input: UpdateInput,
) -> Result<ForkRecord, YorishiroError> {
    let target = target_for_actor(
        &ctx.db,
        &actor,
        fork_id,
        crate::models::iam::policy::Action::UpdateSchemaFork,
    )
    .await?;
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        target,
        Some(crate::models::iam::policy::Action::UpdateSchemaFork),
        async |session| {
            update(
                session.txn(),
                session.ctx.tenant_id,
                session.workspace_id()?,
                fork_id,
                input,
            )
            .await
        },
    )
    .await
}

pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    fork_id: Uuid,
) -> Result<(), YorishiroError> {
    let target = target_for_actor(
        &ctx.db,
        &actor,
        fork_id,
        crate::models::iam::policy::Action::DeleteSchemaFork,
    )
    .await?;
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        target,
        Some(crate::models::iam::policy::Action::DeleteSchemaFork),
        async |session| {
            delete(
                session.txn(),
                session.ctx.tenant_id,
                session.workspace_id()?,
                fork_id,
            )
            .await
        },
    )
    .await
}
