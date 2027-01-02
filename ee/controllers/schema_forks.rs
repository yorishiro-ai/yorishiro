//! REST endpoints for workspace-owned schema forks.

use crate::controllers::ApiError;
use crate::controllers::Created;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::middleware::access_log::noted;
use crate::controllers::openapi::Routes;
use crate::models::iam::policy::Action;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::edition::ee::dtos::schema_forks::{EditForkRequest, FollowForkRequest};
use crate::edition::ee::models::workspace_schema_forks as model;

async fn list(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<model::ForkRecord>>, ApiError> {
    Ok(Json(
        model::list_for_actor(&ctx, &actor, page.into()).await?,
    ))
}

async fn get(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::ForkIdPath { fork_id }): Path<crate::dtos::common::ForkIdPath<Uuid>>,
) -> Result<Json<model::ForkRecord>, ApiError> {
    Ok(Json(model::get_for_actor(&ctx, actor, fork_id).await?))
}

async fn create(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(input): Json<model::CreateInput>,
) -> Result<Created<model::ForkRecord>, ApiError> {
    let fork = model::create_for_actor(&ctx, actor, input).await?;
    noted(
        Action::CreateSchemaFork,
        &serde_json::json!({"fork_id": fork.id, "schema_id": fork.fork_schema_id}),
    );
    Ok(Created(fork))
}

async fn update(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::ForkIdPath { fork_id }): Path<crate::dtos::common::ForkIdPath<Uuid>>,
    Json(input): Json<EditForkRequest>,
) -> Result<Json<model::ForkRecord>, ApiError> {
    let input = model::UpdateInput {
        change: model::ForkChange::Edit(Box::new(input.definition)),
        expected_fork_schema_version: input.expected_fork_schema_version,
    };
    Ok(Json(
        model::update_for_actor(&ctx, actor, fork_id, input).await?,
    ))
}

async fn follow(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::ForkIdPath { fork_id }): Path<crate::dtos::common::ForkIdPath<Uuid>>,
    Json(input): Json<FollowForkRequest>,
) -> Result<Json<model::ForkRecord>, ApiError> {
    let input = model::UpdateInput {
        change: model::ForkChange::Follow {
            force: input.force,
            expected_source_schema_version: input.expected_source_schema_version,
        },
        expected_fork_schema_version: input.expected_fork_schema_version,
    };
    Ok(Json(
        model::update_for_actor(&ctx, actor, fork_id, input).await?,
    ))
}

async fn delete(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::ForkIdPath { fork_id }): Path<crate::dtos::common::ForkIdPath<Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    model::delete_for_actor(&ctx, actor, fork_id).await?;
    Ok(axum::response::NoContent)
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("enterprise")
        .prefix("api/schema-forks")
        .add(
            "",
            aide::axum::routing::get_with(list, |op| {
                document_tool(
                    op.id("ListSchemaForks"),
                    "list_schema_forks",
                    "List schema forks.",
                )
            }),
        )
        .add(
            "",
            aide::axum::routing::post_with(create, |op| {
                document_tool(
                    op.id("CreateSchemaFork"),
                    "create_schema_fork",
                    "Fork the active schema version of another workspace in the same tenant. The fork does not become this workspace's active schema.",
                )
            }),
        )
        .add(
            "/{fork_id}",
            aide::axum::routing::get_with(get, |op| {
                document_tool(
                    op.id("GetSchemaFork"),
                    "get_schema_fork",
                    "Get a schema fork.",
                )
            }),
        )
        .add(
            "/{fork_id}",
            aide::axum::routing::patch_with(update, |op| {
                document_tool(
                    op.id("UpdateSchemaFork"),
                    "update_schema_fork",
                    "Edit a schema fork by supplying a complete definition. To follow its upstream source, use follow_schema_fork.",
                )
            }),
        )
        .add(
            "/{fork_id}/follow",
            aide::axum::routing::post_with(follow, |op| {
                document_tool(
                    op.id("FollowSchemaFork"),
                    "follow_schema_fork",
                    "Replace the fork's definition with the source workspace's active schema. A locally edited fork needs force=true, which discards the edits.",
                )
            }),
        )
        .add(
            "/{fork_id}",
            aide::axum::routing::delete_with(delete, |op| {
                document_tool(
                    op.id("DeleteSchemaFork"),
                    "delete_schema_fork",
                    "Delete a fork association; the source schema is kept. Refused while entities use a fork version.",
                )
            }),
        )
}
