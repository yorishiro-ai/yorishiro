use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn provider_settings_reject_invalid_base_urls_before_saving() {
    crate::requests::boot_request_with::<App, _, _>(
        &[("settings.http_timeouts.provider_check_seconds", 1.into())],
        |request, ctx| async move {
            crate::requests::require_licence(&ctx);
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let auth = format!("Bearer {}", tenant.api_key);
            for (path, mut body) in [(
                "/api/workspace/embedding-provider",
                serde_json::json!({"model":"test", "api_key":"test-key", "dimensions":32}),
            )] {
                for base_url in [
                    "https://",
                    "https://u:p@example.invalid/v1",
                    "https://example.invalid/v1?token=x",
                    // NAT64 and 6to4 forms of a private IPv4 address.
                    "http://[64:ff9b::a00:1]/v1",
                    "http://[2002:a00:1::]/v1",
                ] {
                    body["base_url"] = serde_json::json!(base_url);
                    request
                        .put(path)
                        .add_header("Authorization", &auth)
                        .json(&body)
                        .await
                        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
                }
                let provider = crate::http_stub::HttpStub::stalled().await;
                body["base_url"] = serde_json::json!(provider.url);
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    request
                        .put(path)
                        .add_header("Authorization", &auth)
                        .json(&body)
                        .await
                })
                .await
                .expect("configured provider check timeout")
                .assert_status(StatusCode::BAD_GATEWAY);
                request
                    .get(path)
                    .add_header("Authorization", &auth)
                    .await
                    .assert_status(StatusCode::NOT_FOUND);
            }
        },
    )
    .await;
}

use axum::http::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, SelectExt};
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::models::_entities::queue_job_lifecycles::{Column, Entity};

#[tokio::test]
async fn document_prefix_invalidates_vectors_but_query_instruction_does_not() {
    document_prefix_revision_contract().await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn document_prefix_revision_contract() {
    use sea_orm::EntityTrait;
    use yorishiro::models::workspace_workspaces;
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let read = || workspace_workspaces::Entity::find_by_id(setup.workspace_id).one(&ctx.db);
        let initial = read().await.unwrap().unwrap();
        let (_, provider, _) = crate::http_stub::keyword_provider(768).await;
        let mut config = serde_json::json!({
            "base_url": provider.url,
            "model": "test-model", "api_key": "test-key", "dimensions": 768,
            "query_instruction": "query: ", "document_prefix": "passage: "
        });
        let put = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&config)
            .await;
        assert_eq!(put.status_code(), StatusCode::NO_CONTENT, "{}", put.text());
        let assigned = read().await.unwrap().unwrap();
        assert!(assigned.embedding_revision > initial.embedding_revision);
        assert!(assigned.embedding_reindexing);

        config["query_instruction"] = serde_json::json!("different query: ");
        let put = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&config)
            .await;
        assert_eq!(put.status_code(), StatusCode::NO_CONTENT, "{}", put.text());
        let query_changed = read().await.unwrap().unwrap();
        assert_eq!(
            query_changed.embedding_revision,
            assigned.embedding_revision
        );
        assert_eq!(
            query_changed.embedding_reindexing,
            assigned.embedding_reindexing
        );

        config["document_prefix"] = serde_json::json!("new passage: ");
        let put = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&config)
            .await;
        assert_eq!(put.status_code(), StatusCode::NO_CONTENT, "{}", put.text());
        let document_changed = read().await.unwrap().unwrap();
        assert!(document_changed.embedding_revision > query_changed.embedding_revision);
        assert!(document_changed.embedding_reindexing);
        let response = request
            .get("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(response.json::<Value>()["document_prefix"], "new passage: ");
        assert!(!response.text().contains("test-key"));
    })
    .await;
}

/// Setting, reading and clearing a workspace's own embedding provider over REST.
#[tokio::test]
async fn embedding_key_set_get_and_clear_round_trip() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (_, provider, _) = crate::http_stub::keyword_provider(1536).await;

        let missing = request
            .get("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            missing.status_code(),
            StatusCode::NOT_FOUND,
            "response: {:?}",
            missing.text()
        );

        let put = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": format!("{}/", provider.url),
                "model": "text-embedding-3-small",
                "api_key": "sk-secret-value",
                "dimensions": 1536,
                "send_dimensions_param": true
            }))
            .await;
        assert_eq!(
            put.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            put.text()
        );

        let get = request
            .get("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            get.status_code(),
            StatusCode::OK,
            "response: {:?}",
            get.text()
        );
        let body: Value = get.json();
        assert_eq!(body["base_url"], provider.url);
        assert_eq!(body["model"], "text-embedding-3-small");
        assert_eq!(body["dimensions"], 1536);
        assert_eq!(body["send_dimensions_param"], true);
        assert_eq!(body["configured"], true);
        let rendered = get.text();
        assert!(
            !rendered.contains("sk-secret-value"),
            "the key must never be returned: {rendered}"
        );

        let delete = request
            .delete("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            delete.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            delete.text()
        );

        let after_delete = request
            .get("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(after_delete.status_code(), StatusCode::NOT_FOUND);
    })
    .await;
}

/// A scheme that could never be an embeddings endpoint is refused before anything is stored, matching `a_non_http_base_url_is_refused`.
#[tokio::test]
async fn a_non_http_base_url_is_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        for bad_url in [
            "file:///etc/passwd",
            "gopher://example.com",
            "embed.example.com/v1",
        ] {
            let put = request
                .put("/api/workspace/embedding-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({
                    "base_url": bad_url,
                    "model": "m",
                    "api_key": "k",
                    "dimensions": 768
                }))
                .await;
            assert_eq!(
                put.status_code(),
                422,
                "{bad_url:?} should have been refused: {:?}",
                put.text()
            );
        }
    })
    .await;
}

/// Assigning a provider whose `dimensions` does not match a workspace's own stamped `embedding_dimensions` is stored, and the key change schedules a reindex of the workspace, rather than being discovered only on the next entity write (`sync_embedding`'s own write-time guard is the backstop behind it).
#[tokio::test]
async fn a_dimension_mismatch_against_the_workspace_stamp_stores_and_triggers_reindex() {
    let (stamp_provider, _stamp_server, _) = crate::http_stub::keyword_provider(768).await;
    crate::workers::query_embedding::harness::boot_with_query_worker(
        stamp_provider,
        |request, ctx| async move {
            crate::requests::require_licence(&ctx);
            let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            crate::requests::jobs::embedded_notes(&request, &ctx, &setup, &["alpha"]).await;

            let (_, provider, _) = crate::http_stub::keyword_provider(1024).await;
            let put = request
                .put("/api/workspace/embedding-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({
                    "base_url": provider.url,
                    "model": "embed-3072",
                    "api_key": "sk-secret-value",
                    "dimensions": 1024
                }))
                .await;
            assert_eq!(
                put.status_code(),
                StatusCode::NO_CONTENT,
                "response: {:?}",
                put.text()
            );

            assert!(
                Entity::find()
                    .filter(Column::WorkspaceId.eq(setup.workspace_id))
                    .filter(Column::JobName.eq("reindex"))
                    .exists(&ctx.db)
                    .await
                    .expect("read durable reindex registration")
            );
            let get = request
                .get("/api/workspace/embedding-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .await;
            assert_eq!(
                get.status_code(),
                StatusCode::OK,
                "response: {:?}",
                get.text()
            );
        },
    )
    .await;
}

/// Positive arbitrary widths are accepted without request-time schema changes.
#[tokio::test]
async fn set_accepts_arbitrary_positive_widths_without_creating_tables() {
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Alias, Asterisk, Expr, ExprTrait, Func, Query};

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (_, provider, _) = crate::http_stub::keyword_provider(3072).await;

        let refused = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": provider.url,
                "model": "text-embedding-3-large",
                "api_key": "sk-secret-value",
                "dimensions": 0
            }))
            .await;
        assert_eq!(
            refused.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            refused.text()
        );
        assert!(
            request
                .get("/api/workspace/embedding-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .await
                .status_code()
                == StatusCode::NOT_FOUND,
            "a refused assignment must store nothing"
        );

        let stored = request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": provider.url,
                "model": "embed-3072",
                "api_key": "sk-secret-value",
                "dimensions": 3072
            }))
            .await;
        assert_eq!(
            stored.status_code(),
            StatusCode::NO_CONTENT,
            "{}",
            stored.text()
        );

        let (catalogue, name_column) =
            if ctx.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
                (Alias::new("sqlite_master"), "name")
            } else {
                (Alias::new("tables"), "table_name")
            };
        let mut stray_tables = Query::select();
        stray_tables
            .expr_as(Func::count(Expr::col(Asterisk)), Alias::new("n"))
            .and_where(Expr::col(Alias::new(name_column)).like("content_entity_embeddings%"));
        if ctx.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            stray_tables
                .from(catalogue)
                .and_where(Expr::col(Alias::new("type")).eq("table"));
        } else {
            stray_tables.from((Alias::new("information_schema"), catalogue));
        }
        let stray: i64 = ctx
            .db
            .query_one(&stray_tables)
            .await
            .expect("query tables")
            .expect("count row")
            .try_get("", "n")
            .expect("count value");
        assert_eq!(stray, 0, "no table outside the community naming may exist");
    })
    .await;
}

#[tokio::test]
async fn embedding_provider_tools_keep_secrets_private_and_match_rest() {
    use serde_json::json;
    let (_, provider, _) = crate::http_stub::keyword_provider(32).await;
    provider_tools_keep_secrets_private_and_match_rest(
        "embedding",
        "/api/workspace/embedding-provider",
        json!({"base_url":provider.url,"model":"test-embedding","api_key":"test-only-provider-secret","dimensions":32}),
        "test-only-provider-secret",
        ("dimensions", json!(32)),
        ("dimensions", json!(0)),
    )
    .await;
}

#[cfg(feature = "enterprise")]
/// One provider kind's MCP tools: the secret never comes back, REST agrees with MCP, a read key cannot write, and an invalid input leaves the saved value untouched.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn provider_tools_keep_secrets_private_and_match_rest(
    kind: &str,
    rest_path: &str,
    input: Value,
    secret: &str,
    shown: (&str, Value),
    invalid: (&str, Value),
) {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let tool = |action: &str| format!("{action}_workspace_{kind}_provider");
        let saved = call_tool(
            &request,
            &session,
            &tenant.api_key,
            &tool("update"),
            input.clone(),
        )
        .await;
        assert_ne!(saved["result"]["isError"], true, "{saved}");
        assert!(!saved.to_string().contains(secret));
        let reader =
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let read_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, reader).await;
        let current = call_tool(
            &request,
            &session,
            &read_key,
            &tool("get"),
            serde_json::json!({}),
        )
        .await;
        let metadata = tool_result_json(&current);
        assert!(metadata.get("api_key").is_none());
        assert!(!current.to_string().contains(secret));
        assert_eq!(metadata[shown.0], shown.1);
        let http_response = request
            .get(rest_path)
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await;
        http_response.assert_status_ok();
        assert_eq!(metadata, http_response.json::<Value>());
        for (name, arguments) in [(tool("update"), input.clone()), (tool("delete"), json!({}))] {
            let denied = call_tool(&request, &session, &read_key, &name, arguments).await;
            assert_eq!(denied["result"]["isError"], true);
        }
        let mut bad = input;
        bad[invalid.0] = invalid.1;
        let rejected = call_tool(
            &request,
            &session,
            &tenant.api_key,
            &tool("update"),
            bad.clone(),
        )
        .await;
        assert_eq!(rejected["result"]["isError"], true);
        let unchanged = call_tool(
            &request,
            &session,
            &read_key,
            &tool("get"),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&unchanged), metadata);
        let reset = call_tool(
            &request,
            &session,
            &tenant.api_key,
            &tool("delete"),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&reset)["deleted"], true);
        request
            .get(rest_path)
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn stored_api_keys_are_sealed_and_removed_with_the_tenant() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use yorishiro::models::workspace_embedding_keys;

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let stub = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                crate::http_stub::embeddings(&body, |_| vec![1.0; 4])
            }),
        ))
        .await;
        request
            .put("/api/workspace/embedding-provider")
            .add_header("Authorization", &auth)
            .json(&json!({"base_url": stub.url, "model": "own",
                "api_key": "provider-secret", "dimensions": 4}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let stored = || async {
            workspace_embedding_keys::Entity::find_by_id(tenant.workspace_id)
                .one(&ctx.db)
                .await
                .unwrap()
        };
        let row = stored().await.unwrap();
        assert!(row.api_key.starts_with("\u{1}sealed:"), "{}", row.api_key);

        // A row an earlier release wrote holds the key as it was.
        let mut earlier: workspace_embedding_keys::ActiveModel = row.into();
        earlier.api_key = Set("provider-secret".into());
        earlier.update(&ctx.db).await.unwrap();
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"purge_expired_sessions".to_owned()),
            &loco_rs::task::Vars::default(),
        )
        .await
        .unwrap();
        assert!(stored().await.unwrap().api_key.starts_with("\u{1}sealed:"));

        yorishiro::models::tenant_tenants::retirement::disable_by_operator(
            &ctx.db,
            tenant.tenant_id,
            tenant.tenant_id,
        )
        .await
        .unwrap();
        assert!(stored().await.is_none());
    })
    .await;
}
