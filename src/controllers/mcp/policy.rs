//! Which tools an MCP server exposes and which of them a request may see or call.

use std::{collections::HashMap, sync::LazyLock};

use rmcp::model::ToolAnnotations;

use crate::models::iam::policy::{AccessLevel, Action};

use super::{
    AppContext, Arc, ToolRouter, YorishiroMcpServer, community_tool_router, compose_tool_routers,
};

pub trait McpToolPolicy: Send + Sync {
    fn allows(&self, ctx: &AppContext, name: &str) -> bool;
    fn accepts_workspace_selection(&self, name: &str) -> bool {
        workspace_selection_tool(name)
    }
    fn read_only(&self, name: &str) -> bool {
        read_only_tool(name)
    }
}

pub(crate) fn workspace_selection_tool(name: &str) -> bool {
    matches!(
        name,
        "archive_schema"
            | "create_access_key"
            | "create_entity"
            | "create_relation"
            | "create_schema"
            | "delete_entity"
            | "delete_relation"
            | "delete_schema"
            | "export_workspace"
            | "fill_entity_defaults"
            | "get_active_schema"
            | "get_entity"
            | "get_entity_drift"
            | "get_entity_type_json_schema"
            | "get_group"
            | "get_policy"
            | "get_policy_version"
            | "get_relation"
            | "get_schema"
            | "get_schema_version"
            | "get_import_job"
            | "create_import_job"
            | "list_attached_group_policies"
            | "list_attached_user_policies"
            | "list_entities"
            | "list_groups"
            | "list_groups_for_user"
            | "list_api_events"
            | "list_policies"
            | "list_policy_versions"
            | "list_relations"
            | "list_schemas"
            | "list_schema_versions"
            | "preview_migration"
            | "get_migration_job"
            | "recall_entity_context"
            | "reindex_workspace"
            | "search_entities"
            | "update_relation"
            | "update_schema"
            | "undo_migration_job"
            | "update_entity"
            | "get_caller_identity"
            | "list_entity_versions"
            | "get_entity_version"
            | "delete_entity_version"
            | "restore_entity_version"
    )
}

pub(crate) struct AllowAllTools;

impl McpToolPolicy for AllowAllTools {
    fn allows(&self, _ctx: &AppContext, _name: &str) -> bool {
        true
    }
}

/// Starts as the community tool set under `AllowAllTools`.
///
/// An edition adds its own tools with [`McpToolSet::extend`], which replaces the policy because only the edition knows which of the tools it added need gating.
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
        self.router = compose_tool_routers([self.router, super::rest::tools(api, router)?]);
        Ok(self)
    }

    pub(crate) fn community() -> Self {
        Self {
            router: community_tool_router(),
            policy: Arc::new(AllowAllTools),
        }
    }

    /// # Panics
    /// Panics if `router` names a tool this set already has.
    #[must_use]
    pub fn extend(
        self,
        router: ToolRouter<YorishiroMcpServer>,
        policy: Arc<dyn McpToolPolicy>,
    ) -> Self {
        Self {
            router: compose_tool_routers([self.router, router]),
            policy,
        }
    }

    pub(crate) fn server(&self, ctx: AppContext) -> YorishiroMcpServer {
        YorishiroMcpServer::new(ctx, self.router.clone(), self.policy.clone())
    }
}

// Unknown tools fail closed in read-only mode; scope alone cannot distinguish reads from IAM writes.
fn read_only_tool(name: &str) -> bool {
    name == "get_caller_identity"
        || action_for_tool(name).is_some_and(|action| {
            matches!(action.access_level(), AccessLevel::List | AccessLevel::Read)
        })
}

pub(super) fn tool_annotations(name: &str, read_only: bool) -> ToolAnnotations {
    let additive = matches!(
        action_for_tool(name),
        Some(
            Action::CreateUser
                | Action::CreateGroup
                | Action::CreatePolicy
                | Action::CreateAccessKey
                | Action::CreateWorkspace
                | Action::CreateRelation
                | Action::CreateImportJob
                | Action::CreateSchemaFork
                | Action::CreateTemplateLibraryItem
                | Action::ForkTemplateLibraryItem
                | Action::ForkMarketplaceTemplate
        )
    );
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
            .map(|action| {
                let mut name = String::new();
                for ch in action.name().chars() {
                    if ch.is_ascii_uppercase() && !name.is_empty() {
                        name.push('_');
                    }
                    name.push(ch.to_ascii_lowercase());
                }
                (name, action)
            })
            .collect()
    });
    match name {
        "get_schema_version" => Some(Action::GetSchema),
        "list_schema_versions" => Some(Action::ListSchemas),
        _ => ACTIONS.get(name).copied(),
    }
}
