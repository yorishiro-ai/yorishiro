use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
use yorishiro::App;

/// A workspace that never chose reads as absent (an empty list, not a 404, since `list` is "every stored preference" and there being none is not an error); setting, then resetting, round-trips through the exact stored order and back to absence.
#[tokio::test]
async fn set_get_and_reset_round_trip_in_display_order() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let before = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            before.status_code(),
            StatusCode::OK,
            "response: {:?}",
            before.text()
        );
        assert_eq!(
            before.json::<Vec<serde_json::Value>>(),
            [] as [serde_json::Value; 0]
        );

        let put = request
            .put("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "columns": ["priority", "title", "done"] }))
            .await;
        assert_eq!(
            put.status_code(),
            StatusCode::OK,
            "response: {:?}",
            put.text()
        );
        let body: serde_json::Value = put.json();
        assert_eq!(
            body["columns"],
            serde_json::json!(["priority", "title", "done"])
        );
        assert_eq!(body["entity_type"], "task");

        let after = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let stored: Vec<serde_json::Value> = after.json();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0]["entity_type"], "task");
        assert_eq!(
            stored[0]["columns"],
            serde_json::json!(["priority", "title", "done"])
        );
        assert_eq!(stored[0]["entity_type"], "task");

        let put_again = request
            .put("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "columns": ["done", "title"] }))
            .await;
        assert_eq!(put_again.status_code(), StatusCode::OK);
        let after_again = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let stored_again: Vec<serde_json::Value> = after_again.json();
        assert_eq!(
            stored_again.len(),
            1,
            "must replace, not append: {stored_again:?}"
        );
        assert_eq!(
            stored_again[0]["columns"],
            serde_json::json!(["done", "title"])
        );

        let reset = request
            .delete("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            reset.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            reset.text()
        );

        let after_reset = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            after_reset.json::<Vec<serde_json::Value>>(),
            [] as [serde_json::Value; 0]
        );
    })
    .await;
}

/// A duplicate field would render twice and make reordering ambiguous, so it is refused rather than silently deduplicated; more than the maximum is refused for the same "the table stays a table" reason.
#[tokio::test]
async fn a_duplicate_or_over_limit_selection_is_refused_and_leaves_no_row() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let duplicate = request
            .put("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "columns": ["title", "title"] }))
            .await;
        assert_eq!(
            duplicate.status_code(),
            422,
            "response: {:?}",
            duplicate.text()
        );

        let over_limit: Vec<String> = (0
            ..=yorishiro::edition::ee::models::entity_column_preferences::MAX_VISIBLE_COLUMNS)
            .map(|i| format!("f{i}"))
            .collect();
        let too_many = request
            .put("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "columns": over_limit }))
            .await;
        assert_eq!(
            too_many.status_code(),
            422,
            "response: {:?}",
            too_many.text()
        );

        let after = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert!(
            after.json::<Vec<serde_json::Value>>().is_empty(),
            "neither refused save should have left a row"
        );
    })
    .await;
}

/// An explicit empty selection is a choice ("show nothing") and is stored as a row, distinct from having never chosen at all.
#[tokio::test]
async fn an_empty_selection_is_stored_as_a_choice() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let put = request
            .put("/api/workspace/entity-columns/task")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "columns": [] }))
            .await;
        assert_eq!(
            put.status_code(),
            StatusCode::OK,
            "response: {:?}",
            put.text()
        );

        let after = request
            .get("/api/workspace/entity-columns")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let stored: Vec<serde_json::Value> = after.json();
        assert_eq!(
            stored.len(),
            1,
            "an empty choice must still be a row: {stored:?}"
        );
        assert_eq!(stored[0]["columns"], serde_json::json!([]));
    })
    .await;
}

#[tokio::test]
async fn entity_column_tools_match_rest_and_enforce_write_scope() {
    use crate::controllers::mcp::{initialize, tool_result_json};
    use serde_json::{Value, json};
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let saved = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "update_workspace_entity_columns", serde_json::json!({"entity_type":"note","columns":["title","body"]})).await;
        assert_eq!(tool_result_json(&saved), json!({"workspace_id":tenant.workspace_id,"entity_type":"note","columns":["title","body"]}));
        let listed = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "list_workspace_entity_columns", serde_json::json!({})).await;
        let http_response = request.get("/api/workspace/entity-columns").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        http_response.assert_status_ok();
        assert_eq!(tool_result_json(&listed), http_response.json::<Value>());
        let invalid = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "update_workspace_entity_columns", serde_json::json!({"entity_type":"note","columns":["title","title"]})).await;
        assert_eq!(invalid["result"]["isError"], true);
        let read_key = crate::requests::fixtures::create_key(&ctx.db, tenant.workspace_id, Some(crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await)).await.unwrap().plaintext;
        for (_id, name, arguments) in [
            (5, "update_workspace_entity_columns", json!({"entity_type":"note","columns":[]})),
            (6, "delete_workspace_entity_columns", json!({"entity_type":"note"})),
        ] {
            let denied = crate::controllers::mcp::call_tool(&request, &session, &read_key, name, arguments.clone()).await;
            assert_eq!(denied["result"]["isError"], true);
        }
        let unchanged = crate::controllers::mcp::call_tool(&request, &session, &read_key, "list_workspace_entity_columns", serde_json::json!({})).await;
        assert_eq!(tool_result_json(&unchanged), tool_result_json(&listed));
        let reset = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "delete_workspace_entity_columns", serde_json::json!({"entity_type":"note"})).await;
        assert_eq!(tool_result_json(&reset)["deleted"], true);
        request.get("/api/workspace/entity-columns").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_json(&json!([]));
    }).await;
}
