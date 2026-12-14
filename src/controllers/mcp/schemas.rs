//! MCP tools for schemas: listing, creating, archiving and deleting versions, and reading the workspace schema.

use crate::controllers::mcp::{render, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool;
use rmcp::tool_router;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{YorishiroMcpServer, ok_json};
use crate::dtos::common::SchemaIdPath;
use crate::dtos::schemas::{CreateSchemaSource, SchemaVersionPath};
use crate::models::schema_schemas;
use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;

#[derive(Deserialize, JsonSchema)]
pub(crate) struct DeleteSchemaArgs {
    pub schema_id: Uuid,
    /// Version number to delete one archived version.
    pub version: Option<i32>,
    /// Required to delete a schema with more than one version, together with every version.
    pub all_versions: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateSchemaArgs {
    pub schema_id: Uuid,
    /// Tags to set. A null value removes the key.
    pub resource_tags: std::collections::BTreeMap<String, Option<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ListSchemaVersionsArgs {
    pub schema_id: Uuid,
    #[serde(flatten)]
    pub page: ListSchemasArgs,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct GetEntityTypeJsonSchemaArgs {
    #[expect(clippy::doc_markdown, reason = "MCP exposes this description verbatim")]
    /// entity_type name within the workspace's schema.
    pub entity_type: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ListSchemasArgs {
    /// Maximum number of results; every result is returned if omitted.
    pub limit: Option<i64>,
    /// Number of records to skip (defaults to 0 if omitted).
    pub offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct CreateSchemaArgs {
    #[expect(clippy::doc_markdown, reason = "MCP exposes this description verbatim")]
    /// JSON object conforming to `MetaSchemaDefinition` (name/description/entity_types/relation_types).
    /// If the workspace already has a schema, the definition becomes its next version.
    /// Mutually exclusive with `template_id`; exactly one of the two must be set.
    #[schemars(with = "Option<MetaSchemaDefinition>")]
    pub definition: Option<Value>,
    /// ID of a template to use as the definition instead of supplying one inline.
    /// The UUID of a template library item (see `list_template_library_items`); fork a marketplace template into the library first.
    /// Mutually exclusive with `definition`; exactly one of the two must be set.
    pub template_id: Option<Uuid>,
    /// Fixed name of the schema body, set when the body is first created.
    pub schema_name: Option<String>,
}

#[tool_router(vis = "pub(crate)", router = tool_router_schemas)]
impl YorishiroMcpServer {
    #[tool(
        description = "Archive a schema version without deleting entities, history or fork references. This does not reactivate an older version."
    )]
    pub(crate) async fn archive_schema(
        &self,
        Parameters(args): Parameters<SchemaVersionPath>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            schema_schemas::archive_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
                args.version,
            )
            .await,
        )
    }
    #[tool(
        description = "Delete only the specified archived version, or the schema body with every version when `all_versions` is true (a body with one version needs no flag). Refuses when entities, undo snapshots, or forks still reference it."
    )]
    pub(crate) async fn delete_schema(
        &self,
        Parameters(args): Parameters<DeleteSchemaArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        try_tool!(
            schema_schemas::delete_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
                args.version,
                args.all_versions.unwrap_or(false)
            )
            .await
        );
        ok_json(serde_json::json!({ "deleted": true }))
    }
    #[tool(description = "Patch the resource tags on a schema body. A null value removes a tag.")]
    pub(crate) async fn update_schema(
        &self,
        Parameters(args): Parameters<UpdateSchemaArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            schema_schemas::update_body_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
                args.resource_tags,
            )
            .await,
        )
    }
    #[tool(
        description = "List schema summaries, including archived versions and each result's workspace ID."
    )]
    pub(crate) async fn list_schemas(
        &self,
        Parameters(args): Parameters<ListSchemasArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let page = crate::models::pagination::ListParams::from(&args);
        let summaries =
            try_tool!(schema_schemas::list_for_actor(self.app_context(), &actor, page).await);
        ok_json(summaries)
    }

    #[tool(description = "Get the workspace's schema: its active version, with every entity type.")]
    pub async fn get_active_schema(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(schema_schemas::get_active_for_actor(self.app_context(), actor).await)
    }

    #[tool(
        description = "Get a schema body by UUID, including its active version number and resource tags."
    )]
    pub(crate) async fn get_schema(
        &self,
        Parameters(args): Parameters<SchemaIdPath<Uuid>>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(schema_schemas::get_body_for_actor(self.app_context(), actor, args.schema_id).await)
    }

    #[tool(description = "Get one schema version by body UUID and version number.")]
    pub(crate) async fn get_schema_version(
        &self,
        Parameters(args): Parameters<SchemaVersionPath>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            schema_schemas::get_version_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
                args.version,
            )
            .await,
        )
    }

    #[tool(description = "List versions of a schema by body UUID, including archived versions.")]
    pub(crate) async fn list_schema_versions(
        &self,
        Parameters(args): Parameters<ListSchemaVersionsArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            schema_schemas::list_versions_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
                (&args.page).into(),
            )
            .await,
        )
    }

    #[tool(
        description = "Give the workspace its schema or add a version to it: a workspace has one schema, so a definition or library template becomes its next version. Fork a marketplace template into your library first."
    )]
    pub async fn create_schema(
        &self,
        Parameters(args): Parameters<CreateSchemaArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let source = try_tool!(CreateSchemaSource::from_parts(
            args.definition,
            args.template_id,
            args.schema_name
        ));
        render(schema_schemas::create_for_actor(self.app_context(), actor, source).await)
    }

    #[tool(
        description = "Get the JSON Schema for an entity type in the active schema, including field types, required fields and enums."
    )]
    pub(crate) async fn get_entity_type_json_schema(
        &self,
        Parameters(args): Parameters<GetEntityTypeJsonSchemaArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            schema_schemas::entity_type_json_schema_for_actor(
                self.app_context(),
                actor,
                &args.entity_type,
            )
            .await,
        )
    }
}

crate::dtos::common::list_params_from!(ListSchemasArgs);
