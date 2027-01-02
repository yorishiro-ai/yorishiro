//! The licence gate, exercised from both sides of the boundary it draws.
//! Licensed cases also inject missing process state to check that the router fails closed.
use crate::controllers::mcp;
use crate::requests::boot_request;
use crate::requests::boot_request_with;
use yorishiro::App;
use yorishiro::edition::ee::controllers::middleware::edition::LicenceState;

/// One representative gated route, with a method that reaches the layer: 404 rather than 401 pins the gate's ordering (see `ee::controllers::middleware::edition::licence_gate` for why that ordering matters).
const GATED: &[&str] = &[
    "/api/marketplace",
    "/api/tenants/current/identity-provider",
    "/api/schemas/upstream-changes",
];

/// Community routes sharing a prefix with enterprise ones. These must be served in both boots.
const UNGATED: &[&str] = &["/api/schemas", "/api/workspaces"];

#[tokio::test]
async fn gated_routes_are_absent_without_a_licence() {
    let overrides = [crate::requests::unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        for path in GATED {
            let response = request.get(path).await;
            assert_eq!(
                response.status_code(),
                404,
                "{path} must answer 404 with no licence; got {}",
                response.status_code()
            );
        }

        for path in UNGATED {
            let response = request.get(path).await;
            assert_ne!(
                response.status_code(),
                404,
                "{path} is a community route and must stay reachable without a licence"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn gated_routes_are_served_with_a_licence() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);

        for path in GATED {
            let response = request.get(path).await;
            assert_ne!(
                response.status_code(),
                404,
                "{path} must be served once a licence is active; still 404"
            );
        }

        for path in UNGATED {
            let response = request.get(path).await;
            assert_ne!(
                response.status_code(),
                404,
                "{path} must stay reachable with a licence too"
            );
        }
    })
    .await;
}

/// Missing process state closes the gate without a restart.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one state change is observed over HTTP and MCP"
)]
async fn missing_licence_state_closes_the_gate_again() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let args = crate::requests::fixtures::TenantArgs::default();
        let tenant = crate::requests::fixtures::TestTenant::create(&request, &ctx, args).await;
        let session = mcp::initialize(&request, &tenant.api_key).await;
        let listed = mcp::mcp_call(
            &request,
            &session,
            &tenant.api_key,
            1,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
        let licensed_tools = [
            "fork_marketplace_template",
            "list_marketplace_templates",
            "get_marketplace_template",
            "get_marketplace_version",
            "list_marketplace_reviews",
            "list_marketplace_versions",
            "publish_marketplace_version",
            "update_marketplace_visibility",
            "create_marketplace_review",
            "apply_schema_merge",
            "create_schema_fork",
            "delete_schema_fork",
            "delete_workspace_embedding_provider",
            "delete_workspace_entity_columns",
            "delete_workspace_worker_class",
            "follow_schema_fork",
            "get_schema_fork",
            "get_workspace_embedding_provider",
            "get_workspace_worker_class",
            "list_schema_forks",
            "list_schema_upstream_changes",
            "list_workspace_entity_columns",
            "preview_schema_merge",
            "update_schema_fork",
            "update_workspace_embedding_provider",
            "update_workspace_entity_columns",
            "update_workspace_worker_class",
            "delete_identity_provider",
            "get_identity_provider",
            "update_identity_provider",
        ];
        for name in licensed_tools {
            assert!(
                listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == *name)
            );
        }
        let licensed = request.get(GATED[0]).await.status_code();
        assert_eq!(
            licensed, 401,
            "an active licence must let the request reach authentication; got {licensed}"
        );

        // Inject missing state without bypassing signature verification or replacing the clock.
        assert!(
            ctx.shared_store
                .remove::<std::sync::Arc<LicenceState>>()
                .is_some()
        );
        let unavailable = request.get(GATED[0]).await.status_code();
        assert_eq!(
            unavailable, 404,
            "missing licence state must close the gate without a restart; got {unavailable}"
        );
        let listed = mcp::mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
        for name in &licensed_tools {
            assert!(
                !listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == *name)
            );
            let rejected = mcp::call_tool(
                &request,
                &session,
                &tenant.api_key,
                name,
                serde_json::json!({}),
            )
            .await;
            assert!(
                rejected.get("error").is_some(),
                "hidden tool must not dispatch: {name}"
            );
        }
    })
    .await;
}

/// `stripe`'s webhook, which the route lists above cannot cover.
#[tokio::test]
async fn stripe_webhook_is_gated() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let licensed = request.post("/api/stripe/webhook").await.status_code();
        assert_eq!(
            licensed, 501,
            "an active licence must let the request reach the handler, which then refuses for want \
             of a configured secret; got {licensed}"
        );
        // Missing state is a fault injection; the active state came from the boot verifier.
        assert!(
            ctx.shared_store
                .remove::<std::sync::Arc<LicenceState>>()
                .is_some()
        );
        let unlicensed = request.post("/api/stripe/webhook").await.status_code();
        assert_eq!(unlicensed, 404);
    })
    .await;
}
