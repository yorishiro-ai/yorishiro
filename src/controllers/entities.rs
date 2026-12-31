//! REST routes for entities, plus the migration-job routes (undo, status, reindex and fill-defaults) that operate on them.

use crate::controllers::{Accepted, Created};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::entities::{
    BulkPatchRequest, BulkPatchResponse, CreateEntityRequest, ENTITY_PRECONDITION_DESCRIPTION,
    ENTITY_PROVENANCE_DESCRIPTION, EntityVersionPath, FillDefaultsResponse, ListEntitiesParams,
    MERGE_ENTITY_DATA_DESCRIPTION, PatchEntityParams, REPLACE_ENTITY_DATA_DESCRIPTION,
    RecallParams, ReindexResponse, UndoResponse, UpdateEntityRequest,
};
use crate::models::entity_entities::{
    self, EntityDataUpdate, EntityDrift, EntityRecord, MigrationDryRun,
};
use crate::models::entity_versions::{self, EntityVersionRecord};
use crate::models::recall::{self, RecallContext};
use crate::workers::reindex;

const MERGE_PATCH_MEDIA_TYPE: &str = "application/merge-patch+json";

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
        EntityDataUpdate::Replace(body.data),
        body.provenance,
        body.expected_updated_at,
    )
    .await?;
    Ok(Json(record))
}

async fn patch_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
    Query(params): Query<PatchEntityParams>,
    headers: HeaderMap,
    patch: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Result<Json<EntityRecord>, Response> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if !content_type.is_some_and(|value| value.eq_ignore_ascii_case(MERGE_PATCH_MEDIA_TYPE)) {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [("accept-patch", MERGE_PATCH_MEDIA_TYPE)],
            "Use Content-Type: application/merge-patch+json",
        )
            .into_response());
    }
    let Json(patch) = patch.map_err(IntoResponse::into_response)?;
    entity_entities::update_for_actor(
        &ctx,
        &actor,
        entity_id,
        if params.to_active_schema {
            EntityDataUpdate::MergeIntoActive(patch)
        } else {
            EntityDataUpdate::Merge(patch)
        },
        None,
        params.expected_updated_at,
    )
    .await
    .map(Json)
    .map_err(|error| ApiError::from(error).into_response())
}

async fn preview_delete_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<Json<crate::models::previews::EntityDeletionPreview>, ApiError> {
    Ok(Json(
        crate::models::previews::entity_deletion_for_actor(&ctx, &actor, entity_id).await?,
    ))
}

async fn preview_delete_entity_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityVersionPath { entity_id, version }): Path<EntityVersionPath>,
) -> Result<Json<crate::models::previews::VersionDeletionPreview>, ApiError> {
    Ok(Json(
        crate::models::previews::version_deletion_for_actor(&ctx, &actor, entity_id, version)
            .await?,
    ))
}

async fn preview_undo_migration_job(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::MigrationJobIdPath { migration_job_id }): Path<
        crate::dtos::common::MigrationJobIdPath,
    >,
) -> Result<Json<crate::models::previews::UndoPreview>, ApiError> {
    Ok(Json(
        crate::models::previews::undo_for_actor(&ctx, &actor, migration_job_id).await?,
    ))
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

async fn list_entity_page(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<crate::dtos::entities::ListEntityPageParams>,
) -> Result<Json<entity_entities::EntityPage>, ApiError> {
    let page_size = params.page_size();
    let include_total = params.include_total;
    let query = params.try_into()?;
    Ok(Json(
        entity_entities::page_for_actor(&ctx, &actor, query, page_size, include_total).await?,
    ))
}

async fn get_entities(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<crate::dtos::entities::GetEntitiesRequest>,
) -> Result<Json<crate::dtos::entities::GetEntitiesResponse>, ApiError> {
    Ok(Json(crate::dtos::entities::GetEntitiesResponse {
        results: entity_entities::get_many_for_actor(&ctx, &actor, body.entity_ids, body.omit_data)
            .await?,
    }))
}

async fn get_entity_drift(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<Json<EntityDrift>, ApiError> {
    Ok(Json(
        entity_entities::drift_for_actor(&ctx, actor, entity_id).await?,
    ))
}

async fn recall_entity_context(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
    Query(params): Query<RecallParams>,
) -> Result<Json<RecallContext>, ApiError> {
    Ok(Json(
        recall::recall_context_for_actor(&ctx, actor, entity_id, params.into()).await?,
    ))
}

async fn preview_migration(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<MigrationDryRun>, ApiError> {
    Ok(Json(
        entity_entities::migration_dry_run_for_actor(&ctx, actor).await?,
    ))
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
) -> Result<Accepted<ReindexResponse>, ApiError> {
    let job_id = reindex::enqueue_requested_for_actor(&ctx, actor).await?;
    Ok(Accepted(ReindexResponse {
        migration_job_id: job_id,
    }))
}

async fn list_failed_embeddings(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<crate::dtos::entities::ListFailedEmbeddingsParams>,
) -> Result<Json<crate::models::entity_embeddings::FailedEmbeddingsPage>, ApiError> {
    let to_u64 = |value: Option<i64>| value.map(|value| u64::try_from(value).unwrap_or(0));
    Ok(Json(
        crate::models::entity_embeddings::list_failures_for_actor(
            &ctx,
            &actor,
            to_u64(params.page.limit),
            to_u64(params.page.offset),
        )
        .await?,
    ))
}

async fn retry_failed_embeddings(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<crate::dtos::entities::RetryFailedEmbeddingsRequest>,
) -> Result<Accepted<crate::models::entity_embeddings::RetryFailedEmbeddings>, ApiError> {
    Ok(Accepted(
        crate::models::entity_embeddings::retry_failures_for_actor(
            &ctx,
            &actor,
            body.include_permanent,
        )
        .await?,
    ))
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

async fn bulk_patch_entities(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<BulkPatchRequest>,
) -> Result<Json<BulkPatchResponse>, ApiError> {
    let filter = crate::dtos::common::parse_filter_param(body.filter)?;
    let updated = entity_entities::bulk_patch_for_actor(
        &ctx,
        &actor,
        entity_entities::BulkPatchInput {
            entity_ids: body.entity_ids,
            entity_type: body.entity_type,
            filter,
            patch: body.patch,
        },
    )
    .await?;
    Ok(Json(BulkPatchResponse { updated }))
}

async fn patch_each_entity(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<crate::dtos::entities::PatchEachRequest>,
) -> Result<Json<crate::dtos::entities::PatchEachResponse>, ApiError> {
    let patches = body
        .patches
        .into_iter()
        .map(|item| entity_entities::EntityPatch {
            entity_id: item.entity_id,
            patch: item.patch,
        })
        .collect();
    let results = entity_entities::patch_each_for_actor(&ctx, &actor, patches).await?;
    let updated = results.iter().filter(|outcome| outcome.updated).count();
    Ok(Json(crate::dtos::entities::PatchEachResponse {
        updated,
        failed: results.len() - updated,
        results,
    }))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/entities")
        .add(
            "/",
            aide::axum::routing::post_with(create_entity, |op| {
                super::mcp::document_tool(op.id("CreateEntity"), "create_entity", "Create an entity.")
            }),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list_entities, |op| {
                super::mcp::document_tool(op.id("ListEntities"), "list_entities", "List entities. Sort with order_by (created_at or updated_at) and order (asc or desc); for a total count or a cursor use list_entity_page.")
            }),
        )
        .add(
            "/",
            aide::axum::routing::patch_with(bulk_patch_entities, |op| {
                super::mcp::document_tool(
                    op.id("BulkPatchEntities"),
                    "bulk_patch_entities",
                    "Apply one JSON Merge Patch to every selected record (entity_ids, entity_type and/or a JSON filter), at most 100, in one transaction.",
                )
            }),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::get_with(get_entity, |op| {
                super::mcp::document_tool(op.id("GetEntity"), "get_entity", "Get an entity by ID.")
            }),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::put_with(update_entity, |op| {
                super::mcp::document_tool(
                    op.id("UpdateEntity"),
                    "update_entity",
                    &format!("{REPLACE_ENTITY_DATA_DESCRIPTION}\n\n{ENTITY_PROVENANCE_DESCRIPTION}\n\n{ENTITY_PRECONDITION_DESCRIPTION}"),
                )
            }),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::patch_with(patch_entity, |mut op| {
                if let Some(body) = op.inner_mut().request_body.as_mut()
                    .and_then(aide::openapi::ReferenceOr::as_item_mut)
                    && let Some(json) = body.content.shift_remove("application/json")
                {
                    body.content.insert(MERGE_PATCH_MEDIA_TYPE.into(), json);
                    body.description = Some(MERGE_ENTITY_DATA_DESCRIPTION.into());
                }
                super::mcp::document_tool(
                    op.id("PatchEntity"),
                    "patch_entity",
                    &format!("{MERGE_ENTITY_DATA_DESCRIPTION}\n\n{ENTITY_PRECONDITION_DESCRIPTION}"),
                )
            }),
        )
        .add(
            "/{entity_id}",
            aide::axum::routing::delete_with(delete_entity, |op| {
                super::mcp::document_tool(op.id("DeleteEntity"), "delete_entity", "Delete an entity.")
            }),
        )
        .add(
            "/{entity_id}/drift",
            aide::axum::routing::get_with(get_entity_drift, |op| {
                super::mcp::document_tool(op.id("GetEntityDrift"), "get_entity_drift", "Compare stored data to the active schema and report missing fields, including nested fields. Nulls and invalid types do not count as missing.")
            }),
        )
        .add(
            "/{entity_id}/recall",
            aide::axum::routing::get_with(recall_entity_context, |op| {
                super::mcp::document_tool(op.id("RecallEntityContext"), "recall_entity_context", "Fetch an entity with its relations and connected neighbors up to `depth` hops away.")
            }),
        )
        .add(
            "/{entity_id}/versions",
            aide::axum::routing::get_with(list_entity_versions, |op| {
                super::mcp::document_tool(op.id("ListEntityVersions"), "list_entity_versions", "List an entity's stored versions, newest first.")
            }),
        )
        .add(
            "/{entity_id}/versions/{version}",
            aide::axum::routing::get_with(get_entity_version, |op| {
                super::mcp::document_tool(op.id("GetEntityVersion"), "get_entity_version", "Get one stored version of an entity.")
            }),
        )
        .add(
            "/{entity_id}/versions/{version}",
            aide::axum::routing::delete_with(delete_entity_version, |op| {
                super::mcp::document_tool(op.id("DeleteEntityVersion"), "delete_entity_version", "Permanently delete one stored version of an entity. This cannot be undone, and restore_entity_version can no longer return to it. A live entity's current version cannot be deleted.")
            }),
        )
        .add(
            "/{entity_id}/versions/{version}/restore",
            aide::axum::routing::post_with(restore_entity_version, |op| {
                super::mcp::document_tool(op.id("RestoreEntityVersion"), "restore_entity_version", "Write a stored version back as the entity's newest state, validated against the schema version recorded in that stored version.")
            }),
        )
}

async fn preview_entity_thinning(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
    Json(body): Json<crate::dtos::entities::PreviewThinningRequest>,
) -> Result<Json<entity_entities::thinning::Thinning>, ApiError> {
    Ok(Json(
        entity_entities::thinning::compare_for_actor(
            &ctx,
            actor,
            entity_id,
            body.data,
            body.provenance,
        )
        .await?,
    ))
}

/// Mounted apart from [`routes`] with full paths, like the entity references, so each stays under the function length limit.
pub fn embedding_failure_routes() -> Routes {
    Routes::new().tag("community")
        .add(
            "/api/entities/{entity_id}/thinning",
            aide::axum::routing::post_with(preview_entity_thinning, |op| {
                super::mcp::document_tool(
                    op.id("PreviewEntityThinning"),
                    "preview_entity_thinning",
                    "Before replacing a record with a summary, name the data and provenance fields the draft would lose, shorten or change. Nothing is written.",
                )
            }),
        )
        .add(
            "/api/entities/batch-get",
            aide::axum::routing::post_with(get_entities, |op| {
                super::mcp::document_tool(
                    op.id("GetEntities"),
                    "get_entities",
                    "Get up to 100 entities by ID in one call. results keeps the order of entity_ids, and each holds the entity or an error saying why it is missing, so one bad ID does not fail the rest.",
                )
            }),
        )
        .add(
            "/api/entities/page",
            aide::axum::routing::get_with(list_entity_page, |op| {
                super::mcp::document_tool(
                    op.id("ListEntityPage"),
                    "list_entity_page",
                    "List entities one page at a time with the filters of list_entities. Returns items, next_cursor (pass it as cursor for the next page, keeping the filters and order) and, with include_total, total_count. Sort with order_by (created_at or updated_at) and order (asc or desc).",
                )
            }),
        )
        .add(
            "/api/entities/patches",
            aide::axum::routing::post_with(patch_each_entity, |op| {
                super::mcp::document_tool(
                    op.id("PatchEachEntity"),
                    "patch_each_entity",
                    "Apply a different JSON Merge Patch to each of up to 100 records, given as patches: [{entity_id, patch}]. Each record is written on its own: one that fails validation, conflicts or does not exist is reported in results with its error, and the others are still written.",
                )
            }),
        )
        .add(
            "/api/entities/{entity_id}/deletion-preview",
            aide::axum::routing::get_with(preview_delete_entity, |op| {
                super::mcp::document_tool(op.id("PreviewDeleteEntity"), "preview_delete_entity", "Show what delete_entity would do without doing it: whether the record is removed for good or kept restorable, how many relations go, how many versions stay, and why it would be refused.")
            }),
        )
        .add(
            "/api/entities/{entity_id}/versions/{version}/deletion-preview",
            aide::axum::routing::get_with(preview_delete_entity_version, |op| {
                super::mcp::document_tool(op.id("PreviewDeleteEntityVersion"), "preview_delete_entity_version", "Show what delete_entity_version would do without doing it: how many versions remain, whether the last version of a deleted record would remove the record for good, and why it would be refused.")
            }),
        )
        .add(
            "/api/entities/embedding-failures",
            aide::axum::routing::get_with(list_failed_embeddings, |op| {
                super::mcp::document_tool(op.id("ListFailedEmbeddings"), "list_failed_embeddings", "List entities missing from semantic search because their embedding failed, each with a reason code, fixed guidance on what to do, when it failed and whether retrying unchanged can succeed. Entity content is not returned.")
            }),
        )
        .add(
            "/api/entities/embedding-failures/retry",
            aide::axum::routing::post_with(retry_failed_embeddings, |op| {
                super::mcp::document_tool(op.id("RetryFailedEmbeddings"), "retry_failed_embeddings", "Queue the failed embeddings again without rebuilding the whole workspace. By default only failures that can succeed unchanged are queued. A success clears the entity's failure.")
            }),
        )
}

pub fn migration_routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/migration-jobs")
        .add(
            "/preview",
            aide::axum::routing::get_with(preview_migration, |op| {
                super::mcp::document_tool(op.id("PreviewMigration"), "preview_migration", "Count entities that a migration to the active schema version would bring up to date or that need values for required fields. Uses stored data without changing it or performing full schema validation.")
            }),
        )
        .add(
            "/{migration_job_id}",
            aide::axum::routing::get_with(migration_job_status, |op| {
                super::mcp::document_tool(op.id("GetMigrationJob"), "get_migration_job", "Get a migration job's status.")
            }),
        )
        .add(
            "/{migration_job_id}/undo-preview",
            aide::axum::routing::get_with(preview_undo_migration_job, |op| {
                super::mcp::document_tool(op.id("PreviewUndoMigrationJob"), "preview_undo_migration_job", "Show what undo_migration_job would restore without restoring anything: the records it would write, those missing or edited since the job, whether later edits are kept, and why it would be refused.")
            }),
        )
        .add_action(
            "/{migration_job_id}",
            ":undo",
            aide::axum::routing::post_with(undo_migration_job, |op| {
                super::mcp::document_tool(op.id("UndoMigrationJob"), "undo_migration_job", "Queue a job that restores entities from a migration job's snapshots.")
            }),
        )
        .add(
            "/reindex",
            aide::axum::routing::post_with(reindex_workspace, |op| {
                super::mcp::document_tool(op.id("ReindexWorkspace"), "reindex_workspace", "Queue a rebuild of the workspace's embeddings. The worker rechecks authorization before execution and publication.")
            }),
        )
        .add(
            "/fill-defaults",
            aide::axum::routing::post_with(fill_defaults, |op| {
                super::mcp::document_tool(op.id("FillEntityDefaults"), "fill_entity_defaults", "Enqueue a job to fill absent required fields and bring entities to the active schema version, taking undo snapshots. Completed counts appear in the audit log.")
            }),
        )
}
