//! The prompts this server offers: ready-made instructions a client can show its user.
//!
//! A prompt carries text only and reads no data, so it needs no authentication and leaves nothing for the audit trail; anything it asks the model to do goes through the audited tools.

use rmcp::ErrorData;
use rmcp::model::{
    GetPromptRequestParams, GetPromptResult, ListPromptsResult, Prompt, PromptArgument,
    PromptMessage, Role,
};

const DESIGN_SCHEMA: &str = "design_schema";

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
        ],
        ..Default::default()
    }
}

pub(super) fn get(request: &GetPromptRequestParams) -> Result<GetPromptResult, ErrorData> {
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
