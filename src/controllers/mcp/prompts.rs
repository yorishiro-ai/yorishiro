//! The prompts this server offers: ready-made instructions a client can show its user.
//!
//! A prompt carries text only and reads no data, so it needs no authentication and leaves nothing for the audit trail; anything it asks the model to do goes through the audited tools.

use rmcp::ErrorData;
use rmcp::model::{
    GetPromptRequestParams, GetPromptResult, ListPromptsResult, Prompt, PromptArgument,
    PromptMessage, Role,
};

const DESIGN_SCHEMA: &str = "design_schema";
const FILL_MISSING_FIELDS: &str = "fill_missing_fields";

pub(super) fn list() -> ListPromptsResult {
    ListPromptsResult {
        prompts: vec![
            Prompt::new(
                DESIGN_SCHEMA,
                Some("Design the workspace's schema for a purpose, starting from an existing template."),
                Some(vec![
                    PromptArgument::new("purpose")
                        .with_description("What the workspace will keep, in a sentence or two.")
                        .with_required(true),
                ]),
            )
            .with_title("Design a schema"),
            Prompt::new(
                FILL_MISSING_FIELDS,
                Some("Fill the fields that entities still on an older schema version lack, using your own judgement."),
                None,
            )
            .with_title("Fill missing fields"),
        ],
        ..Default::default()
    }
}

pub(super) fn get(request: &GetPromptRequestParams) -> Result<GetPromptResult, ErrorData> {
    if request.name == FILL_MISSING_FIELDS {
        return Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            "Fill the fields that entities in this workspace lack after a schema change.\n\n\
             1. Call get_active_schema, then list_entities to find entities whose schema version is behind it.\n\
             2. For each, call get_entity_drift; its missing_fields names what is absent and whether it is required.\n\
             3. Decide each value from the entity's own content. Leave a field out when the content gives no basis for it.\n\
             4. Show the proposed values and ask for confirmation. update_entity replaces the entity's whole data, so write it with every existing field plus the new values; a field left out is deleted.",
        )])
        .with_description("Fill missing fields."));
    }
    if request.name != DESIGN_SCHEMA {
        return Err(ErrorData::invalid_params("prompt not found", None));
    }
    let purpose = request
        .arguments
        .as_ref()
        .and_then(|arguments| arguments.get("purpose"))
        .and_then(|purpose| purpose.as_str())
        .filter(|purpose| !purpose.trim().is_empty())
        .ok_or_else(|| ErrorData::invalid_params("purpose is required", None))?;
    Ok(GetPromptResult::new(vec![PromptMessage::new_text(
        Role::User,
        format!(
            "Design the schema for a Yorishiro workspace that will keep: {purpose}\n\n\
             1. Call list_template_library_items for a template close to this purpose; the official templates are listed. \
             A marketplace template (list_marketplace_templates, when available) must be forked into the library first.\n\
             2. If one fits, call create_schema with its template_id and say what you would change.\n\
             3. Otherwise write a definition (entity types, fields, relations) and call create_schema with it.\n\n\
             A workspace has one schema; what you create becomes its next version. Say which changes break existing entities before applying them."
        ),
    )])
    .with_description("Design the workspace's schema."))
}
