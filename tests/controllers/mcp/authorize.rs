use yorishiro::App;

use crate::requests::boot_request;

use super::*;

#[tokio::test]
async fn mcp_authentication_database_failure_is_redacted() {
    if !crate::require_sqlite_backend() {
        return;
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        let session = initialize(&request).await;
        // Direct write (c): fault injection breaking the authentication lookup in this isolated test database.
        crate::requests::fixtures::rename_table(&ctx.db, "access_keys", "private_auth_diagnostic")
            .await;
        let response = call_tool(
            &request,
            &session,
            "not-a-real-key",
            "list_entities",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(response["error"]["message"], "internal server error");
        assert!(!response.to_string().contains("access_keys"));
        assert!(!response.to_string().contains("private_auth_diagnostic"));
    })
    .await;
}
