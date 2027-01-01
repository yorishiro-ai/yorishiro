//! REST routes for issuing, listing, updating and deleting access keys.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, State};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::access_keys::{
    AccessKeyCredentials, AccessKeyIdPath, AccessKeyRecord, CreateAccessKeyRequest,
    CreateAccessKeyResponse, ListAccessKeysResponse, UpdateAccessKeyRequest,
};
use crate::models::access_keys::IdentityAccessKeys;

pub(crate) fn render_grant(
    ctx: &AppContext,
    mut grant: crate::models::access_keys::KeyGrant,
) -> crate::models::access_keys::KeyGrant {
    grant.expires_at = grant
        .expires_at
        .map(|date| crate::data::time::render(ctx, &date).fixed_offset());
    grant.revoked_at = grant
        .revoked_at
        .map(|date| crate::data::time::render(ctx, &date).fixed_offset());
    grant
}

pub(crate) async fn create(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Json(mut body): Json<CreateAccessKeyRequest>,
) -> Result<impl aide::axum::IntoApiResponse, ApiError> {
    let resource_tags = body.take_resource_tags();
    let created =
        IdentityAccessKeys::create_delegated_access_key(&ctx.db, &auth, resource_tags).await?;
    Ok(Created(render_created(&ctx, created)))
}

pub(crate) fn render_created(
    ctx: &AppContext,
    created: crate::models::access_keys::CreatedAccessKey,
) -> CreateAccessKeyResponse {
    CreateAccessKeyResponse {
        id: created.id,
        credentials: AccessKeyCredentials {
            key_id: created.key_prefix.clone(),
            secret: created.plaintext,
        },
        prefix: created.key_prefix,
        resource_tags: created.resource_tags,
        created_at: crate::data::time::render(ctx, &created.created_at),
        grant: render_grant(ctx, created.grant),
    }
}

pub(crate) fn record(
    ctx: &AppContext,
    key: crate::models::access_keys::Model,
    grant: crate::models::access_keys::KeyGrant,
) -> AccessKeyRecord {
    AccessKeyRecord {
        id: key.id,
        prefix: key.key_prefix,
        resource_tags: key.resource_tags,
        created_at: crate::data::time::render(ctx, &key.created_at),
        last_used_at: key
            .last_used_at
            .map(|time| crate::data::time::render(ctx, &time)),
        grant: render_grant(ctx, grant),
    }
}

pub(crate) async fn list(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
) -> Result<Json<ListAccessKeysResponse>, ApiError> {
    let keys = IdentityAccessKeys::list_with_grants_as(&ctx.db, &auth).await?;
    let records = keys
        .into_iter()
        .map(|(key, grant)| record(&ctx, key, grant))
        .collect();
    Ok(Json(ListAccessKeysResponse { keys: records }))
}

pub(crate) async fn update(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(AccessKeyIdPath { access_key_id }): Path<AccessKeyIdPath>,
    Json(body): Json<UpdateAccessKeyRequest>,
) -> Result<Json<AccessKeyRecord>, ApiError> {
    let (key, grant) =
        IdentityAccessKeys::update_as(&ctx.db, &auth, access_key_id, body.into_change()).await?;
    Ok(Json(record(&ctx, key, grant)))
}

pub(crate) async fn delete(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(AccessKeyIdPath { access_key_id }): Path<AccessKeyIdPath>,
) -> Result<axum::response::NoContent, ApiError> {
    IdentityAccessKeys::delete_as(&ctx.db, &auth, access_key_id).await?;
    Ok(axum::response::NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/access-keys")
        .add(
            "/",
            aide::axum::routing::post_with(create, |op| super::mcp::document_tool(op.id("CreateAccessKey"), "create_access_key", "Issue a long-term key for the calling IAM user. A user holds at most two, counting disabled and expired ones. The secret is returned once. The tenant root and OAuth sessions cannot issue one. A key issued from an expiring credential expires with it, except after a password sign-in.")),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list, |op| super::mcp::document_tool(op.id("ListAccessKeys"), "list_access_keys", "List every long-term access key in the tenant, including revoked ones.")),
        )
        .add(
            "/{access_key_id}",
            aide::axum::routing::patch_with(update, |op| super::mcp::document_tool(op.id("UpdateAccessKey"), "update_access_key", "Change a long-term key's tags or enabled flag. Disabling it also ends the sessions issued from it, and enabling it again does not restore them. Revoked keys cannot be changed.")),
        )
        .add(
            "/{access_key_id}",
            aide::axum::routing::delete_with(delete, |op| super::mcp::document_tool(op.id("DeleteAccessKey"), "delete_access_key", "Permanently delete a long-term access key. It stops authenticating and the sessions issued from it end.")),
        )
}
