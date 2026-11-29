//! The licence gate, exercised from both sides of the boundary it draws.
//! Licensed cases also inject missing process state to check that the router fails closed.
use crate::controllers::mcp;
use crate::requests::boot_request;
use crate::requests::boot_request_with;
use yorishiro::App;
use yorishiro::edition::ee::controllers::middleware::edition::LicenceState;

/// One representative gated route, with a method that reaches the layer.
/// what pins the gate's ordering (see `ee::controllers::middleware::edition::licence_gate` for why that ordering matters).
const GATED: &[&str] = &["/api/marketplace", "/auth/oauth/status"];

/// Routes inside a gated controller that are deliberately NOT gated.
const UNGATED_INSIDE_A_GATED_CONTROLLER: &[&str] = &["/api/workspace/llm-provider"];

/// One per ungated controller. These must be served in both boots.
const UNGATED: &[&str] = &["/api/schemas/upstream-changes"];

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
                "{path} carries no licence gate and must stay reachable without a licence"
            );
        }

        for path in UNGATED_INSIDE_A_GATED_CONTROLLER {
            let response = request.get(path).await;
            assert_ne!(
                response.status_code(),
                404,
                "{path} shares a controller with a gated route but is not itself gated; it must \
                 stay reachable without a licence"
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
async fn missing_licence_state_closes_the_gate_again() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let session = mcp::initialize(&request).await;
        let listed = mcp::mcp_call(
            &request,
            &session,
            "",
            1,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
        let licensed_tools = [
            "confirm_inference_proposals",
            "discard_inference_proposals",
            "create_inference_job",
            "get_inference_job",
            "get_inference_confirmation",
            "list_inference_proposals",
            "fork_marketplace_template",
            "list_marketplace_templates",
            "get_marketplace_template",
            "get_marketplace_version",
            "list_marketplace_reviews",
            "list_marketplace_versions",
            "publish_marketplace_version",
            "update_marketplace_visibility",
            "create_marketplace_review",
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
            "",
            2,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
        for (index, name) in licensed_tools.iter().enumerate() {
            assert!(
                !listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == *name)
            );
            let rejected = mcp::mcp_call(
                &request,
                &session,
                "",
                i64::try_from(index).unwrap() + 3,
                "tools/call",
                serde_json::json!({"name":name,"arguments":{}}),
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

/// `stripe`'s webhook, which the four lists above cannot cover.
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

/// `oauth`'s gate, asserted from both sides with the licensed half pinned to an exact status.
#[tokio::test]
async fn oauth_login_is_gated() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let licensed = request.get("/auth/oauth/status").await.status_code();
        assert_eq!(
            licensed, 200,
            "an active licence must let the request reach `status`, which answers 200 whether or \
             not OAuth is configured; got {licensed}"
        );
        // Missing state is a fault injection; the active state came from the boot verifier.
        assert!(
            ctx.shared_store
                .remove::<std::sync::Arc<LicenceState>>()
                .is_some()
        );
        let unlicensed = request.get("/auth/oauth/status").await.status_code();
        assert_eq!(unlicensed, 404);
    })
    .await;
}
