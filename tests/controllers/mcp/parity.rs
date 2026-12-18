use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::controllers::mcp::tool_name_for_operation;

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

use super::{documented_operations, initialize, mcp_call, tool_inventory};

/// REST operations that are not tools, each with the reason. Everything else is reachable from both entrances.
const REST_ONLY: &[(&str, &str)] = &[
    ("Signup", "creates a tenant before any credential exists"),
    ("Setup", "first-run setup before any credential exists"),
    (
        "GetSetupStatus",
        "first-run setup before any credential exists",
    ),
    ("RootLogin", "takes a password"),
    ("TenantLogin", "takes a password"),
    ("WebRootLogin", "takes a password and sets a cookie"),
    ("WebTenantLogin", "takes a password and sets a cookie"),
    ("WebLogout", "clears a cookie"),
    (
        "Logout",
        "ends the session that makes the call; an MCP session ends with the transport",
    ),
    (
        "ExchangeAccessToken",
        "trades a long-term key for a session",
    ),
    (
        "ExchangeWorkloadToken",
        "trades an OIDC assertion for a session",
    ),
    ("CliBrowserLogin", "browser page"),
    ("ApproveCliLogin", "browser approval"),
    (
        "ExchangeCliLoginCode",
        "trades a one-time code for a session",
    ),
    ("AuthorizeOAuth", "browser redirect"),
    ("HandleOAuthCallback", "browser redirect"),
    ("GetOAuthStatus", "browser sign-in"),
    ("RegisterComputeNode", "compute node protocol"),
    ("RenewComputeNode", "compute node protocol"),
    ("RejoinComputeNode", "compute node protocol"),
    ("StopComputeNode", "compute node protocol"),
    ("RemoveComputeNode", "compute node protocol"),
    ("GetComputeNode", "compute node protocol"),
    ("FindReindexChunk", "compute node protocol"),
    ("ClaimReindexChunk", "compute node protocol"),
    ("SubmitReindexChunk", "compute node protocol"),
    ("FailReindexChunk", "compute node protocol"),
    (
        "DeleteSchemaVersion",
        "the MCP tool delete_schema deletes one version when it is given `version`",
    ),
    (
        "FollowSchemaFork",
        "the MCP tool update_schema_fork follows the upstream source with action=follow",
    ),
    ("get_auth_cli_login_js", "browser page script"),
    ("post_api_stripe_webhook", "called by Stripe"),
];

/// Tools whose REST description differs on purpose, because one MCP tool takes an argument that REST splits into another operation.
const DESCRIPTION_DIFFERS: &[(&str, &str)] = &[
    (
        "delete_schema",
        "REST deletes a body; one version is DeleteSchemaVersion",
    ),
    (
        "update_schema_fork",
        "REST edits a definition; following is FollowSchemaFork",
    ),
];

#[tokio::test]
async fn rest_operations_and_mcp_tools_share_names_and_descriptions() {
    boot_request::<App, _, _>(|request, ctx| async move {
        #[cfg(feature = "enterprise")]
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let listed = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/list",
            json!({}),
        )
        .await;
        let tools = tool_inventory(&listed);
        let spec = request.get("/docs/openapi.json").await.json::<Value>();
        let operations: std::collections::BTreeMap<_, _> = documented_operations(&spec)
            .map(|(id, operation)| (tool_name_for_operation(id), (id, operation)))
            .collect();
        let mut problems = Vec::new();
        let mut paired = std::collections::BTreeSet::new();
        let (patch_id, patch) = operations["patch_entity"];
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            match operations.get(name) {
                None => problems.push(format!("tool {name} has no REST operation")),
                Some(&(id, operation)) => {
                    paired.insert(id);
                    let description = operation["description"].as_str();
                    if name == "update_entity" {
                        paired.insert(patch_id);
                        let description = description.unwrap();
                        let paragraphs: Vec<_> = tool["description"]
                            .as_str()
                            .unwrap()
                            .split("\n\n")
                            .collect();
                        for paragraph in description
                            .split("\n\n")
                            .chain(patch["description"].as_str().unwrap().split("\n\n"))
                        {
                            assert!(
                                paragraphs.contains(&paragraph),
                                "update_entity is missing REST description: {paragraph}"
                            );
                        }
                        let fields = &tool["inputSchema"]["properties"];
                        let put_schema =
                            &operation["requestBody"]["content"]["application/json"]["schema"];
                        let put_schema = put_schema["$ref"]
                            .as_str()
                            .and_then(|reference| spec.pointer(reference.strip_prefix('#')?))
                            .unwrap_or(put_schema);
                        for field in ["data", "provenance", "expected_updated_at"] {
                            let description = fields[field]["description"].as_str().unwrap();
                            assert_eq!(put_schema["properties"][field]["description"], description);
                        }
                        assert_eq!(
                            patch["requestBody"]["description"],
                            fields["patch"]["description"]
                        );
                        continue;
                    }
                    let differs = DESCRIPTION_DIFFERS.iter().any(|(tool, _)| *tool == name);
                    if differs != (description != tool["description"].as_str()) {
                        problems.push(format!(
                            "{name}: REST {description:?} / MCP {:?}",
                            tool["description"].as_str()
                        ));
                    }
                }
            }
        }
        for &(id, _) in operations.values() {
            let allowed = REST_ONLY.iter().any(|(rest_only, _)| *rest_only == id);
            if !paired.contains(id) && !allowed {
                problems.push(format!(
                    "REST operation {id} has no MCP tool and is not listed as REST only"
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "{} problems:\n{}",
            problems.len(),
            problems.join("\n")
        );
    })
    .await;
}
