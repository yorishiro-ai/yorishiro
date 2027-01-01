use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::NoContent;
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::controllers::{ApiError, Created};
use crate::dtos::common::{RoleIdPath, RoleIdPolicyIdPath};
use crate::dtos::iam::ListIam;
use crate::dtos::policies::AttachedPolicyRecord;
use crate::dtos::roles::{CreateRole, RoleRecord};
use crate::error::ResultExt;
use crate::models::iam_roles::Model;
use crate::models::pagination::ListParams;

async fn create(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateRole>,
) -> Result<Created<RoleRecord>, ApiError> {
    let policy = serde_json::to_string(&body.policy).internal()?;
    Ok(Created(
        Model::create_as(
            &ctx.db,
            &actor,
            body.assume_role_policy,
            body.public_key_pem,
            policy,
            body.session_seconds,
        )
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
    Path(RoleIdPath { role_id }): Path<RoleIdPath<Uuid>>,
) -> Result<NoContent, ApiError> {
    Model::delete_as(&ctx.db, &actor, role_id).await?;
    Ok(NoContent)
}

async fn list_attached_role_policies(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RoleIdPath { role_id }): Path<RoleIdPath<Uuid>>,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<AttachedPolicyRecord>>, ApiError> {
    let policies = crate::models::iam_role_policy_attachments::Model::list_as(
        &ctx.db,
        &actor,
        role_id,
        ListParams::from(&input),
    )
    .await?;
    Ok(Json(policies))
}

async fn attach_role_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RoleIdPolicyIdPath { role_id, policy_id }): Path<RoleIdPolicyIdPath<Uuid, Uuid>>,
) -> Result<NoContent, ApiError> {
    crate::models::iam_role_policy_attachments::Model::add_as(&ctx.db, &actor, role_id, policy_id)
        .await?;
    Ok(NoContent)
}

async fn detach_role_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(RoleIdPolicyIdPath { role_id, policy_id }): Path<RoleIdPolicyIdPath<Uuid, Uuid>>,
) -> Result<NoContent, ApiError> {
    crate::models::iam_role_policy_attachments::Model::remove_as(
        &ctx.db, &actor, role_id, policy_id,
    )
    .await?;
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
                    "Create an IAM role from an OIDC trust policy, an RSA public key and a permission policy. Tenant actions in the permission policy have no effect. No operation currently issues sessions for a role.",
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
        .add(
            "/{role_id}/policies",
            aide::axum::routing::get_with(list_attached_role_policies, |op| {
                super::mcp::document_tool(
                    op.id("ListAttachedRolePolicies"),
                    "list_attached_role_policies",
                    "List the policies attached to an IAM role.",
                )
            }),
        )
        .add(
            "/{role_id}/policies/{policy_id}",
            aide::axum::routing::put_with(attach_role_policy, |op| {
                super::mcp::document_tool(
                    op.id("AttachRolePolicy"),
                    "attach_role_policy",
                    "Attach a policy to an IAM role; attaching AdministratorAccess requires holding it or being the tenant root.",
                )
            }),
        )
        .add(
            "/{role_id}/policies/{policy_id}",
            aide::axum::routing::delete_with(detach_role_policy, |op| {
                super::mcp::document_tool(
                    op.id("DetachRolePolicy"),
                    "detach_role_policy",
                    "Detach a policy from an IAM role.",
                )
            }),
        )
}
