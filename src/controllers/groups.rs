//! REST routes for groups, their members and attached policies.

use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::controllers::{ApiError, Created};
use crate::dtos::common::{GroupIdPath, GroupIdPolicyIdPath, GroupIdUserIdPath};
use crate::dtos::groups::{CreateGroup, GroupDetail, GroupRecord, UpdateGroupRequest};
use crate::dtos::iam::ListIam;
use crate::dtos::policies::AttachedPolicyRecord;
use crate::models::pagination::ListParams;

async fn list_groups(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<GroupRecord>>, ApiError> {
    let rows = crate::models::iam_groups::Model::list_as(&ctx.db, &actor, ListParams::from(&input))
        .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

async fn create_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateGroup>,
) -> Result<Created<GroupRecord>, ApiError> {
    let group = crate::models::iam_groups::Model::create_as(&ctx.db, &actor, body.name).await?;
    Ok(Created(group.into()))
}

async fn get_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPath { group_id }): Path<GroupIdPath<uuid::Uuid>>,
) -> Result<Json<GroupDetail>, ApiError> {
    Ok(Json(
        crate::models::iam_groups::Model::get_as(&ctx.db, &actor, group_id)
            .await?
            .into(),
    ))
}

async fn update_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPath { group_id }): Path<GroupIdPath<uuid::Uuid>>,
    Json(body): Json<UpdateGroupRequest>,
) -> Result<Json<GroupRecord>, ApiError> {
    let group =
        crate::models::iam_groups::Model::update_as(&ctx.db, &actor, group_id, body.resource_tags)
            .await?;
    Ok(Json(group.into()))
}

async fn delete_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPath { group_id }): Path<GroupIdPath<uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_groups::Model::delete_as(&ctx.db, &actor, group_id).await?;
    Ok(axum::response::NoContent)
}

async fn add_user_to_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdUserIdPath { group_id, user_id }): Path<GroupIdUserIdPath<uuid::Uuid, uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_group_memberships::Model::add_as(&ctx.db, &actor, group_id, user_id).await?;
    Ok(axum::response::NoContent)
}

async fn remove_user_from_group(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdUserIdPath { group_id, user_id }): Path<GroupIdUserIdPath<uuid::Uuid, uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_group_memberships::Model::remove_as(&ctx.db, &actor, group_id, user_id)
        .await?;
    Ok(axum::response::NoContent)
}

async fn list_attached_group_policies(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPath { group_id }): Path<GroupIdPath<uuid::Uuid>>,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<AttachedPolicyRecord>>, ApiError> {
    let rows = crate::models::iam_group_policy_attachments::Model::list_as(
        &ctx.db,
        &actor,
        group_id,
        ListParams::from(&input),
    )
    .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

async fn attach_group_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPolicyIdPath {
        group_id,
        policy_id,
    }): Path<GroupIdPolicyIdPath<uuid::Uuid, uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_group_policy_attachments::Model::add_as(
        &ctx.db, &actor, group_id, policy_id,
    )
    .await?;
    Ok(axum::response::NoContent)
}

async fn detach_group_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(GroupIdPolicyIdPath {
        group_id,
        policy_id,
    }): Path<GroupIdPolicyIdPath<uuid::Uuid, uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_group_policy_attachments::Model::remove_as(
        &ctx.db, &actor, group_id, policy_id,
    )
    .await?;
    Ok(axum::response::NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/groups")
        .add(
            "/",
            aide::axum::routing::get_with(list_groups, |op| super::mcp::document_tool(op.id("ListGroups"), "list_groups", "List groups; pass limit and offset to page, otherwise every group is returned.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_group, |op| super::mcp::document_tool(op.id("CreateGroup"), "create_group", "Create a group; names are unique ignoring case.")),
        )
        .add(
            "/{group_id}",
            aide::axum::routing::get_with(get_group, |op| super::mcp::document_tool(op.id("GetGroup"), "get_group", "Get a group with the users that belong to it")),
        )
        .add(
            "/{group_id}",
            aide::axum::routing::patch_with(update_group, |op| super::mcp::document_tool(op.id("UpdateGroup"), "update_group", "Update a group's resource tags, including its display name (Name). Omitted keys stay unchanged; null removes a key.")),
        )
        .add(
            "/{group_id}",
            aide::axum::routing::delete_with(delete_group, |op| super::mcp::document_tool(op.id("DeleteGroup"), "delete_group", "Delete a group; refused with a conflict while it has members or attached policies")),
        )
        .add(
            "/{group_id}/members/{user_id}",
            aide::axum::routing::put_with(add_user_to_group, |op| super::mcp::document_tool(op.id("AddUserToGroup"), "add_user_to_group", "Add a user to a group; joining a group that carries AdministratorAccess requires holding it or being the tenant root")),
        )
        .add(
            "/{group_id}/members/{user_id}",
            aide::axum::routing::delete_with(remove_user_from_group, |op| super::mcp::document_tool(
                op.id("RemoveUserFromGroup"),
                "remove_user_from_group",
                "Remove a user from a group",
            )),
        )
        .add(
            "/{group_id}/policies",
            aide::axum::routing::get_with(list_attached_group_policies, |op| {
                super::mcp::document_tool(
                    op.id("ListAttachedGroupPolicies"),
                    "list_attached_group_policies",
                    "List the policies attached to a group",
                )
            }),
        )
        .add(
            "/{group_id}/policies/{policy_id}",
            aide::axum::routing::put_with(attach_group_policy, |op| super::mcp::document_tool(op.id("AttachGroupPolicy"), "attach_group_policy", "Attach a policy to a group; attaching AdministratorAccess requires holding it or being the tenant root")),
        )
        .add(
            "/{group_id}/policies/{policy_id}",
            aide::axum::routing::delete_with(detach_group_policy, |op| super::mcp::document_tool(op.id("DetachGroupPolicy"), "detach_group_policy", "Detach a policy from a group")),
        )
}
