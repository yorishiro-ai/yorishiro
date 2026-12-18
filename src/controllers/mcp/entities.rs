//! Entity updates combine the REST replacement and merge-patch operations.

use axum::http::request::Parts;
use chrono::{DateTime, Utc};
use rmcp::handler::server::common::{Extension, schema_for_output};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{ErrorData, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{YorishiroMcpServer, render, verified};
use crate::dtos::entities::{
    ENTITY_PRECONDITION_DESCRIPTION, ENTITY_PROVENANCE_DESCRIPTION, MERGE_ENTITY_DATA_DESCRIPTION,
    REPLACE_ENTITY_DATA_DESCRIPTION,
};
use crate::models::entity_entities::{self, EntityDataUpdate, EntityProvenance, EntityRecord};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = json!([
    {"required": ["data"], "not": {"required": ["patch"]}},
    {"required": ["patch"], "not": {"required": ["data"]}, "properties": {"provenance": {"type": "null"}}}
])))]
struct UpdateEntityArgs {
    entity_id: Uuid,
    #[schemars(with = "Map<String, Value>", description = REPLACE_ENTITY_DATA_DESCRIPTION)]
    #[serde(default, deserialize_with = "optional_object")]
    data: Option<Map<String, Value>>,
    #[schemars(with = "Map<String, Value>", description = MERGE_ENTITY_DATA_DESCRIPTION)]
    #[serde(default, deserialize_with = "optional_object")]
    patch: Option<Map<String, Value>>,
    #[schemars(description = ENTITY_PROVENANCE_DESCRIPTION)]
    provenance: Option<EntityProvenance>,
    #[schemars(description = ENTITY_PRECONDITION_DESCRIPTION)]
    expected_updated_at: Option<DateTime<Utc>>,
}

fn optional_object<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Map<String, Value>>, D::Error> {
    Map::deserialize(deserializer).map(Some)
}

#[tool_router(vis = "pub(crate)", router = tool_router_entities)]
impl YorishiroMcpServer {
    #[tool(
        description = format!("Update an entity. Supply exactly one of data or patch.\n\n{REPLACE_ENTITY_DATA_DESCRIPTION}\n\n{MERGE_ENTITY_DATA_DESCRIPTION}\n\n{ENTITY_PROVENANCE_DESCRIPTION}\n\n{ENTITY_PRECONDITION_DESCRIPTION}"),
        output_schema = schema_for_output::<EntityRecord>()
    )]
    async fn update_entity(
        &self,
        Parameters(args): Parameters<UpdateEntityArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let change = match (args.data, args.patch) {
            (Some(data), None) => EntityDataUpdate::Replace(Value::Object(data)),
            (None, Some(patch)) if args.provenance.is_none() => EntityDataUpdate::Merge(patch),
            _ => {
                return Err(ErrorData::invalid_params(
                    "supply exactly one of data or patch; provenance is only accepted with data",
                    None,
                ));
            }
        };
        render(
            entity_entities::update_for_actor(
                self.app_context(),
                &actor,
                args.entity_id,
                change,
                args.provenance,
                args.expected_updated_at,
            )
            .await,
        )
    }
}
