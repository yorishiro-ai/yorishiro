//! Which tools an MCP server exposes and which of them a request may see or call.

use std::{collections::HashMap, sync::LazyLock};

use rmcp::model::ToolAnnotations;

use crate::models::iam::policy::Action;

use super::{
    AppContext, Arc, ToolRouter, YorishiroMcpServer, community_tool_router, compose_tool_routers,
};

pub trait McpToolPolicy: Send + Sync {
    fn allows(&self, ctx: &AppContext, name: &str) -> bool;
    fn accepts_workspace_selection(&self, name: &str) -> bool {
        workspace_selection_tool(name)
    }
    /// Whether `allows` can withhold the tool, which every tool bridged from a gated REST route needs.
    fn gates(&self, _name: &str) -> bool {
        false
    }
    /// The action the tool performs, which classifies it as read-only, additive or destructive.
    fn action_for_tool(&self, name: &str) -> Option<Action> {
        action_for_tool(name)
    }
    fn read_only(&self, name: &str) -> bool {
        // Unknown tools fail closed as writes; scope alone cannot distinguish reads from IAM writes.
        name == "get_caller_identity"
            || self.action_for_tool(name).is_some_and(Action::is_read_only)
    }
}

/// Tools that take the workspace selector when their schema does not already declare one.
const WORKSPACE_SELECTION_TOOLS: &[&str] = &[
    "archive_schema",
    "bulk_patch_entities",
    "patch_each_entity",
    "create_access_key",
    "create_entity",
    "create_import_job",
    "create_relation",
    "create_schema",
    "delete_entity",
    "delete_entity_version",
    "delete_relation",
    "delete_schema",
    "export_workspace",
    "fill_entity_defaults",
    "get_active_schema",
    "get_caller_identity",
    "get_entity",
    "get_entities",
    "get_embedding_health",
    "search_entities_across",
    "get_entity_drift",
    "get_entity_type_json_schema",
    "get_entity_reference_summary",
    "get_entity_version",
    "get_group",
    "get_import_job",
    "get_migration_job",
    "get_policy",
    "get_policy_version",
    "get_relation",
    "get_schema",
    "get_schema_version",
    "list_api_events",
    "list_attached_group_policies",
    "list_attached_user_policies",
    "list_entities",
    "list_entity_page",
    "observe_workspace_inbox",
    "list_failed_embeddings",
    "list_entity_reference_summaries",
    "list_entity_versions",
    "list_groups",
    "list_groups_for_user",
    "list_policies",
    "list_policy_versions",
    "list_relations",
    "list_stale_relations",
    "list_schema_versions",
    "list_schema_trials",
    "decide_schema_trial",
    "list_schemas",
    "patch_entity",
    "preview_delete_entity",
    "preview_entity_thinning",
    "preview_delete_entity_version",
    "preview_undo_migration_job",
    "preview_migration",
    "recall_entity_context",
    "record_entity_reference",
    "record_scene_arrival",
    "get_scene_arrival_summary",
    "record_entity_retention",
    "get_entity_retention",
    "list_retention_candidates",
    "record_schema_trial",
    "reindex_workspace",
    "restore_entity_version",
    "retry_failed_embeddings",
    "search_entities",
    "undo_migration_job",
    "update_entity",
    "update_relation",
    "update_schema",
];

pub(crate) fn workspace_selection_tool(name: &str) -> bool {
    WORKSPACE_SELECTION_TOOLS.contains(&name)
}

pub(crate) struct AllowAllTools;

impl McpToolPolicy for AllowAllTools {
    fn allows(&self, _ctx: &AppContext, _name: &str) -> bool {
        true
    }
}

/// Starts as the community tool set under `AllowAllTools`.
///
/// An edition replaces the policy with [`McpToolSet::with_policy`]; its tools come from the REST bridge.
#[derive(Clone)]
pub struct McpToolSet {
    router: ToolRouter<YorishiroMcpServer>,
    policy: Arc<dyn McpToolPolicy>,
}

impl McpToolSet {
    pub(crate) fn with_rest_operations(
        mut self,
        api: &aide::openapi::OpenApi,
        router: &axum::Router,
    ) -> loco_rs::Result<Self> {
        let bridged = super::rest::tools(api, router, self.policy.as_ref())?;
        self.router = compose_tool_routers([self.router, bridged]);
        Ok(self)
    }

    pub(crate) fn community() -> Self {
        Self {
            router: community_tool_router(),
            policy: Arc::new(AllowAllTools),
        }
    }

    /// Replaces who may see and call the tools, keeping the tool set.
    #[must_use]
    pub fn with_policy(self, policy: Arc<dyn McpToolPolicy>) -> Self {
        Self { policy, ..self }
    }

    pub(crate) fn server(&self, ctx: AppContext) -> YorishiroMcpServer {
        YorishiroMcpServer::new(ctx, self.router.clone(), self.policy.clone())
    }
}

/// Whether performing the action adds state without replacing or removing any.
const fn is_additive(action: Action) -> bool {
    matches!(
        action,
        Action::CreateAccessKey
            | Action::CreateEntity
            | Action::CreateGroup
            | Action::CreateImportJob
            | Action::CreatePolicy
            | Action::CreateRelation
            | Action::CreateSchemaFork
            | Action::CreateTemplateLibraryItem
            | Action::CreateUser
            | Action::CreateRole
            | Action::CreateWorkspace
            | Action::ForkMarketplaceTemplate
            | Action::ForkTemplateLibraryItem
            | Action::RecordEntityReference
    )
}

pub(super) fn tool_annotations(
    name: &str,
    read_only: bool,
    action: Option<Action>,
) -> ToolAnnotations {
    let additive = action.is_some_and(is_additive);
    let title = name
        .split('_')
        .map(|word| match word {
            "api" | "iam" | "json" => word.to_ascii_uppercase(),
            _ => word
                .split_at_checked(1)
                .map_or_else(String::new, |(first, rest)| {
                    first.to_ascii_uppercase() + rest
                }),
        })
        .collect::<Vec<_>>()
        .join(" ");
    ToolAnnotations::with_title(title)
        .read_only(read_only)
        .destructive(!read_only && !additive)
        .idempotent(read_only)
}

pub(crate) fn action_for_tool(name: &str) -> Option<Action> {
    static ACTIONS: LazyLock<HashMap<String, Action>> = LazyLock::new(|| {
        Action::ALL
            .iter()
            .copied()
            .map(|action| (tool_name_for_operation(action.name()), action))
            .collect()
    });
    match name {
        "get_schema_version" | "list_schema_trials" => Some(Action::GetSchema),
        "list_schema_versions" => Some(Action::ListSchemas),
        "record_schema_trial" | "record_scene_arrival" => Some(Action::RecordEntityReference),
        "delete_schema_version" => Some(Action::DeleteSchema),
        "decide_schema_trial" => Some(Action::UpdateSchema),
        "list_entity_reference_summaries" | "get_scene_arrival_summary" => {
            Some(Action::GetEntityReferenceSummary)
        }
        "bulk_patch_entities"
        | "patch_each_entity"
        | "patch_entity"
        | "record_entity_retention" => Some(Action::UpdateEntity),
        "get_entities"
        | "get_entity_retention"
        | "preview_delete_entity"
        | "preview_entity_thinning" => Some(Action::GetEntity),
        "search_entities_across" | "get_embedding_health" => Some(Action::SearchEntities),
        "list_stale_relations" => Some(Action::ListRelations),
        "list_failed_embeddings"
        | "list_entity_page"
        | "list_retention_candidates"
        | "observe_workspace_inbox" => Some(Action::ListEntities),
        "retry_failed_embeddings" => Some(Action::ReindexWorkspace),
        "preview_delete_workspace" => Some(Action::GetWorkspace),
        "preview_delete_entity_version" => Some(Action::GetEntityVersion),
        "preview_undo_migration_job" => Some(Action::GetMigrationJob),
        _ => ACTIONS.get(name).copied(),
    }
}

/// Converts a `PascalCase` operation ID or IAM action name to its conventional MCP tool name.
#[must_use]
pub fn tool_name_for_operation(operation: &str) -> String {
    let mut name = String::new();
    for ch in operation.chars() {
        if ch.is_ascii_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.push(ch.to_ascii_lowercase());
    }
    name
}
