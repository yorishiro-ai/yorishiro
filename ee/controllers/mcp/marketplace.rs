//! MCP tools for the template marketplace: browsing, publishing, reviewing, forking and setting visibility.
//! These tools are licence-gated like their REST routes.

use crate::controllers::mcp::{YorishiroMcpServer, render, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use crate::edition::ee::models::marketplace;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarketplacePage {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TemplatePage {
    template_id: Uuid,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarketplaceTemplateArgs {
    template_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarketplaceVersionArgs {
    template_id: Uuid,
    version: i32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublishArgs {
    template_id: Uuid,
    definition: Option<serde_json::Value>,
    /// Fixed name of a schema in the caller's tenant, instead of an inline definition.
    source_schema_name: Option<String>,
    changelog: Option<String>,
    /// One of draft, pre or stable. Defaults to draft.
    #[schemars(with = "Option<marketplace::TemplateVersionStatus>")]
    status: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewArgs {
    template_id: Uuid,
    rating: i16,
    comment: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForkArgs {
    template_id: Uuid,
    version: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct VisibilityArgs {
    template_id: Uuid,
    #[schemars(with = "crate::models::template_templates::TemplateVisibility")]
    visibility: String,
}

#[tool_router(vis = "pub(crate)", router = tool_router_marketplace)]
impl YorishiroMcpServer {
    #[tool(description = "Read one listed marketplace template")]
    pub(crate) async fn get_marketplace_template(
        &self,
        Parameters(input): Parameters<MarketplaceTemplateArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::get_template_as(&self.app_context().db, &actor, input.template_id).await,
        )
    }

    #[tool(description = "Read a visible marketplace template version by its version number")]
    pub(crate) async fn get_marketplace_version(
        &self,
        Parameters(input): Parameters<MarketplaceVersionArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::get_version_as(
                &self.app_context().db,
                &actor,
                input.template_id,
                input.version,
            )
            .await,
        )
    }
    #[tool(description = "List community-visible marketplace templates")]
    pub(crate) async fn list_marketplace_templates(
        &self,
        Parameters(input): Parameters<MarketplacePage>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::list_as(
                &self.app_context().db,
                &actor,
                crate::models::pagination::ListParams::from(&input),
            )
            .await,
        )
    }

    #[tool(description = "List a template's published versions and your own drafts.")]
    pub(crate) async fn list_marketplace_versions(
        &self,
        Parameters(input): Parameters<TemplatePage>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::versions_as(
                &self.app_context().db,
                &actor,
                input.template_id,
                crate::models::pagination::ListParams::from(&input),
            )
            .await,
        )
    }

    #[tool(description = "Publish a version of your template.")]
    pub(crate) async fn publish_marketplace_version(
        &self,
        Parameters(input): Parameters<PublishArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let status = try_tool!(marketplace::TemplateVersionStatus::parse_publish(
            input.status.as_deref().unwrap_or("draft"),
        ));
        render(
            marketplace::publish_version(
                self.app_context(),
                &actor,
                input.template_id,
                marketplace::PublishVersionRequest {
                    definition: input.definition,
                    source_schema_name: input.source_schema_name,
                    changelog: input.changelog,
                    status,
                },
            )
            .await,
        )
    }

    #[tool(description = "List a marketplace template's reviews")]
    pub(crate) async fn list_marketplace_reviews(
        &self,
        Parameters(input): Parameters<TemplatePage>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::reviews_as(
                &self.app_context().db,
                &actor,
                input.template_id,
                crate::models::pagination::ListParams::from(&input),
            )
            .await,
        )
    }

    #[tool(description = "Create or replace your review of a template.")]
    pub(crate) async fn create_marketplace_review(
        &self,
        Parameters(input): Parameters<ReviewArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::submit_review(
                self.app_context(),
                &actor,
                input.template_id,
                marketplace::SubmitReviewRequest {
                    rating: input.rating,
                    comment: input.comment,
                },
            )
            .await,
        )
    }

    #[tool(description = "Fork a published marketplace version into your template library.")]
    pub(crate) async fn fork_marketplace_template(
        &self,
        Parameters(input): Parameters<ForkArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            marketplace::fork_template(
                self.app_context(),
                &actor,
                input.template_id,
                input.version,
            )
            .await
            .map(|template_id| serde_json::json!({"template_id": template_id})),
        )
    }

    #[tool(description = "Change your template's marketplace visibility.")]
    pub(crate) async fn update_marketplace_visibility(
        &self,
        Parameters(input): Parameters<VisibilityArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let visibility = try_tool!(
            crate::models::template_templates::TemplateVisibility::parse_input(&input.visibility,)
        );
        render(
            marketplace::set_visibility(self.app_context(), &actor, input.template_id, visibility)
                .await
                .map(|()| serde_json::json!({"updated": true})),
        )
    }
}

crate::dtos::common::list_params_from!(MarketplacePage, TemplatePage);
