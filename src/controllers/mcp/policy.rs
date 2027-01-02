//! Which tools an MCP server exposes and which of them a request may see or call.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use rmcp::model::ToolAnnotations;

use crate::models::iam::policy::Action;

use super::{
    AppContext, Arc, ToolRouter, YorishiroMcpServer, community_tool_router, compose_tool_routers,
};

pub trait McpToolPolicy: Send + Sync {
    /// Whether the tools bridged from gated REST routes are listed and callable now.
    fn serves_gated(&self, _ctx: &AppContext) -> bool {
        true
    }
    /// Whether the tool takes the `workspace_id` selector when its schema does not already declare one.
    fn accepts_workspace_selection(&self, name: &str) -> bool {
        // The caller identity has no action and reports the selected workspace.
        name == "get_caller_identity"
            || self
                .action_for_tool(name)
                .is_some_and(|action| !action.is_tenant_scoped())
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

pub(crate) struct AllowAllTools;

impl McpToolPolicy for AllowAllTools {}

/// Starts as the community tool set under `AllowAllTools`.
///
/// An edition replaces the policy with [`McpToolSet::with_policy`]; its tools come from the REST bridge.
#[derive(Clone)]
pub struct McpToolSet {
    router: ToolRouter<YorishiroMcpServer>,
    /// Names of the tools bridged from gated REST routes.
    gated: Arc<HashSet<String>>,
    policy: Arc<dyn McpToolPolicy>,
}

impl McpToolSet {
    pub(crate) fn with_rest_operations(
        mut self,
        api: &aide::openapi::OpenApi,
        router: &axum::Router,
    ) -> loco_rs::Result<Self> {
        let (bridged, gated) = super::rest::tools(api, router)?;
        self.gated = Arc::new(gated);
        self.router = compose_tool_routers([self.router, bridged]);
        Ok(self)
    }

    pub(crate) fn community() -> Self {
        Self {
            router: community_tool_router(),
            gated: Arc::default(),
            policy: Arc::new(AllowAllTools),
        }
    }

    /// Replaces who may see and call the tools, keeping the tool set.
    #[must_use]
    pub fn with_policy(self, policy: Arc<dyn McpToolPolicy>) -> Self {
        Self { policy, ..self }
    }

    pub(crate) fn server(&self, ctx: AppContext) -> YorishiroMcpServer {
        YorishiroMcpServer::new(
            ctx,
            self.router.clone(),
            self.gated.clone(),
            self.policy.clone(),
        )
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
