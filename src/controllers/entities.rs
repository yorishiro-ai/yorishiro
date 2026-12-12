//! REST routes for entities, plus the migration-job routes (undo, status, reindex and fill-defaults) that operate on them.

use crate::controllers::{Accepted, Created};
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::entities::{
    CreateEntityRequest, EntityVersionPath, FillDefaultsResponse, ListEntitiesParams,
    ReindexResponse, UndoResponse, UpdateEntityRequest,
};
use crate::models::entity_entities::{self, EntityRecord};
use crate::models::entity_versions::{self, EntityVersionRecord};
use crate::workers::reindex;

pub(crate) async fn create_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateEntityRequest>,
) -> Result<Created<EntityRecord>, ApiError> {
    let record = entity_entities::create_for_actor(&ctx, &actor, body.into()).await?;
    Ok(Created(record))
}

async fn get_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<Json<EntityRecord>, ApiError> {
    let record = entity_entities::get_for_actor(&ctx, &actor, entity_id).await?;
    Ok(Json(record))
}

pub(crate) async fn update_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
    Json(body): Json<UpdateEntityRequest>,
) -> Result<Json<EntityRecord>, ApiError> {
    let record = entity_entities::update_for_actor(
        &ctx,
        &actor,
        entity_id,
        body.data,
        body.expected_updated_at,
    )
    .await?;
    Ok(Json(record))
}

pub(crate) async fn delete_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<axum::response::NoContent, ApiError> {
    entity_entities::delete_for_actor(&ctx, &actor, entity_id).await?;
    Ok(axum::response::NoContent)
}

async fn list_entities(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<ListEntitiesParams>,
) -> Result<Json<Vec<EntityRecord>>, ApiError> {
    let query = params.try_into()?;

    let records = entity_entities::list_for_actor(&ctx, &actor, query).await?;
    Ok(Json(records))
}

async fn list_entity_versions(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<Json<Vec<EntityVersionRecord>>, ApiError> {
    Ok(Json(
        entity_versions::list_for_actor(&ctx, &actor, entity_id).await?,
    ))
}

async fn get_entity_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityVersionPath { entity_id, version }): Path<EntityVersionPath>,
) -> Result<Json<EntityVersionRecord>, ApiError> {
    Ok(Json(
        entity_versions::get_for_actor(&ctx, &actor, entity_id, version).await?,
    ))
}

async fn delete_entity_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityVersionPath { entity_id, version }): Path<EntityVersionPath>,
) -> Result<axum::response::NoContent, ApiError> {
    entity_versions::delete_for_actor(&ctx, &actor, entity_id, version).await?;
    Ok(axum::response::NoContent)
}

async fn restore_entity_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityVersionPath { entity_id, version }): Path<EntityVersionPath>,
) -> Result<Json<EntityRecord>, ApiError> {
    Ok(Json(
        entity_versions::restore_for_actor(&ctx, &actor, entity_id, version).await?,
    ))
}

/// Undoing a batch is a migration operation, authorized by its own IAM action rather than an ordinary entity write.
pub(crate) async fn undo_migration_job(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::MigrationJobIdPath { migration_job_id }): Path<
        crate::dtos::common::MigrationJobIdPath<String>,
    >,
) -> Result<Accepted<UndoResponse>, ApiError> {
    let migration_job_id = super::action_resource_id(&migration_job_id, ":undo")?;
    let queued_id = crate::workers::undo::enqueue_for_actor(&ctx, actor, migration_job_id).await?;
    Ok(Accepted(UndoResponse {
        migration_job_id: queued_id,
        snapshot_job_id: migration_job_id,
    }))
}

pub(crate) async fn migration_job_status(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::MigrationJobIdPath { migration_job_id }): Path<
        crate::dtos::common::MigrationJobIdPath,
    >,
) -> Result<Json<crate::dtos::jobs::MigrationJobStatus>, ApiError> {
    Ok(Json(crate::dtos::jobs::MigrationJobStatus {
        migration_job_id,
        status: crate::models::queue_job_lifecycles::migration_job_status_for_actor(
            &ctx,
            actor,
            migration_job_id,
        )
        .await?,
    }))
}

/// Reindex is a migration operation (replacing vectors from an old model with a new one), authorized by its own IAM action.
///
/// A second request for the same workspace while the first runs enqueues another job that waits on the same lock.
///
/// Returns 503 when no queue provider is configured, because `perform_later` would otherwise return a job ID and discard the job.
pub(crate) async fn reindex_workspace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<ReindexResponse>, ApiError> {
    let job_id = reindex::enqueue_requested_for_actor(&ctx, actor).await?;
    Ok(Json(ReindexResponse {
        migration_job_id: job_id,
    }))
}

/// The worker records completed counts in the audit log and uses this ID for undo snapshots.
pub(crate) async fn fill_defaults(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Accepted<FillDefaultsResponse>, ApiError> {
    let job_id = crate::workers::fill_defaults::enqueue_for_actor(&ctx, actor).await?;
    Ok(Accepted(FillDefaultsResponse {
        migration_job_id: job_id,
    }))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/entities")
        .add(
            "/",
            aide::axum::routing::post_with(create_entity, |op| op.id("CreateEntity")),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list_entities, |op| op.id("ListEntities")),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::get_with(get_entity, |op| op.id("GetEntity")),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::put_with(update_entity, |op| op.id("UpdateEntity")),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::delete_with(delete_entity, |op| op.id("DeleteEntity")),
        )
        .add(
            "/{entity_id}/versions",
            aide::axum::routing::get_with(list_entity_versions, |op| op.id("ListEntityVersions")),
        )
        .add(
            "/{entity_id}/versions/{version}",
            aide::axum::routing::get_with(get_entity_version, |op| op.id("GetEntityVersion")),
        )
        .add(
            "/{entity_id}/versions/{version}",
            aide::axum::routing::delete_with(delete_entity_version, |op| {
                op.id("DeleteEntityVersion")
            }),
        )
        .add(
            "/{entity_id}/versions/{version}/restore",
            aide::axum::routing::post_with(restore_entity_version, |op| {
                op.id("RestoreEntityVersion")
            }),
        )
}

pub fn migration_routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/migration-jobs")
        .add(
            "/{migration_job_id}",
            aide::axum::routing::get_with(migration_job_status, |op| op.id("GetMigrationJob")),
        )
        .add_action(
            "/{migration_job_id}",
            ":undo",
            aide::axum::routing::post_with(undo_migration_job, |op| op.id("UndoMigrationJob")),
        )
        .add(
            "/reindex",
            aide::axum::routing::post_with(reindex_workspace, |op| op.id("ReindexWorkspace")),
        )
        .add(
            "/fill-defaults",
            aide::axum::routing::post_with(fill_defaults, |op| op.id("FillEntityDefaults")),
        )
}
