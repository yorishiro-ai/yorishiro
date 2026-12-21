//! REST routes for users, their login profiles, group memberships and attached policies.

use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::controllers::{ApiError, Created};
use crate::dtos::common::{UserIdPath, UserIdPolicyIdPath};
use crate::dtos::groups::GroupRecord;
use crate::dtos::iam::ListIam;
use crate::dtos::policies::AttachedPolicyRecord;
use crate::dtos::users::{
    CreateUserRequest, UpdateLoginProfileRequest, UpdateUserRequest, UserRecord,
};
use crate::models::pagination::ListParams;

async fn list_users(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<UserRecord>>, ApiError> {
    let users =
        crate::models::iam::users::list_as(&ctx.db, &actor, ListParams::from(&input)).await?;
    Ok(Json(
        users
            .into_iter()
            .map(|user| UserRecord::render(&ctx, actor.tenant_id, user))
            .collect(),
    ))
}

async fn create_user(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(mut body): Json<CreateUserRequest>,
) -> Result<Created<UserRecord>, ApiError> {
    let resource_tags = body.take_resource_tags();
    let user = crate::models::iam::users::create_as(
        &ctx.db,
        &actor,
        &body.user_name,
        &body.password,
        resource_tags,
        body.session_seconds,
    )
    .await?;
    Ok(Created(UserRecord::render(&ctx, actor.tenant_id, user)))
}

async fn get_user(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
) -> Result<Json<UserRecord>, ApiError> {
    let user = crate::models::iam::users::get_as(&ctx.db, &actor, user_id).await?;
    Ok(Json(UserRecord::render(&ctx, actor.tenant_id, user)))
}

async fn update_user(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
    Json(mut body): Json<UpdateUserRequest>,
) -> Result<Json<UserRecord>, ApiError> {
    let user = crate::models::iam::users::update_as(
        &ctx.db,
        &actor,
        user_id,
        body.take_resource_tags(),
        body.session_seconds,
    )
    .await?;
    Ok(Json(UserRecord::render(&ctx, actor.tenant_id, user)))
}

async fn delete_user(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam::users::delete_as(&ctx.db, &actor, user_id).await?;
    Ok(axum::response::NoContent)
}

async fn update_login_profile(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
    Json(body): Json<UpdateLoginProfileRequest>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam::users::update_login_profile_as(&ctx.db, &actor, user_id, &body.password)
        .await?;
    Ok(axum::response::NoContent)
}

async fn list_groups_for_user(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<GroupRecord>>, ApiError> {
    let groups = crate::models::iam_group_memberships::Model::groups_for_user_as(
        &ctx.db,
        &actor,
        user_id,
        ListParams::from(&input),
    )
    .await?;
    Ok(Json(groups.into_iter().map(Into::into).collect()))
}

async fn list_attached_user_policies(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPath { user_id }): Path<UserIdPath<uuid::Uuid>>,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<AttachedPolicyRecord>>, ApiError> {
    let policies = crate::models::iam_user_policy_attachments::Model::list_as(
        &ctx.db,
        &actor,
        user_id,
        ListParams::from(&input),
    )
    .await?;
    Ok(Json(policies.into_iter().map(Into::into).collect()))
}

async fn attach_user_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPolicyIdPath { user_id, policy_id }): Path<
        UserIdPolicyIdPath<uuid::Uuid, uuid::Uuid>,
    >,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_user_policy_attachments::Model::add_as(&ctx.db, &actor, user_id, policy_id)
        .await?;
    Ok(axum::response::NoContent)
}

async fn detach_user_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(UserIdPolicyIdPath { user_id, policy_id }): Path<
        UserIdPolicyIdPath<uuid::Uuid, uuid::Uuid>,
    >,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_user_policy_attachments::Model::remove_as(
        &ctx.db, &actor, user_id, policy_id,
    )
    .await?;
    Ok(axum::response::NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/users")
        .add(
            "/",
            aide::axum::routing::get_with(list_users, |op| super::mcp::document_tool(op.id("ListUsers"), "list_users", "List users, excluding the tenant root; pass limit and offset to page, otherwise every user is returned.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_user, |op| super::mcp::document_tool(op.id("CreateUser"), "create_user", "Create a user with a tenant-local user name and password; the user starts with no permissions until policies or groups are attached")),
        )
        .add(
            "/{user_id}",
            aide::axum::routing::get_with(get_user, |op| super::mcp::document_tool(op.id("GetUser"), "get_user", "Get a user by id, including the caller itself")),
        )
        .add(
            "/{user_id}",
            aide::axum::routing::patch_with(update_user, |op| super::mcp::document_tool(op.id("UpdateUser"), "update_user", "Update a user's password sign-in lifetime and resource tags, including its display name (Name). Omitted fields stay unchanged; a null tag value removes that tag.")),
        )
        .add(
            "/{user_id}",
            aide::axum::routing::delete_with(delete_user, |op| super::mcp::document_tool(op.id("DeleteUser"), "delete_user", "Delete a user, remove their IAM associations and revoke their access keys. The tenant root cannot be deleted.")),
        )
        .add(
            "/{user_id}/login-profile",
            aide::axum::routing::put_with(update_login_profile, |op| super::mcp::document_tool(op.id("UpdateLoginProfile"), "update_login_profile", "Set the password of a user and revoke every access key issued to the user; tenant root recovery is CLI-only")),
        )
        .add(
            "/{user_id}/groups",
            aide::axum::routing::get_with(list_groups_for_user, |op| super::mcp::document_tool(op.id("ListGroupsForUser"), "list_groups_for_user", "List the groups a user belongs to")),
        )
        .add(
            "/{user_id}/policies",
            aide::axum::routing::get_with(list_attached_user_policies, |op| {
                super::mcp::document_tool(
                    op.id("ListAttachedUserPolicies"),
                    "list_attached_user_policies",
                    "List the policies attached directly to a user",
                )
            }),
        )
        .add(
            "/{user_id}/policies/{policy_id}",
            aide::axum::routing::put_with(attach_user_policy, |op| super::mcp::document_tool(op.id("AttachUserPolicy"), "attach_user_policy", "Attach a policy to a user; attaching AdministratorAccess requires holding it or being the tenant root")),
        )
        .add(
            "/{user_id}/policies/{policy_id}",
            aide::axum::routing::delete_with(detach_user_policy, |op| super::mcp::document_tool(op.id("DetachUserPolicy"), "detach_user_policy", "Detach a policy from a user")),
        )
}
