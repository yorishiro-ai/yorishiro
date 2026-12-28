//! REST routes for entity relations.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::common::RelationIdPath;
use crate::dtos::relations::{
    CreateRelationRequest, ListRelationsParams, StaleRelationsParams, UpdateRelationRequest,
};
use crate::models::entity_relations::{self, RelationRecord};

pub(crate) async fn create_relation(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateRelationRequest>,
) -> Result<Created<RelationRecord>, ApiError> {
    Ok(Created(
        entity_relations::create_for_actor(&ctx, actor, body.into()).await?,
    ))
}

pub(crate) async fn get_relation(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RelationIdPath { relation_id }): Path<RelationIdPath<Uuid>>,
) -> Result<Json<RelationRecord>, ApiError> {
    Ok(Json(
        entity_relations::get_for_actor(&ctx, actor, relation_id).await?,
    ))
}

pub(crate) async fn delete_relation(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RelationIdPath { relation_id }): Path<RelationIdPath<Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    entity_relations::delete_for_actor(&ctx, actor, relation_id).await?;
    Ok(axum::response::NoContent)
}

pub(crate) async fn list_relations(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<ListRelationsParams>,
) -> Result<Json<Vec<RelationRecord>>, ApiError> {
    let records = entity_relations::list_for_actor(&ctx, &actor, params.into()).await?;
    Ok(Json(records))
}

pub(crate) async fn list_stale_relations(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<StaleRelationsParams>,
) -> Result<Json<entity_relations::StaleRelations>, ApiError> {
    Ok(Json(
        entity_relations::stale_for_actor(&ctx, &actor, params.relation_type, params.page.into())
            .await?,
    ))
}

pub(crate) async fn update_relation(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RelationIdPath { relation_id }): Path<RelationIdPath<Uuid>>,
    Json(body): Json<UpdateRelationRequest>,
) -> Result<Json<RelationRecord>, ApiError> {
    Ok(Json(
        entity_relations::set_status_for_actor(
            &ctx,
            actor,
            entity_relations::UpdateRelationInput {
                id: relation_id,
                status: body.status,
                verification_method: body.verification_method,
                doubt_after: body.doubt_after,
                demotion_reason: body.demotion_reason,
                refresh_reference: body.refresh_reference,
            },
        )
        .await?,
    ))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/relations")
        .add(
            "/",
            aide::axum::routing::post_with(create_relation, |op| {
                super::mcp::document_tool(op.id("CreateRelation"), "create_relation", "Create a relation between two entities. To change its properties, delete it and create a replacement. Use update_relation to retire it while preserving its history.")
            }),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list_relations, |op| {
                super::mcp::document_tool(op.id("ListRelations"), "list_relations", "List relations.")
            }),
        )
        .add(
            "/stale",
            aide::axum::routing::get_with(list_stale_relations, |op| {
                super::mcp::document_tool(op.id("ListStaleRelations"), "list_stale_relations", "List relations whose referenced target moved on since the snapshot: optionally for one relation type: the total, the oldest snapshot, counts per relation type and per reason, the changed targets with the fields that differ, and the relations with their snapshot and current target state. Reasons need permission to read entity versions.")
            }),
        )
        .add(
            "/{relation_id}",
            aide::axum::routing::get_with(get_relation, |op| {
                super::mcp::document_tool(op.id("GetRelation"), "get_relation", "Get a relation by ID.")
            }),
        )
        .add(
            "/{relation_id}",
            aide::axum::routing::delete_with(delete_relation, |op| {
                super::mcp::document_tool(op.id("DeleteRelation"), "delete_relation", "Delete a relation.")
            }),
        )
        .add(
            "/{relation_id}",
            aide::axum::routing::patch_with(update_relation, |op| {
                super::mcp::document_tool(op.id("UpdateRelation"), "update_relation", "Update a relation's status (active, deprecated, archived, or reference), verification stamp (verification_method, doubt_after), reference snapshot (refresh_reference), or demotion reason (required when status is reference). Traversal follows active relations only; demoted relations are never promoted automatically.")
            }),
        )
}
