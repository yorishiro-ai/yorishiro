//! REST routes for policies and their versions.

use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::controllers::{ApiError, Created};
use crate::dtos::common::PolicyIdPath;
use crate::dtos::iam::ListIam;
use crate::dtos::policies::{
    CreatePolicy, CreatePolicyVersionRequest, PolicyRecord, PolicyVersionIdPath,
    PolicyVersionRecord, UpdatePolicyRequest,
};
use crate::models::pagination::ListParams;

async fn list_policies(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(input): Query<ListIam>,
) -> Result<Json<Vec<PolicyRecord>>, ApiError> {
    let rows =
        crate::models::iam_policies::Model::list_as(&ctx.db, &actor, ListParams::from(&input))
            .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

async fn create_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreatePolicy>,
) -> Result<Created<PolicyRecord>, ApiError> {
    let policy =
        crate::models::iam_policies::Model::create_as(&ctx.db, &actor, body.name, body.document)
            .await?;
    Ok(Created(policy.into()))
}

async fn get_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyIdPath { policy_id }): Path<PolicyIdPath<uuid::Uuid>>,
) -> Result<Json<PolicyRecord>, ApiError> {
    Ok(Json(
        crate::models::iam_policies::Model::get_as(&ctx.db, &actor, policy_id)
            .await?
            .into(),
    ))
}

async fn update_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyIdPath { policy_id }): Path<PolicyIdPath<uuid::Uuid>>,
    Json(input): Json<UpdatePolicyRequest>,
) -> Result<Json<PolicyRecord>, ApiError> {
    Ok(Json(
        crate::models::iam_policies::Model::update_as(
            &ctx.db,
            &actor,
            policy_id,
            input.resource_tags,
        )
        .await?
        .into(),
    ))
}

async fn delete_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyIdPath { policy_id }): Path<PolicyIdPath<uuid::Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_policies::Model::delete_as(&ctx.db, &actor, policy_id).await?;
    Ok(axum::response::NoContent)
}

async fn list_policy_versions(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyIdPath { policy_id }): Path<PolicyIdPath<uuid::Uuid>>,
) -> Result<Json<Vec<PolicyVersionRecord>>, ApiError> {
    let versions =
        crate::models::iam_policy_versions::Model::list_as(&ctx.db, &actor, policy_id).await?;
    Ok(Json(versions))
}

async fn create_policy_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyIdPath { policy_id }): Path<PolicyIdPath<uuid::Uuid>>,
    Json(body): Json<CreatePolicyVersionRequest>,
) -> Result<Created<PolicyVersionRecord>, ApiError> {
    let version = crate::models::iam_policy_versions::Model::create_as(
        &ctx.db,
        &actor,
        policy_id,
        body.document,
        body.set_as_default,
    )
    .await?;
    Ok(Created(version))
}

async fn get_policy_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyVersionIdPath {
        policy_id,
        version_id,
    }): Path<PolicyVersionIdPath>,
) -> Result<Json<PolicyVersionRecord>, ApiError> {
    Ok(Json(
        crate::models::iam_policy_versions::Model::get_as(&ctx.db, &actor, policy_id, version_id)
            .await?,
    ))
}

async fn set_default_policy_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyVersionIdPath {
        policy_id,
        version_id,
    }): Path<PolicyVersionIdPath<String>>,
) -> Result<Json<PolicyVersionRecord>, ApiError> {
    let version_id = super::action_resource_id(&version_id, ":set-default")?;
    Ok(Json(
        crate::models::iam_policy_versions::Model::set_default_as(
            &ctx.db, &actor, policy_id, version_id,
        )
        .await?,
    ))
}

async fn delete_policy_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(PolicyVersionIdPath {
        policy_id,
        version_id,
    }): Path<PolicyVersionIdPath>,
) -> Result<axum::response::NoContent, ApiError> {
    crate::models::iam_policy_versions::Model::delete_as(&ctx.db, &actor, policy_id, version_id)
        .await?;
    Ok(axum::response::NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/policies")
        .add(
            "/",
            aide::axum::routing::get_with(list_policies, |op| super::mcp::document_tool(op.id("ListPolicies"), "list_policies", "List policies, including managed ones.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_policy, |op| super::mcp::document_tool(op.id("CreatePolicy"), "create_policy", "Create a policy with its first version as the default. The name cannot change. A document holds Version 2012-10-17 and Statement (Effect, Action or NotAction, Resource). Resource is *, yrn:tenant:<tenant_id>, yrn:workspace:<tenant_id>:<workspace_id> or yrn:workspace:<tenant_id>:*. An explicit Deny wins. An Allow of Action * on Resource * requires AdministratorAccess or the tenant root.")),
        )
        .add(
            "/{policy_id}",
            aide::axum::routing::get_with(get_policy, |op| super::mcp::document_tool(op.id("GetPolicy"), "get_policy", "Get a policy with the document of its default version")),
        )
        .add(
            "/{policy_id}",
            aide::axum::routing::patch_with(update_policy, |op| super::mcp::document_tool(op.id("UpdatePolicy"), "update_policy", "Update a tenant policy's tags. Managed policies cannot be tagged.")),
        )
        .add(
            "/{policy_id}",
            aide::axum::routing::delete_with(delete_policy, |op| super::mcp::document_tool(op.id("DeletePolicy"), "delete_policy", "Delete an unattached tenant policy and its versions. Managed policies cannot be deleted.")),
        )
        .add(
            "/{policy_id}/versions",
            aide::axum::routing::get_with(list_policy_versions, |op| super::mcp::document_tool(op.id("ListPolicyVersions"), "list_policy_versions", "List the versions of a policy")),
        )
        .add(
            "/{policy_id}/versions",
            aide::axum::routing::post_with(create_policy_version, |op| {
                super::mcp::document_tool(
                    op.id("CreatePolicyVersion"),
                    "create_policy_version",
                    "Add a version to a policy, at most 5. Managed policies cannot be versioned. With set_as_default it takes effect for everyone holding the policy. A document holds Version 2012-10-17 and Statement. An Allow of Action * on Resource * requires AdministratorAccess or the tenant root.",
                )
            }),
        )
        .add(
            "/{policy_id}/versions/{version_id}",
            aide::axum::routing::get_with(get_policy_version, |op| super::mcp::document_tool(op.id("GetPolicyVersion"), "get_policy_version", "Get one version of a policy.")),
        )
        .add(
            "/{policy_id}/versions/{version_id}",
            aide::axum::routing::delete_with(delete_policy_version, |op| {
                super::mcp::document_tool(
                    op.id("DeletePolicyVersion"),
                    "delete_policy_version",
                    "Delete a version of a policy; the default version cannot be deleted",
                )
            }),
        )
        .add_action(
            "/{policy_id}/versions/{version_id}",
            ":set-default",
            aide::axum::routing::post_with(set_default_policy_version, |op| {
                super::mcp::document_tool(
                    op.id("SetDefaultPolicyVersion"),
                    "set_default_policy_version",
                    "Make a version the default, which changes the permissions of everyone holding the policy. A version allowing Action * on Resource * requires AdministratorAccess or the tenant root. Managed policies cannot be changed.",
                )
            }),
        )
}
