//! The prompts this server offers: ready-made instructions a client can show its user.
//!
//! Prompts need no authentication and their audit events exclude prompt arguments and text.

use crate::models::iam::policy::Action;
use rmcp::ErrorData;
use rmcp::model::{
    GetPromptRequestParams, GetPromptResult, ListPromptsResult, Prompt, PromptArgument,
    PromptMessage, Role,
};

const DESIGN_SCHEMA: &str = "design_schema";
const FILL_MISSING_FIELDS: &str = "fill_missing_fields";
const RECOMMENDED_PERMISSIONS: &str = "recommended_permissions";

/// What an agent that keeps and recalls records needs, and nothing that deletes or administers.
const MEMORY_OPERATION: &[Action] = &[
    Action::ListWorkspaces,
    Action::DiscoverWorkspaces,
    Action::GetWorkspace,
    Action::GetActiveSchema,
    Action::GetEntityTypeJsonSchema,
    Action::ListEntities,
    Action::GetEntity,
    Action::CreateEntity,
    Action::UpdateEntity,
    Action::GetEntityDrift,
    Action::SearchEntities,
    Action::RecallEntityContext,
    Action::RecordEntityReference,
    Action::GetEntityReferenceSummary,
    Action::ListRelations,
    Action::GetRelation,
    Action::CreateRelation,
    Action::UpdateRelation,
];

/// What an agent that only browses the official and marketplace templates needs.
const TEMPLATE_READER: &[Action] = &[
    Action::ListTemplateLibraryItems,
    Action::GetTemplateLibraryItem,
    Action::ListMarketplaceTemplates,
    Action::GetMarketplaceTemplate,
];

const PERMISSION_PROFILES: &[(&str, &[Action])] = &[
    ("memory_operation", MEMORY_OPERATION),
    ("template_reader", TEMPLATE_READER),
];

/// One statement per scope: a tenant action needs a tenant resource, so it cannot share a statement with a narrowed workspace resource.
fn profile_document(actions: &[Action]) -> String {
    let statement = |tenant_scoped: bool| {
        serde_json::json!({
            "Effect": "Allow",
            "Action": actions
                .iter()
                .filter(|action| action.is_tenant_scoped() == tenant_scoped)
                .map(|action| action.qualified())
                .collect::<Vec<_>>(),
            "Resource": "*",
        })
    };
    let statements: Vec<_> = [true, false]
        .into_iter()
        .map(statement)
        .filter(|statement| {
            statement["Action"]
                .as_array()
                .is_some_and(|actions| !actions.is_empty())
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "Version": "2012-10-17",
        "Statement": statements,
    }))
    .unwrap_or_default()
}

fn recommended_permissions(profile: Option<&str>) -> Result<GetPromptResult, ErrorData> {
    let chosen: Vec<_> = PERMISSION_PROFILES
        .iter()
        .filter(|(name, _)| profile.is_none_or(|wanted| wanted == *name))
        .collect();
    if chosen.is_empty() {
        return Err(ErrorData::invalid_params(
            "profile must be memory_operation or template_reader",
            None,
        ));
    }
    let header = String::from(
        "Least-privilege policy documents for an IAM user. Create one with create_policy and attach it with attach_user_policy.\n\
         Neither profile can delete, administer IAM, or change schemas. Each document has a tenant statement and, where it applies, a workspace statement. To limit the key to one workspace, replace Resource with that workspace's YRN in the workspace statement only; the tenant statement must keep a tenant resource such as \"*\".\n",
    );
    let sections = chosen
        .into_iter()
        .map(|(name, actions)| format!("\n{name}:\n{}\n", profile_document(actions)));
    let text = std::iter::once(header).chain(sections).collect::<String>();
    Ok(
        GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
            .with_description("Recommended permission sets."),
    )
}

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
            Prompt::new(
                RECOMMENDED_PERMISSIONS,
                Some("Show least-privilege policy documents for an agent that keeps records or reads templates."),
                Some(vec![
                    PromptArgument::new("profile")
                        .with_description("memory_operation or template_reader; omit for both.")
                        .with_required(false),
                ]),
            )
            .with_title("Recommended permissions"),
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
             4. Show the proposed values and ask for confirmation. Call patch_entity with entity_id, to_active_schema=true and only those fields as arguments; fields you leave out keep their stored values. It is refused while a field the active version requires is missing, or while the entity holds a field that version dropped: report that entity instead of inventing or deleting a value. Pass expected_updated_at from the entity read to detect a concurrent edit.",
        )])
        .with_description("Fill missing fields."));
    }
    if request.name == RECOMMENDED_PERMISSIONS {
        let profile = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("profile"))
            .map(|profile| {
                profile
                    .as_str()
                    .ok_or_else(|| ErrorData::invalid_params("profile must be a string", None))
            })
            .transpose()?;
        return recommended_permissions(profile);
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
             An unlisted marketplace template (get_marketplace_template, when available) must be forked into the library first.\n\
             2. If one fits, call create_schema with its template_id and say what you would change.\n\
             3. Otherwise write a definition (entity types, fields, relations) and call create_schema with it.\n\n\
             A workspace has one schema; what you create becomes its next version. Say which changes break existing entities before applying them."
        ),
    )])
    .with_description("Design the workspace's schema."))
}
