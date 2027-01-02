use aide::axum::routing::{get_with, post_with};
use axum::Json;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::header::{self, HeaderName};
use chrono::{DateTime, FixedOffset};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::middleware::access_log::noted;
use crate::controllers::{ApiError, extractors::AuthContext as Authenticated, openapi::Routes};
use crate::models::iam::policy::Action;

use super::super::dtos::compute::{
    ChunkInput, ChunkPath, ChunkWork, FailChunk, NodeAvailability, NodePath, NodeState,
    RegisterNode, Session, SubmitChunk,
};
use super::super::models::{compute_chunks, compute_nodes};
use super::middleware::auth::WorkspaceAuthenticated;

fn now() -> DateTime<FixedOffset> {
    crate::data::time::database_instant(crate::data::time::now())
}

async fn register(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Json(body): Json<RegisterNode>,
) -> Result<Json<NodeState>, ApiError> {
    let node =
        compute_nodes::register_at(&ctx.db, &actor, &body.model, body.capacity, now()).await?;
    noted(
        Action::RegisterComputeNode,
        &serde_json::json!({"node_id": node.id}),
    );
    Ok(Json(node.into()))
}

async fn renew(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Json(session): Json<Session>,
) -> Result<Json<NodeState>, ApiError> {
    let node = compute_nodes::renew_at(&ctx.db, &actor, session.into(), now()).await?;
    Ok(Json(node.into()))
}

async fn availability(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Path(NodePath { node_id }): Path<NodePath>,
) -> Result<Json<NodeAvailability>, ApiError> {
    let stats = compute_chunks::node_availability(&ctx.db, &actor, node_id, now()).await?;
    Ok(Json(NodeAvailability {
        model: stats.node.model_version.clone(),
        capacity: stats.node.capacity,
        occupied: stats.occupied,
        available: stats.available,
        state: stats.node.into(),
    }))
}

async fn stop(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Json(session): Json<Session>,
) -> Result<Json<NodeState>, ApiError> {
    let node = compute_nodes::stop(&ctx.db, &actor, session.into()).await?;
    Ok(Json(node.into()))
}

async fn rejoin(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Json(session): Json<Session>,
) -> Result<Json<NodeState>, ApiError> {
    let node = compute_nodes::rejoin_at(&ctx.db, &actor, session.into(), now()).await?;
    Ok(Json(node.into()))
}

async fn remove(
    State(ctx): State<AppContext>,
    Authenticated(actor): Authenticated,
    Json(session): Json<Session>,
) -> Result<Json<NodeState>, ApiError> {
    let node = compute_nodes::remove(&ctx.db, &actor, session.into()).await?;
    Ok(Json(node.into()))
}

async fn next(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(actor): WorkspaceAuthenticated,
    Json(session): Json<Session>,
) -> Result<Json<Option<Uuid>>, ApiError> {
    Ok(Json(
        compute_chunks::next_reindex_at(&ctx.db, &actor, session.into(), now()).await?,
    ))
}

async fn claim(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(actor): WorkspaceAuthenticated,
    Path(ChunkPath { chunk_id }): Path<ChunkPath>,
    Json(session): Json<Session>,
) -> Result<([(HeaderName, &'static str); 1], Json<Option<ChunkWork>>), ApiError> {
    let work =
        compute_chunks::claim_reindex_at(&ctx, &actor, session.into(), chunk_id, now()).await?;
    let body = work.map(|work| ChunkWork {
        chunk_id: work.chunk_id,
        attempt: work.attempt,
        model: work.model,
        dimensions: work.dimensions,
        document_prefix: work.document_prefix,
        inputs: work
            .inputs
            .into_iter()
            .map(|input| ChunkInput {
                entity_id: input.entity_id,
                sync_token: input.sync_token,
                text: input.text,
            })
            .collect(),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)))
}

async fn submit(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(actor): WorkspaceAuthenticated,
    Json(body): Json<SubmitChunk>,
) -> Result<Json<bool>, ApiError> {
    let vectors = body
        .vectors
        .iter()
        .map(|row| compute_chunks::ReindexVector {
            entity_id: row.entity_id,
            sync_token: &row.sync_token,
            vector: &row.vector,
        })
        .collect::<Vec<_>>();
    let accepted = compute_chunks::stage_reindex_at(
        &ctx,
        &actor,
        body.session.into(),
        compute_chunks::ReindexSubmission {
            chunk_id: body.chunk_id,
            attempt: body.attempt,
            model: &body.model,
            vectors: &vectors,
        },
        now(),
    )
    .await?;
    Ok(Json(accepted))
}

async fn fail(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(actor): WorkspaceAuthenticated,
    Json(body): Json<FailChunk>,
) -> Result<Json<bool>, ApiError> {
    let recorded = compute_chunks::fail_reindex_at(
        &ctx.db,
        &actor,
        body.session.into(),
        body.chunk_id,
        body.attempt,
        now(),
    )
    .await?;
    Ok(Json(recorded))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("enterprise")
        .prefix("api/compute")
        .add(
            "/nodes",
            post_with(register, |op| op.id("RegisterComputeNode")),
        )
        .add(
            "/nodes/{node_id}",
            get_with(availability, |op| op.id("GetComputeNode")),
        )
        .add(
            "/nodes/renew",
            post_with(renew, |op| op.id("RenewComputeNode")),
        )
        .add(
            "/nodes/stop",
            post_with(stop, |op| op.id("StopComputeNode")),
        )
        .add(
            "/nodes/rejoin",
            post_with(rejoin, |op| op.id("RejoinComputeNode")),
        )
        .add(
            "/nodes/remove",
            post_with(remove, |op| op.id("RemoveComputeNode")),
        )
        .add(
            "/chunks/next",
            post_with(next, |op| op.id("FindReindexChunk")),
        )
        .add(
            "/chunks/{chunk_id}/claim",
            post_with(claim, |op| {
                op.id("ClaimReindexChunk")
                    .description("Claim a reindex chunk. Authorization is per job: a Deny on individual entities or schemas does not apply.")
            }),
        )
        .add(
            "/chunks/fail",
            post_with(fail, |op| op.id("FailReindexChunk")),
        )
        // A full chunk of high-dimensional vectors can exceed Axum's default JSON limit.
        .add(
            "/chunks/submit",
            post_with(submit, |op| op.id("SubmitReindexChunk"))
                .layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
}
