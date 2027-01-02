//! The template marketplace: templates shared between tenants, their published versions, and what other tenants thought of them.
//!
//! These routes gate on the licence: no key means `GET /api/marketplace` and its siblings answer 404.
//! Not every route under `ee/` is gated, so this does not follow from living here or from sharing the `api/` prefix with the community edition.
//! Which routes carry the gate is decided in `app.rs`, and that is the list to read.

use crate::controllers::ApiError;
use crate::controllers::Created;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::middleware::access_log::noted;
use crate::controllers::openapi::Routes;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

pub(crate) const SUBMIT_REVIEW_DESCRIPTION: &str =
    "Create or replace your tenant's review of a template. rating is 1 to 5.";

use crate::dtos::common::TemplateIdPath;
use crate::edition::ee::dtos::marketplace::{
    ForkParams, ForkResponse, MarketplaceVersionPath, PublishVersionRequest as PublishVersionInput,
    SetVisibilityRequest,
};
use crate::edition::ee::models::marketplace;
use crate::edition::ee::models::marketplace::{
    self as marketplace_models, MarketplaceListing, PublishVersionRequest, SubmitReviewRequest,
    TemplateReviewRecord, TemplateVersionRecord, TemplateVersionStatus,
};
use crate::models::iam::policy::Action;
use crate::models::template_templates::TemplateVisibility;

/// `GET /api/marketplace`: community-visible templates from every tenant, ordered by title then id.
async fn list_marketplace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<MarketplaceListing>>, ApiError> {
    let listings = marketplace_models::list_as(&ctx.db, &actor, page.into()).await?;
    Ok(Json(listings))
}

async fn get_marketplace_template(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
) -> Result<Json<MarketplaceListing>, ApiError> {
    Ok(Json(
        marketplace::get_template_as(&ctx.db, &actor, template_id).await?,
    ))
}

async fn get_marketplace_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(MarketplaceVersionPath {
        template_id,
        version,
    }): Path<MarketplaceVersionPath>,
) -> Result<Json<TemplateVersionRecord>, ApiError> {
    Ok(Json(
        marketplace::get_version_as(&ctx.db, &actor, template_id, version).await?,
    ))
}

/// Lists published versions and includes drafts for the template owner.
async fn list_versions(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<TemplateVersionRecord>>, ApiError> {
    let versions =
        marketplace_models::versions_as(&ctx.db, &actor, template_id, page.into()).await?;
    Ok(Json(versions))
}

async fn publish_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<PublishVersionInput>,
) -> Result<Created<TemplateVersionRecord>, ApiError> {
    let request = PublishVersionRequest {
        definition: body.definition,
        source_schema_name: body.source_schema_name,
        changelog: body.changelog,
        status: TemplateVersionStatus::parse_publish(&body.status)?,
    };
    let record = marketplace::publish_version(&ctx, &actor, template_id, request).await?;
    noted(
        Action::PublishMarketplaceVersion,
        &serde_json::json!({"template_id": record.template_id, "version": record.version}),
    );
    Ok(Created(record))
}

async fn list_reviews(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<TemplateReviewRecord>>, ApiError> {
    let reviews = marketplace_models::reviews_as(&ctx.db, &actor, template_id, page.into()).await?;
    Ok(Json(reviews))
}

async fn submit_review(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<SubmitReviewRequest>,
) -> Result<Json<TemplateReviewRecord>, ApiError> {
    let record = marketplace::submit_review(&ctx, &actor, template_id, body).await?;
    noted(
        Action::CreateMarketplaceReview,
        &serde_json::json!({"template_id": record.template_id, "review_id": record.id}),
    );
    Ok(Json(record))
}

async fn fork_template(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Query(params): Query<ForkParams>,
) -> Result<Created<ForkResponse>, ApiError> {
    let forked = marketplace::fork_template(&ctx, &actor, template_id, params.version).await?;
    noted(
        Action::ForkMarketplaceTemplate,
        &serde_json::json!({"source_template_id": template_id, "template_id": forked}),
    );
    Ok(Created(ForkResponse {
        template_id: forked,
    }))
}

/// Changes whether a template the caller owns appears in the marketplace.
async fn set_visibility(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<SetVisibilityRequest>,
) -> Result<axum::response::NoContent, ApiError> {
    let visibility = TemplateVisibility::parse_input(&body.visibility)?;
    marketplace::set_visibility(&ctx, &actor, template_id, visibility).await?;
    Ok(axum::response::NoContent)
}

pub fn routes() -> Routes {
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("api/marketplace")
        .add(
            "/",
            aide::axum::routing::get_with(list_marketplace, |op| {
                document_tool(
                    op.id("ListMarketplaceTemplates"),
                    "list_marketplace_templates",
                    "List community-visible marketplace templates",
                )
            }),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::get_with(get_marketplace_template, |op| {
                document_tool(
                    op.id("GetMarketplaceTemplate"),
                    "get_marketplace_template",
                    "Get a community or unlisted marketplace template by ID.",
                )
            }),
        )
        .add(
            "/{template_id}/versions/{version}",
            aide::axum::routing::get_with(get_marketplace_version, |op| {
                document_tool(
                    op.id("GetMarketplaceVersion"),
                    "get_marketplace_version",
                    "Read a visible marketplace template version by its version number",
                )
            }),
        )
        .add(
            "/{template_id}/versions",
            aide::axum::routing::get_with(list_versions, |op| {
                document_tool(
                    op.id("ListMarketplaceVersions"),
                    "list_marketplace_versions",
                    "List a template's published versions and your own drafts.",
                )
            }),
        )
        .add(
            "/{template_id}/versions",
            aide::axum::routing::post_with(publish_version, |op| {
                document_tool(
                    op.id("PublishMarketplaceVersion"),
                    "publish_marketplace_version",
                    "Add a version to your template. status defaults to draft; pre and stable publish it. Supply exactly one of definition (same shape as in create_schema) or source_schema_name (the name returned by get_schema, whose active version is copied).",
                )
            }),
        )
        .add(
            "/{template_id}/reviews",
            aide::axum::routing::get_with(list_reviews, |op| {
                document_tool(
                    op.id("ListMarketplaceReviews"),
                    "list_marketplace_reviews",
                    "List a marketplace template's reviews",
                )
            }),
        )
        .add(
            "/{template_id}/reviews",
            aide::axum::routing::post_with(submit_review, |op| {
                document_tool(
                    op.id("CreateMarketplaceReview"),
                    "create_marketplace_review",
                    SUBMIT_REVIEW_DESCRIPTION,
                )
            }),
        )
        .add(
            "/{template_id}/fork",
            aide::axum::routing::post_with(fork_template, |op| {
                document_tool(
                    op.id("ForkMarketplaceTemplate"),
                    "fork_marketplace_template",
                    "Fork a published marketplace version into your template library. Without version, the latest stable one is used; a pre version must be named.",
                )
            }),
        )
        .add(
            "/{template_id}/visibility",
            aide::axum::routing::put_with(set_visibility, |op| {
                document_tool(
                    op.id("UpdateMarketplaceVisibility"),
                    "update_marketplace_visibility",
                    "Change who can see your template. A community template with a published version also exposes its current library definition, including later edits, to other tenants.",
                )
            }),
        )
}
