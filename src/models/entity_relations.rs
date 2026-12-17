//! Relation model: records and operations, with each relation type validated against the schema of its source entity.

use crate::error::OptionExt;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, FromQueryResult, QueryOrder, QuerySelect, Statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
pub use crate::models::_entities::entity_relations::{ActiveModel, Entity, Model};
use crate::models::db_enum::db_enum;
use crate::models::entity_entities::{self, EntityRecord};

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RelationStatus {
        Active = "active",
        Deprecated = "deprecated",
        Archived = "archived",
    }
}

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RelationRecord {
    #[serde(rename = "relation_id", alias = "id")]
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub source_id: Uuid,
    pub target_id: Uuid,
    pub relation_type: String,
    pub properties: Value,
    pub status: RelationStatus,
    pub created_at: chrono::DateTime<chrono::FixedOffset>,
}

impl TryFrom<Model> for RelationRecord {
    type Error = YorishiroError;

    fn try_from(model: Model) -> Result<Self, Self::Error> {
        let status = RelationStatus::from_db_str(&model.status).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown relation status: {}", model.status).into())
        })?;
        Ok(Self {
            id: model.id,
            workspace_id: model.workspace_id,
            source_id: model.source_id,
            target_id: model.target_id,
            relation_type: model.relation_type,
            properties: model.properties,
            status,
            created_at: model.created_at,
        })
    }
}

crate::models::stamped::stamped_behavior!(id, created);

pub(crate) async fn workspace_for_actor(
    db: &impl ConnectionTrait,
    actor: &crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let record = Entity::find_by_id(id)
        .one(db)
        .await
        .internal()?
        .or_not_found("relation was not found")?;
    crate::models::iam::access::check_workspace_target(db, actor, record.workspace_id).await
}

pub struct CreateRelationInput {
    pub source_id: Uuid,
    pub target_id: Uuid,
    pub relation_type: String,
    pub properties: Value,
}

pub(crate) struct SetRelationStatusInput {
    pub id: Uuid,
    pub status: RelationStatus,
}

#[derive(Default)]
pub struct ListRelationsQuery {
    pub source_id: Option<Uuid>,
    pub target_id: Option<Uuid>,
    pub relation_type: Option<String>,
    /// Restricts the listing to one state.
    /// `None` lists every state, so a caller that does not pass `status` sees deprecated and archived relations along with every other state.
    pub status: Option<RelationStatus>,
    pub page: crate::models::pagination::ListParams,
}

/// Validates that `relation_type` doesn't conflict with the source/target `entity_types`.
/// The metaschema definition comes from the source entity's stored version, so existing relationships survive changes to the active schema.
async fn validate_relation_type(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    source: &EntityRecord,
    target: &EntityRecord,
    relation_type: &str,
) -> Result<(), YorishiroError> {
    let schema = crate::models::schema_schemas::get_exact_version(
        conn,
        workspace_id,
        source.schema_id,
        source.schema_version,
    )
    .await?;

    let Some(relation_def) = schema.definition.relation_types.get(relation_type) else {
        // Existing relations keep the version they were made under, so a new relation is the
        // place where a stale entity shows up. Say which versions are involved and how to move.
        let active =
            crate::models::schema_schemas::get_workspace_schema(conn, workspace_id).await?;
        let message = if source.schema_version == active.version {
            format!(
                "relation_type '{relation_type}' is not defined in schema '{}' at schema version {}",
                schema.definition.name, source.schema_version
            )
        } else {
            format!(
                "relation_type '{relation_type}' is not defined in schema '{}' at the source \
                 entity's schema version {} (active version is {}); run the fill-defaults \
                 migration (fill_entity_defaults) to bring the entity to the active version",
                schema.definition.name, source.schema_version, active.version
            )
        };
        return Err(YorishiroError::RelationTypeMismatch { message });
    };

    if relation_def.source != source.entity_type || relation_def.target != target.entity_type {
        return Err(YorishiroError::RelationTypeMismatch {
            message: format!(
                "relation_type '{relation_type}' expects source='{}' target='{}', \
                 but got source='{}' target='{}'",
                relation_def.source, relation_def.target, source.entity_type, target.entity_type
            ),
        });
    }

    Ok(())
}

/// Creates a new relation: verifies both the source and target entities exist and that `relation_type` matches the metaschema's source/target constraint, then persists it.
pub async fn create(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: CreateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    create_with_status(conn, workspace_id, input, RelationStatus::Active).await
}

pub(crate) async fn create_with_status(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: CreateRelationInput,
    status: RelationStatus,
) -> Result<RelationRecord, YorishiroError> {
    // Both endpoints are locked before they are read, in id order so two relations between the same
    // pair cannot deadlock. A delete marks an endpoint under the same lock, so it cannot slip in between
    // the existence check and the insert.
    let (first, second) = if input.source_id <= input.target_id {
        (input.source_id, input.target_id)
    } else {
        (input.target_id, input.source_id)
    };
    crate::models::entity_versions::lock_entity(conn, workspace_id, first).await?;
    if second != first {
        crate::models::entity_versions::lock_entity(conn, workspace_id, second).await?;
    }
    let source = entity_entities::get(conn, workspace_id, input.source_id).await?;
    let target = entity_entities::get(conn, workspace_id, input.target_id).await?;
    validate_relation_type(conn, workspace_id, &source, &target, &input.relation_type).await?;

    let properties = if input.properties.is_null() {
        json!({})
    } else {
        input.properties
    };

    let active = ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        source_id: ActiveValue::Set(input.source_id),
        target_id: ActiveValue::Set(input.target_id),
        relation_type: ActiveValue::Set(input.relation_type.clone()),
        properties: ActiveValue::Set(properties),
        status: ActiveValue::Set(status.as_db_str().to_string()),
        ..Default::default()
    };
    active
        .insert(conn)
        .await
        .map_err(|err| {
            if YorishiroError::is_foreign_key_violation(&err) {
                // Another transaction deleted an endpoint between the existence check and the insert.
                YorishiroError::not_found(format!(
                    "source '{}' or target '{}' no longer exists",
                    input.source_id, input.target_id
                ))
            } else {
                YorishiroError::conflict_on_unique(
                    err,
                    format!(
                        "relation '{}' between '{}' and '{}' already exists",
                        input.relation_type, input.source_id, input.target_id
                    ),
                )
            }
        })
        .and_then(TryInto::try_into)
}

pub(crate) async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<RelationRecord, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("relation '{id}' was not found"))
        .and_then(TryInto::try_into)
}

/// Moves a relation to another state.
/// Retiring a relation this way keeps the record that it existed, which deleting it does not; traversal stops following it either way.
pub(crate) async fn set_status(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: SetRelationStatusInput,
) -> Result<RelationRecord, YorishiroError> {
    let existing = get(conn, workspace_id, input.id).await?;

    let active = ActiveModel {
        id: ActiveValue::Unchanged(existing.id),
        status: ActiveValue::Set(input.status.as_db_str().to_string()),
        ..Default::default()
    };
    // A delete between `get` and this update surfaces as `RecordNotUpdated`, which maps to the same 404 as `get`.
    active
        .update(conn)
        .await
        .map_err(|err| {
            YorishiroError::not_found_on_missing(
                err,
                format!("relation '{}' was not found", input.id),
            )
        })
        .and_then(TryInto::try_into)
}

pub async fn delete(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    let result = Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(id))
        .exec(conn)
        .await
        .internal()?;

    if result.rows_affected == 0 {
        Err(YorishiroError::not_found(format!(
            "relation '{id}' was not found"
        )))
    } else {
        Ok(())
    }
}

pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: ListRelationsQuery,
) -> Result<Vec<RelationRecord>, YorishiroError> {
    use crate::models::iam::{access::read_workspaces, policy::Action};
    let workspaces = read_workspaces(&ctx.db, actor, Action::ListRelations).await?;
    let txn = crate::db::begin_workspace_list(ctx, actor.tenant_id, &workspaces).await?;
    let records = list_workspaces(&txn, &workspaces, actor.tenant_id, query).await?;
    txn.commit().await.internal()?;
    Ok(records)
}

async fn list_workspaces(
    conn: &impl ConnectionTrait,
    workspaces: &[Uuid],
    tenant_id: Uuid,
    query: ListRelationsQuery,
) -> Result<Vec<RelationRecord>, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    let mut select = Entity::find()
        .filter(Column::WorkspaceId.is_in(workspaces.iter().copied()))
        .filter(Column::WorkspaceId.in_subquery(
            crate::models::workspace_workspaces::ids_for_tenant(tenant_id),
        ));
    if let Some(source_id) = query.source_id {
        select = select.filter(Column::SourceId.eq(source_id));
    }
    if let Some(target_id) = query.target_id {
        select = select.filter(Column::TargetId.eq(target_id));
    }
    if let Some(relation_type) = query.relation_type {
        select = select.filter(Column::RelationType.eq(relation_type));
    }
    if let Some(status) = query.status {
        select = select.filter(Column::Status.eq(status.as_db_str()));
    }

    select
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .limit(query.page.limit())
        .offset(query.page.offset())
        .all(conn)
        .await
        .internal()
        .and_then(|rows| rows.into_iter().map(TryInto::try_into).collect())
}

/// Counts how many relations a workspace holds, for workspace-detail summaries.
pub async fn count(conn: &impl ConnectionTrait, workspace_id: Uuid) -> Result<i64, YorishiroError> {
    use crate::models::_entities::entity_relations::Column;

    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .count(conn)
        .await
        .internal()
        .and_then(|count| i64::try_from(count).internal())
}

/// A relation together with the entity on the other end of it, relative to the entity `neighbors_batch` was called for.
/// `direction` is `"out"` when the queried entity is the relation's source (the neighbor is the target) and `"in"` when it's the target (the neighbor is the source).
#[derive(Clone, Serialize)]
pub(crate) struct Neighbor {
    pub relation_id: Uuid,
    pub relation_type: String,
    pub direction: String,
    pub properties: Value,
    pub entity: EntityRecord,
}

#[derive(FromQueryResult)]
struct BatchNeighborRow {
    pivot_id: Uuid,
    relation_id: Uuid,
    relation_type: String,
    direction: String,
    properties: Value,
    #[sea_orm(nested(prefix = "entity_"))]
    entity: EntityRecord,
}

impl BatchNeighborRow {
    fn into_neighbor(self) -> Neighbor {
        Neighbor {
            relation_id: self.relation_id,
            relation_type: self.relation_type,
            direction: self.direction,
            properties: self.properties,
            entity: self.entity,
        }
    }
}

/// Batched neighbor lookup: finds up to `limit` neighbors of every id in `pivot_ids` in one round trip instead of one call per id, via `CROSS JOIN LATERAL` so each pivot still gets its own `limit`-bounded result (a plain `WHERE source_id = ANY(...) LIMIT n` would apply `limit` across the whole batch instead of per pivot, which is not the same query).
///
/// Returns a map from pivot id to its neighbors; a pivot with no relations at all is absent from the map rather than present with an empty vec.
/// A duplicate id in `pivot_ids` contributes only once (deduped before querying).
/// `SeaQuery` preserves the per-pivot bound with PostgreSQL LATERAL/unnest and SQLite `row_number()` partitions.
pub(crate) async fn neighbors_batch(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    limit: i64,
) -> Result<std::collections::HashMap<Uuid, Vec<Neighbor>>, YorishiroError> {
    let pivot_ids: Vec<Uuid> = pivot_ids
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if pivot_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    let rows = neighbor_rows(conn, workspace_id, &pivot_ids, limit).await?;

    let mut by_pivot: std::collections::HashMap<Uuid, Vec<Neighbor>> =
        std::collections::HashMap::new();
    for row in rows {
        by_pivot
            .entry(row.pivot_id)
            .or_default()
            .push(row.into_neighbor());
    }

    Ok(by_pivot)
}

fn neighbor_branch(
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    sqlite: bool,
    pivot: crate::models::_entities::entity_relations::Column,
    neighbor: crate::models::_entities::entity_relations::Column,
    direction: &str,
) -> sea_orm::sea_query::SelectStatement {
    use crate::models::_entities::{entity_entities as entity, entity_relations as relation};
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, JoinType, Query};

    let mut select = Query::select();
    select
        .expr_as(Expr::col((Entity, pivot)), "pivot_id")
        .expr_as(Expr::col((Entity, relation::Column::Id)), "relation_id")
        .column((Entity, relation::Column::RelationType))
        .expr_as(Expr::val(direction), "direction")
        .column((Entity, relation::Column::Properties))
        .expr_as(
            Expr::col((Entity, relation::Column::CreatedAt)),
            "relation_created_at",
        );
    for (column, alias) in [
        (entity::Column::Id, "entity_id"),
        (entity::Column::WorkspaceId, "entity_workspace_id"),
        (entity::Column::SchemaId, "entity_schema_id"),
        (entity::Column::SchemaVersion, "entity_schema_version"),
        (entity::Column::EntityType, "entity_entity_type"),
        (entity::Column::Version, "entity_version"),
        (entity::Column::Data, "entity_data"),
        (entity::Column::CreatedAt, "entity_created_at"),
        (entity::Column::UpdatedAt, "entity_updated_at"),
        (entity::Column::CreatedBy, "entity_created_by"),
        (entity::Column::UpdatedBy, "entity_updated_by"),
    ] {
        select.expr_as(Expr::col((entity::Entity, column)), alias);
    }
    select
        .from(Entity)
        .join(
            JoinType::InnerJoin,
            entity::Entity,
            Expr::col((entity::Entity, entity::Column::Id))
                .equals((Entity, neighbor))
                .and(
                    Expr::col((entity::Entity, entity::Column::WorkspaceId))
                        .equals((Entity, relation::Column::WorkspaceId)),
                ),
        )
        .and_where(
            Expr::col((Entity, relation::Column::WorkspaceId)).eq(if sqlite {
                sea_orm::Value::from(workspace_id.as_bytes().to_vec())
            } else {
                workspace_id.into()
            }),
        );
    if sqlite {
        select.and_where(
            Expr::col((Entity, pivot)).is_in(pivot_ids.iter().map(|id| id.as_bytes().to_vec())),
        );
    } else {
        select.and_where(Expr::col((Entity, pivot)).equals(Alias::new("pivot")));
    }
    select.and_where(
        Expr::col((Entity, relation::Column::Status)).eq(RelationStatus::Active.as_db_str()),
    );
    select.and_where(Expr::col((entity::Entity, entity::Column::DeletedAt)).is_null());
    select
}

/// Fetches one hop in one query, retaining the per-pivot bound on both backends.
async fn neighbor_rows(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    pivot_ids: &[Uuid],
    limit: i64,
) -> Result<Vec<BatchNeighborRow>, YorishiroError> {
    use crate::models::_entities::entity_relations as relation;
    use sea_orm::sea_query::{
        Alias, Expr, ExprTrait, Func, JoinType, Order, Query, UnionType, WindowStatement,
    };
    let sqlite = crate::db::is_sqlite(conn);
    let mut neighbors = neighbor_branch(
        workspace_id,
        pivot_ids,
        sqlite,
        relation::Column::SourceId,
        relation::Column::TargetId,
        "out",
    );
    let mut inbound = neighbor_branch(
        workspace_id,
        pivot_ids,
        sqlite,
        relation::Column::TargetId,
        relation::Column::SourceId,
        "in",
    );
    // The outbound branch already counts self-relations against the pivot limit.
    inbound.and_where(
        Expr::col((Entity, relation::Column::SourceId))
            .ne(Expr::col((Entity, relation::Column::TargetId))),
    );
    neighbors.union(UnionType::All, inbound);
    if !sqlite {
        neighbors
            .order_by(Alias::new("relation_created_at"), Order::Desc)
            .limit(limit.cast_unsigned());
        let query = Query::select()
            .column((Alias::new("n"), sea_orm::sea_query::Asterisk))
            .from_function(
                Func::cust(Alias::new("unnest")).arg(Expr::val(pivot_ids.to_vec())),
                Alias::new("pivot"),
            )
            .join_lateral(
                JoinType::InnerJoin,
                neighbors,
                Alias::new("n"),
                Expr::val(true),
            )
            .order_by((Alias::new("n"), Alias::new("pivot_id")), Order::Asc)
            .order_by(
                (Alias::new("n"), Alias::new("relation_created_at")),
                Order::Desc,
            )
            .to_owned();
        return BatchNeighborRow::find_by_statement(conn.get_database_backend().build(&query))
            .all(conn)
            .await
            .internal();
    }
    let ranked = Query::select()
        .column((Alias::new("n"), sea_orm::sea_query::Asterisk))
        .expr_window_as(
            Func::cust(Alias::new("row_number")),
            WindowStatement::partition_by(Alias::new("pivot_id"))
                .order_by(Alias::new("relation_created_at"), Order::Desc)
                .to_owned(),
            "position",
        )
        .from_subquery(neighbors, Alias::new("n"))
        .to_owned();
    let query = Query::select()
        .column(sea_orm::sea_query::Asterisk)
        .from_subquery(ranked, Alias::new("ranked"))
        .and_where(Expr::col(Alias::new("position")).lte(limit))
        .order_by(Alias::new("pivot_id"), Order::Asc)
        .order_by(Alias::new("relation_created_at"), Order::Desc)
        .to_owned();
    // A frontier can exceed SQLite's bind limit; SeaQuery safely renders typed UUID literals.
    BatchNeighborRow::find_by_statement(Statement::from_string(
        conn.get_database_backend(),
        query.to_string(sea_orm::sea_query::SqliteQueryBuilder),
    ))
    .all(conn)
    .await
    .internal()
}

/// Creates a relation in the workspace of its source entity.
pub(crate) async fn create_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    input: CreateRelationInput,
) -> Result<RelationRecord, YorishiroError> {
    let target = crate::models::iam::access::WorkspaceTarget::Workspace(
        entity_entities::workspace_for_actor(&ctx.db, &actor, input.source_id).await?,
    );
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        target,
        Some(crate::models::iam::policy::Action::CreateRelation),
        async |session| create(session.txn(), session.workspace_id()?, input).await,
    )
    .await
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<RelationRecord, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        crate::models::iam::policy::Action::GetRelation,
        async |session| get(session.txn(), session.workspace_id()?, id).await,
    )
    .await
}

pub(crate) async fn delete_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    id: Uuid,
) -> Result<(), YorishiroError> {
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        Some(crate::models::iam::policy::Action::DeleteRelation),
        async |session| delete(session.txn(), session.workspace_id()?, id).await,
    )
    .await
}

pub(crate) async fn set_status_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    input: SetRelationStatusInput,
) -> Result<RelationRecord, YorishiroError> {
    let id = input.id;
    crate::models::iam::session::WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Relation(id),
        Some(crate::models::iam::policy::Action::UpdateRelation),
        async |session| set_status(session.txn(), session.workspace_id()?, input).await,
    )
    .await
}
