use axum::Json;
use axum::extract::{Path, State};
use axum::response::NoContent;
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::controllers::{ApiError, Created};
use crate::dtos::roles::{CreateRole, RoleRecord};
use crate::error::ResultExt;
use crate::models::iam_roles::{Model, Trust};

async fn create(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateRole>,
) -> Result<Created<RoleRecord>, ApiError> {
    let trust = Trust {
        issuer: body.issuer,
        audience: body.audience,
        subject: body.subject,
        public_key_pem: body.public_key_pem,
    };
    let policy = serde_json::to_string(&body.policy).internal()?;
    Ok(Created(
        Model::create_as(&ctx.db, &actor, trust, policy, body.session_seconds)
            .await?
            .into(),
    ))
}

async fn list(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<Vec<RoleRecord>>, ApiError> {
    let roles = Model::list_as(&ctx.db, &actor).await?;
    Ok(Json(roles.into_iter().map(Into::into).collect()))
}

async fn delete(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(role_id): Path<Uuid>,
) -> Result<NoContent, ApiError> {
    Model::delete_as(&ctx.db, &actor, role_id).await?;
    Ok(NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/roles")
        .add(
            "/",
            aide::axum::routing::post_with(create, |op| {
                super::mcp::document_tool(
                    op.id("CreateRole"),
                    "create_role",
                    "Create an IAM role: a pinned OIDC trust and a workspace-scoped IAM policy for short-lived sessions.",
                )
            }),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list, |op| {
                super::mcp::document_tool(op.id("ListRoles"), "list_roles", "List IAM roles.")
            }),
        )
        .add(
            "/{role_id}",
            aide::axum::routing::delete_with(delete, |op| {
                super::mcp::document_tool(
                    op.id("DeleteRole"),
                    "delete_role",
                    "Delete an IAM role and revoke its outstanding sessions.",
                )
            }),
        )
}
