use serde_json::json;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

use super::*;

/// `disable_tenant` is a REST operation that answers 204, so the bridge must render an empty result instead of trying to parse an empty body as JSON.
#[tokio::test]
async fn disable_tenant_over_mcp_reports_an_empty_result() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let result = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "disable_tenant",
            serde_json::json!({"confirmed_tenant_id": tenant.tenant_id}),
        )
        .await;
        assert_eq!(tool_result_json(&result), json!({}));
    })
    .await;
}
