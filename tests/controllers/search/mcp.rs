use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
use axum::http::StatusCode;
use sea_orm::EntityTrait;
use serde_json::{Value, json};

use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

/// High-dimensional HNSW retains the nearest original cosine through both transports.
use std::sync::Arc;

#[tokio::test]
async fn postgres_search_returns_the_nearest_document_across_code_collapse_and_recovery() {
    use crate::workers::query_embedding::harness::boot_with_query_worker;
    use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::{_entities::entity_embeddings as vectors, entity_embeddings};

    if !crate::require_postgres_backend() {
        return;
    }
    let (provider, _server, _) = crate::http_stub::keyword_provider(4000).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let nearest_id =
            crate::requests::jobs::embedded_notes(&request, &ctx, &setup, &["nearest document"])
                .await[0];
        let mut embeddings = Vec::new();
        for i in 0..2000 {
            let document = crate::requests::fixtures::insert_entity(&ctx.db, setup.workspace_id, "note", json!({"title":format!("decoy {i}")}))
            .await
            .unwrap();
            embeddings.push(vectors::ActiveModel {
                workspace_id: Set(setup.workspace_id),
                entity_id: Set(document.id),
                tenant_id: Set(setup.tenant_id),
                embedding: Set(Some(sea_orm::entity::prelude::PgVector::from(
                    (0..4000_usize)
                        .map(|axis| {
                            #[expect(clippy::cast_precision_loss, reason = "the remainder is below 104729 and exactly representable as f32")]
                            let coordinate = ((i + 1) * (axis + 11) * 7919 % 104_729) as f32;
                            coordinate / 104_729.0 - 0.5
                        })
                        .collect::<Vec<_>>(),
                ))),
            });
        }
        // Direct write (a): no operation stores a chosen vector, and the decoy corpus must hold exact vectors in bulk.
        vectors::Entity::insert_many(embeddings)
            .exec(&ctx.db)
            .await
            .unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db)
            .await
            .unwrap();
        let session = initialize(&request, &setup.api_key).await;
        for (phase, background) in [(0, 0.001_f32), (1, -0.001_f32)] {
            let mut vector = vec![background; 4000];
            vector[1] = 1.0;
            // Direct write (a): no operation stores a chosen vector, and each phase needs the nearest neighbour's exact coordinates.
            vectors::Entity::update_many()
                .col_expr(
                    vectors::Column::Embedding,
                    sea_orm::sea_query::Expr::val(sea_orm::entity::prelude::PgVector::from(vector)),
                )
                .filter(vectors::Column::EntityId.eq(nearest_id))
                .exec(&ctx.db)
                .await
                .unwrap();
            let rest = request
                .get("/api/search?query_text=beta&limit=10")
                .add_header("Authorization", format!("Bearer {}", setup.api_key));
            let mcp = call_tool(&request, &session, &setup.api_key, "search_entities", serde_json::json!({"query_text":"beta","limit":10}));
            let (rest, mcp) = tokio::join!(async { rest.await }, mcp);
            rest.assert_status(StatusCode::OK);
            let hits = rest.json::<Value>();
            assert_eq!(hits["hits"].as_array().unwrap().len(), 10);
            assert_eq!(
                hits["hits"][0]["entity"]["entity_id"],
                nearest_id.to_string(),
                "phase {phase}: {hits}"
            );
            assert_eq!(mcp["result"]["isError"], false, "{mcp}");
            assert_eq!(
                without_observation_time(tool_result_json(&mcp)),
                without_observation_time(hits),
                "phase {phase}: transport results agree"
            );
        }
    })
    .await;
}

/// The MCP search tool takes the same path as `GET /api/search`: the server queues the query and a worker holding the model embeds it.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one worker-backed search scenario compares transports and filtering across reindex failure, recovery, and provider failure"
)]
async fn mcp_search_asks_a_worker_to_embed_the_query() {
    use crate::http_stub::{keyword_provider, unavailable_provider};
    use crate::workers::query_embedding::harness::boot_with_query_worker;
    use yorishiro::models::entity_embeddings;

    let (provider, _server, inputs) = keyword_provider(4096).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (workspace_id, owner_id) = (setup.workspace_id, setup.owner_id);
        let read_key = issue_access_key(&ctx, workspace_id, owner_id).await;
        let candidates = crate::requests::jobs::embedded_notes(
            &request,
            &ctx,
            &setup,
            &["alpha plan", "beta plan"],
        )
        .await;

        let session = initialize(&request, &setup.api_key).await;
        let found = call_tool(
            &request,
            &session,
            &read_key,
            "search_entities",
            serde_json::json!({ "query_text": "beta", "limit": 2 }),
        )
        .await;
        assert_eq!(found["result"]["isError"], false, "MCP call: {found}");
        let hits = tool_result_json(&found);
        assert_eq!(
            hits["hits"][0]["entity"]["data"]["title"], "beta plan",
            "nearest entity first: {hits}"
        );
        let rest = request
            .get("/api/search?query_text=beta&limit=2")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .await;
        rest.assert_status(StatusCode::OK);
        assert_eq!(
            without_observation_time(rest.json::<Value>()),
            without_observation_time(hits),
            "search results agree across transports"
        );
        let filtered = call_tool(
            &request,
            &session,
            &read_key,
            "search_entities",
            serde_json::json!({
                "query_text": "beta", "entity_type": "note",
                "filter": { "title": "alpha plan" }, "limit": 1
            }),
        )
        .await;
        let rest = request
            .get("/api/search")
            .add_query_param("query_text", "beta")
            .add_query_param("entity_type", "note")
            .add_query_param("filter", r#"{"title":"alpha plan"}"#)
            .add_query_param("limit", "1")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .await;
        assert_eq!(filtered["result"]["isError"], false, "{filtered}");
        let filtered_hits = tool_result_json(&filtered);
        assert_eq!(filtered_hits["hits"].as_array().unwrap().len(), 1);
        assert_eq!(
            filtered_hits["hits"][0]["entity"]["entity_id"],
            candidates[0].to_string()
        );
        rest.assert_status(StatusCode::OK);
        assert_eq!(
            without_observation_time(rest.json::<Value>()),
            without_observation_time(filtered_hits),
            "filters agree across transports"
        );
        let calls = inputs.lock().unwrap().len();
        let (failed_provider, _failed_server) = unavailable_provider().await;
        let reindex =
            entity_embeddings::reindex_workspace(&ctx.db, workspace_id, failed_provider.as_ref())
                .await
                .expect("record failed reindex");
        assert_eq!(reindex.failures.len(), candidates.len());
        let unavailable = call_tool(
            &request,
            &session,
            &read_key,
            "search_entities",
            serde_json::json!({ "query_text": "beta" }),
        )
        .await;
        assert_eq!(unavailable["result"]["isError"], true, "{unavailable}");
        assert_eq!(
            unavailable["result"]["structuredContent"]["observation"]["outcome"],
            "unavailable"
        );
        assert!(
            unavailable["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("workspace embeddings are changing")
        );
        let rest = request
            .get("/api/search?query_text=beta")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .await;
        assert_eq!(rest.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(rest.json::<Value>()["error"]["code"], "backend_unavailable");
        assert_eq!(inputs.lock().unwrap().len(), calls);
        let recovered =
            entity_embeddings::reindex_workspace(&ctx.db, workspace_id, provider.as_ref())
                .await
                .expect("recover reindex");
        assert!(recovered.failures.is_empty());
        ctx.shared_store.insert(failed_provider);
        let failed = call_tool(
            &request,
            &session,
            &read_key,
            "search_entities",
            serde_json::json!({ "query_text": "alpha" }),
        )
        .await;
        assert_eq!(failed["result"]["isError"], true, "MCP call: {failed}");
        assert!(
            failed["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("HTTP 503"))
        );
        assert!(!failed.to_string().contains("private upstream diagnostic"));
    })
    .await;
}

fn without_observation_time(mut result: Value) -> Value {
    let time = result["observation"]
        .as_object_mut()
        .unwrap()
        .remove("checked_at")
        .unwrap();
    chrono::DateTime::parse_from_rfc3339(time.as_str().unwrap()).unwrap();
    result
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers batch reads, cross search, its trail and embedding health"
)]
async fn batch_read_cross_search_and_embedding_health() {
    use crate::http_stub::{keyword_provider, unavailable_provider};
    use crate::workers::query_embedding::harness::boot_with_query_worker;

    let (provider, _server, _inputs) = keyword_provider(4096).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        let first = setup.workspace_id;
        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"second"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let second = crate::requests::fixtures::uuid(&created.json::<Value>()["workspace_id"]);
        let ids =
            crate::requests::jobs::embedded_notes(&request, &ctx, &setup, &["alpha plan"]).await;
        let other = TestTenant {
            workspace_id: second,
            api_key: setup.api_key.clone(),
            ..setup
        };
        let other_ids =
            crate::requests::jobs::embedded_notes(&request, &ctx, &other, &["beta plan"]).await;
        let member = issue_access_key(&ctx, first, other.owner_id).await;
        let session = initialize(&request, &setup.api_key).await;
        let call = async |key: &str, tool: &str, arguments: Value| {
            tool_result_json(&call_tool(&request, &session, key, tool, arguments).await)
        };

        // Order is kept, and an ID that cannot be read does not fail the rest.
        let missing = uuid::Uuid::now_v7();
        let read = call(
            &member,
            "get_entities",
            serde_json::json!({"workspace_id": first, "entity_ids":[other_ids[0], ids[0], missing], "omit_data": true}),
        )
        .await;
        assert_eq!(read["results"][0]["error"]["code"], "not_found", "{read}");
        assert_eq!(read["results"][1]["entity"]["entity_id"], ids[0].to_string());
        assert!(read["results"][1]["entity"].get("data").is_none(), "{read}");
        assert_eq!(read["results"][2]["error"]["code"], "not_found", "{read}");

        let across = serde_json::json!({
            "query_text": "beta", "workspace_ids": [first, second], "entity_types": ["note", "absent"]
        });
        let found = call(&other.api_key, "search_entities_across", across.clone()).await;
        assert_eq!(found["distances_comparable"], true, "{found}");
        assert_eq!(found["scopes"].as_array().unwrap().len(), 4);
        assert_eq!(
            found["hits"][0]["entity"]["workspace_id"],
            second.to_string(),
            "the nearer hit of the other workspace ranks first: {found}"
        );
        assert_eq!(found["hits"].as_array().unwrap().len(), 2);

        // A call that selects one workspace searches it and is refused the other.
        let mut selected = across.clone();
        selected["workspace_id"] = first.to_string().into();
        let limited = call(&member, "search_entities_across", selected).await;
        assert_eq!(limited["hits"].as_array().unwrap().len(), 1, "{limited}");
        assert_eq!(limited["scopes"][2]["error"]["code"], "access_denied");
        let trail = yorishiro::models::_entities::api_events::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap();
        let refusal = serde_json::json!({
            "action": "entity:SearchEntities",
            "detail": {"workspace_id": second, "error": "access_denied"}
        });
        assert!(
            trail
                .iter()
                .any(|row| row.resources.as_array().unwrap().contains(&refusal)),
            "the trail names the refused workspace: {trail:?}"
        );

        let words = serde_json::json!({
            "query_text": "nothing", "workspace_ids": [first], "mode": "keyword"
        });
        let none = call(&other.api_key, "search_entities_across", words).await;
        assert_eq!(none["hits"].as_array().unwrap().len(), 0, "{none}");
        assert_eq!(none["distances_comparable"], false, "{none}");

        let refused = serde_json::json!({
            "query_text": "alpha", "workspace_ids": [uuid::Uuid::now_v7()]
        });
        let none = call(&other.api_key, "search_entities_across", refused).await;
        assert_eq!(none["distances_comparable"], false, "{none}");

        let health = request
            .get("/api/search/health")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", first.to_string())
            .await;
        health.assert_status_ok();
        let health = health.json::<Value>();
        assert_eq!(health["state"], "healthy", "{health}");
        assert_eq!(health["failed_documents"], 0);

        let (down, _down_server) = unavailable_provider().await;
        ctx.shared_store.insert(down);
        let fallback = call(
            &member,
            "search_entities",
            serde_json::json!({"workspace_id": first, "query_text":"alpha","mode":"auto"}),
        )
        .await;
        assert_eq!(fallback["search"]["degraded"], true, "{fallback}");
        assert_eq!(
            fallback["search"]["embedding_health"]["state"], "failing",
            "{fallback}"
        );
    })
    .await;
}

/// A provider slower than the search waits is reported while it is still working and after it answers.
#[tokio::test]
async fn embedding_health_reports_a_query_that_timed_out() {
    slow_query_times_out(StatusCode::OK).await;
}

/// A failure that arrives after the search gave up is a timeout, not the latest ordinary failure.
#[tokio::test]
async fn embedding_health_reports_a_late_failure_as_a_timeout() {
    slow_query_times_out(StatusCode::SERVICE_UNAVAILABLE).await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn slow_query_times_out(answer: StatusCode) {
    use crate::workers::query_embedding::harness::boot_with_query_worker_and_drain;

    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move || async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let mut vector = vec![0.0_f32; 768];
            vector[0] = 1.0;
            (
                answer,
                axum::Json(json!({"data": [{"index": 0, "embedding": vector}]})),
            )
        }),
    ))
    .await;
    let provider = crate::http_stub::openai_provider(&server.url, "slow-query-test", 768);
    let overrides = [("settings.embedding.query_timeout_ms", 2000.into())];
    boot_with_query_worker_and_drain(
        Arc::new(provider),
        &overrides,
        |request, ctx| async move {
            let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let auth = format!("Bearer {}", setup.api_key);
            let health = async || {
                let response = request
                    .get("/api/search/health")
                    .add_header("Authorization", &auth)
                    .await;
                response.assert_status_ok();
                response.json::<Value>()
            };
            let search = request
                .get("/api/search?query_text=alpha&mode=auto")
                .add_header("Authorization", &auth)
                .await;
            search.assert_status_ok();
            let fallback = search.json::<Value>();
            assert_eq!(
                fallback["search"]["embedding_health"]["state"], "timing_out",
                "{fallback}"
            );
            crate::requests::jobs::wait_until(
                "the late query to finish",
                std::time::Duration::from_secs(15),
                || async {
                    let report = health().await;
                    (report["queries"]["max_latency_ms"].as_i64() >= Some(5000)).then(|| {
                        assert_eq!(report["state"], "timing_out", "{report}");
                        assert_eq!(report["queries"]["timed_out"], 1, "{report}");
                    })
                },
            )
            .await;
        },
        |_| async {},
    )
    .await;
}
